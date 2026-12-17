//! Inbound REFER E2E Tests
//!
//! Tests verify that PBX correctly handles incoming REFER requests:
//! - Returns 202 Accepted
//! - Sends NOTIFY 100 Trying and final NOTIFY
//! - Originates new call to transfer target
//! - Bridges original call with transfer target
//! - REFERs to bare numbers routed to a queue/application hand the call to
//!   that flow in-session (with `call_transferred` recording the flow source)

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::test_ua::TestUaEvent;
use rustpbx::call::user::SipUser;
use rustpbx::config::{LocatorWebhookConfig, MediaProxyMode, ProxyConfig};
use rustpbx::proxy::routing::{
    MatchConditions, RouteAction, RouteQueueConfig, RouteQueueStrategyConfig,
    RouteQueueTargetConfig, RouteRule,
};
use rustpbx::rwi::{RwiGateway, RwiGatewayRef, webhook::start_rwi_webhook_handler};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

use crate::common::webhook_capture::WebhookCapture;

/// Test inbound REFER success flow.
///
/// Scenario:
/// 1. Alice registers and calls Bob via PBX
/// 2. Bob answers
/// 3. Bob sends REFER on the outbound callee dialog, targeting Charlie
/// 4. PBX returns 202 Accepted, then originates to Charlie
/// 5. Charlie answers
/// 6. PBX bridges the calls
#[tokio::test]
async fn test_inbound_refer_success() {
    let _ = tracing_subscriber::fmt::try_init();

    for (mode, transferor_bye) in [(MediaProxyMode::All, true), (MediaProxyMode::Auto, true), (MediaProxyMode::All, false)] {
    let mut config = crate::common::test_helpers::test_proxy_config(portpicker::pick_unused_port().unwrap());
    config.media_proxy = mode;
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject {
                queue_enricher: None,
        users, ..Default::default()
    }).await.expect("E2E server start failed"));

    let alice = server
        .create_ua("alice")
        .await
        .expect("create alice failed");
    let bob = server.create_ua("bob").await.expect("create bob failed");

    let alice_sdp = "v=0\r\n\
        o=- 123456 123456 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 12345 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
        .to_string();

    let bob_sdp = "v=0\r\n\
        o=- 789012 789012 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 54321 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
        .to_string();

    // Alice calls Bob
    let caller_handle = rustpbx::utils::spawn({
        let a = alice.clone();
        let sdp = alice_sdp.clone();
        async move { a.make_call("bob", Some(sdp)).await }
    });

    // Bob receives and answers
    let mut bob_dialog_id = None;
    for _ in 0..50 {
        let events = bob
            .process_dialog_events()
            .await
            .expect("process events failed");
        for event in events {
            if let TestUaEvent::IncomingCall(id, _) = event {
                bob_dialog_id = Some(id.clone());
                bob.answer_call(&id, Some(bob_sdp.clone()))
                    .await
                    .expect("bob answer failed");
                break;
            }
        }
        if bob_dialog_id.is_some() {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert!(bob_dialog_id.is_some(), "Bob should receive the call");

    let alice_dialog_id = match tokio::time::timeout(Duration::from_secs(5), caller_handle).await {
        Ok(Ok(Ok(id))) => id,
        Ok(Ok(Err(e))) => panic!("Call failed: {:?}", e),
        _ => panic!("Call timed out"),
    };

    // The caller must answer the re-INVITE when a bypass call is anchored
    // at the PBX for the new dynamic target.
    alice.set_answer_sdp(&alice_dialog_id, &alice_sdp).await;

    // Wait for active call in registry
    server
        .wait_for_active_call(Duration::from_secs(3))
        .await
        .expect("Call should be in registry");

    // Create Charlie UA (rsipstack-based)
    let charlie = server
        .create_ua("charlie")
        .await
        .expect("create charlie failed");
    let charlie_port = charlie.local_port();
    let charlie_uri = format!("sip:charlie@127.0.0.1:{}", charlie_port);

    let charlie_sdp = "v=0\r\n\
        o=- 111111 111111 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 33333 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
        .to_string();

    // Spawn a task for Charlie to answer incoming calls
    let charlie_clone = charlie.clone();
    let charlie_reinvite_sdp = charlie_sdp.clone();
    let charlie_answer_handle = rustpbx::utils::spawn(async move {
        let mut charlie_dialog_id = None;
        for _ in 0..50 {
            let events = charlie_clone
                .process_dialog_events()
                .await
                .expect("charlie process events failed");
            for event in events {
                if let TestUaEvent::IncomingCall(id, _) = event {
                    charlie_clone
                        .answer_call(&id, Some(charlie_sdp.clone()))
                        .await
                        .expect("charlie answer failed");
                    charlie_dialog_id = Some(id);
                    break;
                }
            }
            if charlie_dialog_id.is_some() {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
        charlie_dialog_id
    });

    sleep(Duration::from_millis(300)).await;

    let bob_dialog = bob_dialog_id.as_ref().unwrap();
    let registry = &server.server_ref.active_call_registry;
    let owner = registry.get_handle_by_dialog(&bob_dialog.call_id)
        .expect("B-leg bare Call-ID must resolve for REFER");
    assert_ne!(owner.session_id(), bob_dialog.call_id);
    assert_eq!(registry.get_handle_by_call_id(&bob_dialog.call_id).unwrap().session_id(), owner.session_id(),
        "CTI and REFER must use the same registry key");

    // REFER arrives on B's dialog, whose Call-ID differs from the session ID.
    let refer_status = bob
        .send_refer(bob_dialog_id.as_ref().unwrap(), &charlie_uri)
        .await
        .expect("send_refer failed");

    assert_eq!(refer_status, 202, "REFER should be accepted with 202");

    // Process the transferor's NOTIFY requests so the subscription can proceed.
    let bob_clone = bob.clone();
    let bob_event_handle = rustpbx::utils::spawn(async move {
        for _ in 0..100 {
            for event in bob_clone.process_dialog_events().await.unwrap() {
                match event {
                    TestUaEvent::ReferNotify(_, body, state) if state.starts_with("terminated") => return body,
                    TestUaEvent::CallTerminated(_) => panic!("PBX must not hang up the transferor"),
                    _ => {}
                }
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!("successful transfer must send a final NOTIFY");
    });

    // Wait for Charlie to answer the transfer call
    let charlie_dialog_id = tokio::time::timeout(Duration::from_secs(5), charlie_answer_handle)
        .await
        .expect("Charlie answer timeout")
        .expect("charlie answer task failed");
    assert!(
        charlie_dialog_id.is_some(),
        "Charlie should receive and answer the transfer call"
    );

    let final_notify = tokio::time::timeout(Duration::from_secs(5), bob_event_handle)
        .await.unwrap().unwrap();
    assert!(final_notify.starts_with("SIP/2.0 200"), "{final_notify}");

    let c = charlie_dialog_id.as_ref().unwrap();
    let c_at_pbx = rsipstack::dialog::DialogId {
        call_id: c.call_id.clone(), local_tag: c.remote_tag.clone(), remote_tag: c.local_tag.clone(),
    };
    let (reply, result) = tokio::sync::oneshot::channel();
    owner.send_command(rustpbx::call::domain::CallCommand::QueryLegByDialog {
        dialog_id: c_at_pbx.to_string(), reply,
    }).unwrap();
    let c_leg = tokio::time::timeout(Duration::from_secs(2), result).await.unwrap().unwrap().unwrap();
    assert!(c_leg.as_str().starts_with("transfer-"), "target must keep its own dynamic leg: {c_leg}");

    // Blind inbound REFERs execute INSIDE the original session by default
    // (`inbound_refer_in_session`): Charlie has an independent dynamic leg,
    // and no separate outbound session is created. One logical call stays
    // one session (one CDR).
    sleep(Duration::from_millis(500)).await;
    let calls = server.get_active_calls();
    assert!(
        calls.iter().all(|c| c.direction != "outbound"),
        "in-session REFER must not originate a separate outbound call, got {:?}",
        calls
            .iter()
            .map(|c| (c.direction.clone(), c.callee.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        calls.len(),
        1,
        "the transferred call must remain a single session, got {:?}",
        calls
            .iter()
            .map(|c| (c.direction.clone(), c.callee.clone()))
            .collect::<Vec<_>>()
    );

    let b_at_pbx = rsipstack::dialog::DialogId {
        call_id: bob_dialog.call_id.clone(), local_tag: bob_dialog.remote_tag.clone(), remote_tag: bob_dialog.local_tag.clone(),
    };
    let (reply, result) = tokio::sync::oneshot::channel();
    owner.send_command(rustpbx::call::domain::CallCommand::QueryLegByDialog {
        dialog_id: b_at_pbx.to_string(), reply,
    }).unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(2), result).await.unwrap().unwrap().unwrap().as_str(), "callee",
        "B must retain its leg and dialog after transfer success until BYE");

    // B's still-live dialog can hold/unhold itself without changing A-C.
    for sdp in [bob_sdp.replace("sendrecv", "sendonly"), bob_sdp.clone()] {
        assert!(bob.send_reinvite(bob_dialog, Some(sdp)).await.unwrap().is_some(),
            "unbridged B must receive its own negotiated SDP answer");
    }

    // INFO from an unpaired participant must not reach the caller.
    alice.process_dialog_events().await.unwrap();
    bob.send_dtmf_info(bob_dialog, "5").await.unwrap();
    assert!(!alice.process_dialog_events().await.unwrap().iter().any(|event|
        matches!(event, TestUaEvent::DtmfInfo(_, _))), "B's DTMF must not reach A after transfer");

    // The dynamically created active callee also owns its incoming requests.
    for sdp in [charlie_reinvite_sdp.replace("sendrecv", "sendonly"), charlie_reinvite_sdp.clone()] {
        assert!(charlie.send_reinvite(c, Some(sdp)).await.unwrap().is_some(),
            "active dynamic C must be able to hold/unhold its selected caller");
    }
    charlie.send_dtmf_info(c, "6").await.unwrap();
    assert!(alice.process_dialog_events().await.unwrap().iter().any(|event|
        matches!(event, TestUaEvent::DtmfInfo(_, digit) if digit == "6")), "C's DTMF must reach A");

    // Transfer success must not make the PBX send BYE to the transferor.
    assert!(!bob.process_dialog_events().await.unwrap().iter().any(|event|
        matches!(event, TestUaEvent::CallTerminated(_))), "PBX must await transferor BYE");
    if transferor_bye {
    bob.hangup(bob_dialog_id.as_ref().unwrap()).await.unwrap();
    sleep(Duration::from_millis(150)).await;
    assert_eq!(server.get_active_calls().len(), 1, "transferor BYE must preserve A-C");
    let (reply, result) = tokio::sync::oneshot::channel();
    owner.send_command(rustpbx::call::domain::CallCommand::QueryLegByDialog {
        dialog_id: b_at_pbx.to_string(), reply,
    }).unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(2), result).await.unwrap().unwrap().is_none(),
        "B's leg/dialog association must be removed on BYE");
    for ua in [&alice, &charlie] {
        assert!(!ua.process_dialog_events().await.unwrap().iter().any(|event|
            matches!(event, TestUaEvent::CallTerminated(_))), "A-C must survive transferor BYE");
    }

    }

    charlie.hangup(charlie_dialog_id.as_ref().unwrap()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if alice.process_dialog_events().await.unwrap().iter().any(|e|
                matches!(e, TestUaEvent::CallTerminated(_))) { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("C hangup must end the transferred call");
    server.stop();
    }
}

/// Wait until the webhook capture has seen `event_type`; returns the payload.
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
        sleep(Duration::from_millis(100)).await;
    }
}

/// A phone-initiated blind transfer (REFER) to a bare number that the route
/// table maps to a queue must hand the call to the queue IN THE ORIGINAL
/// SESSION even with `route_originated_calls` disabled, instead of originating a raw
/// call to the number:
///
/// 1. Alice calls Bob; Bob answers.
/// 2. Bob sends REFER to `sip:8000@pbx` where 8000 routes to `refer_queue`.
/// 3. PBX replies 202, dispatches the in-session queue hand-off; the REFER
///    subscription still gets its final NOTIFY.
/// 4. Final success precedes the agent answer; Bob sends BYE and A stays queued.
/// 5. `call_transferred` lands on the RWI webhook with
///    `transfer_target_type: "queue"` and the original bare number as the
///    target string; `queue_joined` proves the in-session QueueApp started.
/// 6. No outbound leg to the literal number `8000` is ever originated.
#[tokio::test]
async fn test_inbound_refer_to_queue_route() {
    let _ = tracing_subscriber::fmt::try_init();

    const QUEUE_NAME: &str = "refer_queue";
    const REFER_NUMBER: &str = "8000";
    const WEBHOOK_EVENTS: &[&str] = &[
        "call_created",
        "call_ringing",
        "call_answered",
        "call_transferred",
        "queue_joined",
        "queue_agent_offered",
        "queue_agent_connected",
    ];

    for with_gateway in [true, false] {
    let capture = WebhookCapture::start().await;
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

    let mut config = ProxyConfig {
        addr: "127.0.0.1".to_string(),
        udp_port: Some(portpicker::pick_unused_port().unwrap_or(15060)),
        modules: Some(vec![
            "auth".to_string(),
            "registrar".to_string(),
            "call".to_string(),
        ]),
        // Anchored media: the in-session queue hand-off requires the caller
        // leg to live on a MediaBridge (hold music / agent bridging), which
        // only exists when the call is media-anchored. Under the default
        // `Auto` mode a plain alice→bob call is P2P and the queue dial
        // correctly refuses to run without a bridge.
        media_proxy: MediaProxyMode::All,
        ..Default::default()
    };
    config.route_originated_calls = false;
    config.queues.insert(
        QUEUE_NAME.to_string(),
        RouteQueueConfig {
            name: Some(QUEUE_NAME.to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "sip:agent@127.0.0.1".to_string(),
                    label: Some("Refer Queue Agent".to_string()),
                }],
                ..Default::default()
            },
            ..Default::default()
        },
    );
    config.routes = Some(vec![RouteRule {
        name: "refer_to_queue".to_string(),
        priority: 10,
        match_conditions: MatchConditions {
            to_user: Some(REFER_NUMBER.to_string()),
            ..Default::default()
        },
        action: RouteAction {
            queue: Some(QUEUE_NAME.to_string()),
            ..Default::default()
        },
        ..Default::default()
    }]);

    let server = Arc::new(
        E2eTestServer::start_with_inject(
            config,
            E2eTestServerInject {
                queue_enricher: None,
                users: vec![
                    SipUser {
                        id: 1,
                        username: "alice".to_string(),
                        // Must match the credentials `create_ua` registers
                        // with (alice → password123, bob → password456,
                        // everyone else → password).
                        password: Some("password123".to_string()),
                        enabled: true,
                        realm: Some("127.0.0.1".to_string()),
                        ..Default::default()
                    },
                    SipUser {
                        id: 2,
                        username: "bob".to_string(),
                        password: Some("password456".to_string()),
                        enabled: true,
                        realm: Some("127.0.0.1".to_string()),
                        ..Default::default()
                    },
                    SipUser {
                        id: 3,
                        username: "agent".to_string(),
                        password: Some("password".to_string()),
                        enabled: true,
                        realm: Some("127.0.0.1".to_string()),
                        ..Default::default()
                    },
                ],
                session_hook: None,
                agent_registry: None,
                rwi_gateway: with_gateway.then_some(gateway),
                #[cfg(feature = "addon-cc")]
                cc_policy_db: None,
            },
        )
        .await
        .expect("E2E server start failed"),
    );

    let alice = server
        .create_ua("alice")
        .await
        .expect("create alice failed");
    let bob = server.create_ua("bob").await.expect("create bob failed");
    let agent = server
        .create_ua("agent")
        .await
        .expect("create agent failed");

    let alice_sdp = "v=0\r\n\
        o=- 123456 123456 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 12346 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
        .to_string();

    let bob_sdp = "v=0\r\n\
        o=- 789013 789013 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 54322 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
        .to_string();

    // Alice calls Bob
    let caller_handle = rustpbx::utils::spawn({
        let a = alice.clone();
        let sdp = alice_sdp.clone();
        async move { a.make_call("bob", Some(sdp)).await }
    });

    // Bob receives and answers
    let mut bob_dialog_id = None;
    for _ in 0..50 {
        let events = bob
            .process_dialog_events()
            .await
            .expect("process events failed");
        for event in events {
            if let TestUaEvent::IncomingCall(id, _) = event {
                bob_dialog_id = Some(id.clone());
                bob.answer_call(&id, Some(bob_sdp.clone()))
                    .await
                    .expect("bob answer failed");
                break;
            }
        }
        if bob_dialog_id.is_some() {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert!(bob_dialog_id.is_some(), "Bob should receive the call");

    let alice_dialog_id = match tokio::time::timeout(Duration::from_secs(5), caller_handle).await {
        Ok(Ok(Ok(id))) => id,
        Ok(Ok(Err(e))) => panic!("Call failed: {:?}", e),
        _ => panic!("Call timed out"),
    };

    server
        .wait_for_active_call(Duration::from_secs(3))
        .await
        .expect("Call should be in registry");

    // Agent answers the queue-dispatched call in the background
    let (allow_answer, answer_allowed) = tokio::sync::oneshot::channel();
    let agent_clone = agent.clone();
    let mut answer_allowed = Some(answer_allowed);
    let agent_answer_handle = rustpbx::utils::spawn(async move {
        let mut agent_dialog_id = None;
        for _ in 0..100 {
            let events = agent_clone
                .process_dialog_events()
                .await
                .expect("agent process events failed");
            for event in events {
                if let TestUaEvent::IncomingCall(id, _) = event {
                    let sdp_answer = "v=0\r\n\
                        o=agent 3 0 IN IP4 127.0.0.1\r\n\
                        s=agent\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
                        m=audio 33334 RTP/AVP 0 101\r\n\
                        a=rtpmap:0 PCMU/8000\r\n\
                        a=rtpmap:101 telephone-event/8000\r\n\
                        a=sendrecv\r\n"
                        .to_string();
                    answer_allowed.take().unwrap().await.unwrap();
                    agent_clone
                        .answer_call(&id, Some(sdp_answer))
                        .await
                        .expect("agent answer failed");
                    agent_dialog_id = Some(id);
                    break;
                }
            }
            if agent_dialog_id.is_some() {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
        agent_dialog_id
    });

    sleep(Duration::from_millis(300)).await;

    // The transferor hands A to the queue; success is queue acceptance,
    // not an eventual agent answer.
    let refer_target = format!("sip:{}@{}", REFER_NUMBER, server.proxy_addr);
    let refer_status = bob.send_refer(bob_dialog_id.as_ref().unwrap(), &refer_target)
        .await.expect("send_refer failed");
    assert_eq!(refer_status, 202);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                match event {
                    TestUaEvent::ReferNotify(_, body, state) if state.starts_with("terminated") => {
                        assert!(body.starts_with("SIP/2.0 200"), "{body}");
                        return;
                    }
                    TestUaEvent::CallTerminated(_) => panic!("queue handoff must await transferor BYE"),
                    _ => {}
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("queue handoff must report success before agent answers");
    sleep(Duration::from_millis(150)).await;
    assert!(!bob.process_dialog_events().await.unwrap().iter().any(|e|
        matches!(e, TestUaEvent::CallTerminated(_))));
    bob.hangup(bob_dialog_id.as_ref().unwrap()).await.unwrap();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(server.get_active_calls().len(), 1, "B BYE must leave A in the queue");
    assert!(!alice.process_dialog_events().await.unwrap().iter().any(|e|
        matches!(e, TestUaEvent::CallTerminated(_))));
    allow_answer.send(()).unwrap();

    // The queue must dial its member
    let agent_dialog_id = tokio::time::timeout(Duration::from_secs(10), agent_answer_handle)
        .await
        .expect("agent answer timeout")
        .expect("agent answer task failed");
    assert!(
        agent_dialog_id.is_some(),
        "Queue member (agent) should receive the transferred call"
    );

    // The in-session hand-off emits call_transferred annotated with the
    // routed target type, and queue_joined proves the QueueApp started in
    // the original session. Webhook payloads nest the event fields under
    // the envelope's `event` object.
    if with_gateway {
    let transferred = wait_webhook_event(&capture, "call_transferred", Duration::from_secs(5))
        .await
        .expect("webhook must receive call_transferred for the REFER queue hand-off");
    assert_eq!(transferred["event"]["transfer_target_type"], "queue");
    assert!(
        transferred["event"]["transfer_target"]
            .as_str()
            .is_some_and(|t| t.contains(REFER_NUMBER)),
        "transfer_target must retain the original bare number: {}",
        transferred["event"]["transfer_target"]
    );
    // The REFER hand-off stashed the flow origin at transfer time: the
    // transferring party (bob) is attributed on the terminal event.
    assert_eq!(
        transferred["event"]["transfer_source"]["source_type"], "agent",
        "transfer flow origin must ride the event: {}",
        transferred["event"]
    );
    assert_eq!(
        transferred["event"]["transfer_source"]["agent_id"], "bob",
        "the transferring party is bob: {}",
        transferred["event"]
    );

    let joined = wait_webhook_event(&capture, "queue_joined", Duration::from_secs(5))
        .await
        .expect("webhook must receive queue_joined for the in-session queue start");
    assert_eq!(joined["event"]["queue_id"], QUEUE_NAME);
    }

    // No raw originate to the literal number must ever appear.
    sleep(Duration::from_millis(500)).await;
    let dialed_literal = server.get_active_calls().iter().any(|c| {
        c.callee
            .as_deref()
            .is_some_and(|s| s.contains(REFER_NUMBER))
    });
    assert!(
        !dialed_literal,
        "the REFER must not originate a raw call to {REFER_NUMBER}"
    );

    // Cleanup
    alice.hangup(&alice_dialog_id).await.ok();
    bob.hangup(&bob_dialog_id.unwrap()).await.ok();
    if let Some(ref id) = agent_dialog_id {
        agent.hangup(id).await.ok();
    }
    server.stop();
    }
}

/// A rejected REFER target must either leave a resumable original call or
/// release the caller if the transferor already left. Exercise real SIP and RTP.
#[tokio::test]
async fn test_inbound_refer_rejection_recovery_and_transferor_bye() {
    use crate::common::rtp_utils::{extract_media_endpoint, RtpPacket};
    use tokio::time::timeout;

    for (transferor_leaves, target_accepts) in [(false, false), (true, false), (true, true)] {
        let mut config = crate::common::test_helpers::test_proxy_config(portpicker::pick_unused_port().unwrap());
        config.media_proxy = MediaProxyMode::All;
        let mut users = crate::common::test_helpers::standard_test_users();
        for user in &mut users { user.is_support_webrtc = false; }
        let gateway = rustpbx::rwi::gateway::RwiGateway::new();
        let mut rwi_events = gateway.subscribe_events();
        let server = E2eTestServer::start_with_inject(config, E2eTestServerInject {
            users, rwi_gateway: Some(Arc::new(parking_lot::RwLock::new(gateway))), ..Default::default()
        }).await.unwrap();
        let alice = server.create_ua("alice").await.unwrap();
        let bob = server.create_ua("bob").await.unwrap();
        let charlie = server.create_ua("charlie").await.unwrap();
        let caller_rtp = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let target_rtp = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let agent_rtp = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let caller_sdp = format!("v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n", caller_rtp.local_addr().unwrap().port());
        let agent_sdp = caller_sdp.replace(&format!("m=audio {}", caller_rtp.local_addr().unwrap().port()),
            &format!("m=audio {}", agent_rtp.local_addr().unwrap().port()));
        let call = tokio::spawn({
            let alice = alice.clone();
            let sdp = caller_sdp.clone();
            async move { alice.make_call("bob", Some(sdp)).await.unwrap() }
        });
        let (bob_dialog, pbx_agent_rtp) = timeout(Duration::from_secs(5), async {
            loop {
                for event in bob.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, Some(offer)) = event {
                        bob.answer_call(&id, Some(agent_sdp.clone())).await.unwrap();
                        return (id, extract_media_endpoint(&offer).unwrap());
                    }
                }
                sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        let caller_dialog = timeout(Duration::from_secs(5), call).await.unwrap().unwrap();
        let answer = alice.get_negotiated_answer_sdp(&caller_dialog).await.unwrap();
        let pbx_caller_rtp = extract_media_endpoint(&answer).unwrap();
        // Match the Yealink: put the customer on hold before REFER.
        bob.send_reinvite(&bob_dialog, Some(agent_sdp.replace("sendrecv", "sendonly"))).await.unwrap();
        let target = format!("sip:charlie@127.0.0.1:{}", charlie.local_port());
        assert_eq!(bob.send_refer(&bob_dialog, &target).await.unwrap(), 202);
        let (target_dialog, pbx_target_rtp) = timeout(Duration::from_secs(5), async {
            loop {
                for event in charlie.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, Some(offer)) = event { return (id, extract_media_endpoint(&offer).unwrap()); }
                }
                sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        charlie.ring_call(&target_dialog).await.unwrap();
        sleep(Duration::from_millis(100)).await;
        let progress = bob.process_dialog_events().await.unwrap();
        assert!(progress.iter().any(|event| matches!(event, TestUaEvent::ReferNotify(_, body, _) if body.contains("100 Trying"))));
        assert!(!progress.iter().any(|event| matches!(event, TestUaEvent::ReferNotify(_, _, state) if state.starts_with("terminated"))),
            "must not report a final outcome while the target is ringing: {progress:?}");
        let owner = server.server_ref.active_call_registry.get_handle_by_dialog(&bob_dialog.call_id).unwrap();
        assert_eq!(owner.snapshot().unwrap().leg_count, 3, "A, B and C must coexist while C rings");
        while let Ok(entry) = rwi_events.try_recv() {
            assert_ne!(entry.event.event_type, "call_transferred", "ringing is not transfer success");
        }
        if transferor_leaves {
            bob.hangup(&bob_dialog).await.unwrap();
            // Give the session loop time to process the original agent's BYE.
            sleep(Duration::from_millis(100)).await;
        }
        if target_accepts {
            let target_sdp = caller_sdp.replace(&format!("m=audio {}", caller_rtp.local_addr().unwrap().port()),
                &format!("m=audio {}", target_rtp.local_addr().unwrap().port()));
            charlie.answer_call(&target_dialog, Some(target_sdp)).await.unwrap();
            // Answer transmission is asynchronous. Start checking media only
            // after the owner has actually selected the transferred bridge.
            timeout(Duration::from_secs(5), async {
                loop {
                    let entry = rwi_events.recv().await.unwrap();
                    if entry.event.event_type == "call_transferred" { break; }
                }
            }).await.expect("answered target must complete the transfer");
            let sender = tokio::spawn({
                let a = caller_rtp.clone();
                let c = target_rtp.clone();
                async move {
                    let mut seq = 0u16;
                    loop {
                        a.send_to(&RtpPacket::new(0, seq, u32::from(seq) * 160, 1234, vec![0x33; 160]).encode(), pbx_caller_rtp).await.unwrap();
                        c.send_to(&RtpPacket::new(0, seq, u32::from(seq) * 160, 9876, vec![0x77; 160]).encode(), pbx_target_rtp).await.unwrap();
                        seq = seq.wrapping_add(1);
                        sleep(Duration::from_millis(20)).await;
                    }
                }
            });
            for (socket, expected) in [(&caller_rtp, 0x77), (&target_rtp, 0x33)] {
                timeout(Duration::from_secs(4), async {
                    let mut buffer = [0u8; 2048];
                    loop {
                        let (len, _) = socket.recv_from(&mut buffer).await.unwrap();
                        if RtpPacket::decode(&buffer[..len]).is_ok_and(|p| p.payload == vec![expected; 160]) { break; }
                    }
                }).await.expect("A-C audio must connect even when B left before C answered");
            }
            sender.abort();
            assert_eq!(server.get_active_calls().len(), 1);
            let mut transferred = 1; // The bridge-completion barrier consumed one event.
            while let Ok(entry) = rwi_events.try_recv() {
                if entry.event.event_type == "call_transferred" { transferred += 1; }
            }
            assert_eq!(transferred, 1, "successful blind REFER emits exactly once");
            alice.hangup(&caller_dialog).await.unwrap();
            server.stop();
            continue;
        }
        charlie.reject_call_with_reason(&target_dialog, Some(603), None).await.unwrap();
        if transferor_leaves {
            timeout(Duration::from_secs(5), async {
                loop {
                    if alice.process_dialog_events().await.unwrap().iter()
                        .any(|event| matches!(event, TestUaEvent::CallTerminated(id) if id == &caller_dialog)) {
                        break;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            }).await.expect("failed transfer after agent BYE must hang up caller without a fallback");
        } else {
            timeout(Duration::from_secs(5), async {
                loop {
                    for event in bob.process_dialog_events().await.unwrap() {
                        match event {
                            TestUaEvent::ReferNotify(_, body, state) if state.starts_with("terminated") => {
                                assert!(body.starts_with("SIP/2.0 603"), "{body}");
                                return;
                            }
                            TestUaEvent::CallTerminated(_) => panic!("original agent must survive rejection"),
                            _ => {}
                        }
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            }).await.expect("failure must reach transferor via NOTIFY");
            bob.send_reinvite(&bob_dialog, Some(agent_sdp.clone())).await.unwrap();
            assert_eq!(server.get_active_calls().len(), 1);
            // Both original media endpoints must still work after rejection
            // and unhold, without negotiating replacement RTP ports.
            let sender = tokio::spawn({
                let a = caller_rtp.clone();
                let b = agent_rtp.clone();
                async move {
                    for seq in 0..100u16 {
                        a.send_to(&RtpPacket::new(0, seq, u32::from(seq) * 160, 1234, vec![0x33; 160]).encode(), pbx_caller_rtp).await.unwrap();
                        b.send_to(&RtpPacket::new(0, seq, u32::from(seq) * 160, 5678, vec![0x55; 160]).encode(), pbx_agent_rtp).await.unwrap();
                        sleep(Duration::from_millis(20)).await;
                    }
                }
            });
            for (socket, expected) in [(&caller_rtp, 0x55), (&agent_rtp, 0x33)] {
                timeout(Duration::from_secs(4), async {
                    let mut buffer = [0u8; 2048];
                    loop {
                        let (len, _) = socket.recv_from(&mut buffer).await.unwrap();
                        if RtpPacket::decode(&buffer[..len]).is_ok_and(|p| p.payload == vec![expected; 160]) { break; }
                    }
                }).await.expect("original RTP peer must survive failed transfer");
            }
            sender.abort();
            alice.hangup(&caller_dialog).await.unwrap();
        }
        while let Ok(entry) = rwi_events.try_recv() {
            assert_ne!(entry.event.event_type, "call_transferred", "rejected target is not transfer success");
        }
        server.stop();
    }
}

#[tokio::test]
async fn test_inbound_refer_to_ivr_route() {
    use crate::common::rtp_utils::{extract_media_endpoint, RtpPacket};
    let mut config = crate::common::test_helpers::test_proxy_config(portpicker::pick_unused_port().unwrap());
    config.media_proxy = MediaProxyMode::All;
    config.route_originated_calls = false;
    let ivr = tempfile::NamedTempFile::with_suffix(".toml").unwrap();
    std::fs::write(ivr.path(), r#"
[ivr]
name = "refer_test"
ivr_mode = "tree"
[ivr.root]
greeting = "fixtures/sample.wav"
timeout_ms = 60000
max_retries = 10
timeout_action = { type = "repeat" }
[[ivr.root.entries]]
key = "2"
action = { type = "transfer", target = "charlie" }
"#).unwrap();
    config.routes = Some(vec![RouteRule {
        name: "refer_ivr".to_string(),
        match_conditions: MatchConditions { to_user: Some("888".to_string()), ..Default::default() },
        action: RouteAction {
            app: Some("ivr".to_string()),
            app_params: Some(serde_json::json!({"file": ivr.path().to_str().unwrap()})),
            ..Default::default()
        },
        ..Default::default()
    }]);
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject {
        users, ..Default::default()
    }).await.unwrap());
    let alice = server
        .create_ua("alice")
        .await
        .expect("create alice failed");
    let bob = server.create_ua("bob").await.expect("create bob failed");

    let charlie = server.create_ua("charlie").await.unwrap();
    let caller_rtp = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let target_rtp = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let alice_sdp = "v=0\r\n\
        o=- 123456 123456 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 12345 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
        .replace("m=audio 12345", &format!("m=audio {}", caller_rtp.local_addr().unwrap().port()));

    let bob_sdp = "v=0\r\n\
        o=- 789012 789012 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 54321 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
        .to_string();

    // Alice calls Bob
    let caller_handle = rustpbx::utils::spawn({
        let a = alice.clone();
        let sdp = alice_sdp.clone();
        async move { a.make_call("bob", Some(sdp)).await }
    });

    // Bob receives and answers
    let mut bob_dialog_id = None;
    for _ in 0..50 {
        let events = bob
            .process_dialog_events()
            .await
            .expect("process events failed");
        for event in events {
            if let TestUaEvent::IncomingCall(id, _) = event {
                bob_dialog_id = Some(id.clone());
                bob.answer_call(&id, Some(bob_sdp.clone()))
                    .await
                    .expect("bob answer failed");
                break;
            }
        }
        if bob_dialog_id.is_some() {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert!(bob_dialog_id.is_some(), "Bob should receive the call");

    let alice_dialog_id = match tokio::time::timeout(Duration::from_secs(5), caller_handle).await {
        Ok(Ok(Ok(id))) => id,
        Ok(Ok(Err(e))) => panic!("Call failed: {:?}", e),
        _ => panic!("Call timed out"),
    };

    // The caller must answer the re-INVITE when a bypass call is anchored
    // at the PBX for the new dynamic target.
    alice.set_answer_sdp(&alice_dialog_id, &alice_sdp).await;

    // Wait for active call in registry
    server
        .wait_for_active_call(Duration::from_secs(3))
        .await
        .expect("Call should be in registry");


    let owner = server.server_ref.active_call_registry.get_handle_by_dialog(&bob_dialog_id.as_ref().unwrap().call_id).unwrap();
    bob.send_reinvite(bob_dialog_id.as_ref().unwrap(), Some(bob_sdp.replace("sendrecv", "sendonly"))).await.unwrap();
    let original = server.get_active_calls()[0].session_id.clone();
    let target = format!("sip:888@{}", server.proxy_addr);
    assert_eq!(bob.send_refer(bob_dialog_id.as_ref().unwrap(), &target).await.unwrap(), 202);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                match event {
                    TestUaEvent::ReferNotify(_, body, state) if state.starts_with("terminated") => {
                        assert!(body.starts_with("SIP/2.0 200"), "{body}");
                        return;
                    }
                    TestUaEvent::CallTerminated(_) => panic!("IVR handoff must await B BYE"),
                    _ => {}
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("IVR handoff final NOTIFY");
    bob.hangup(bob_dialog_id.as_ref().unwrap()).await.unwrap();
    sleep(Duration::from_millis(200)).await;
    let calls = server.get_active_calls();
    assert_eq!(calls.len(), 1, "IVR must stay in the original session");
    assert_eq!(calls[0].session_id, original);
    assert!(!alice.process_dialog_events().await.unwrap().iter().any(|event|
        matches!(event, TestUaEvent::CallTerminated(_))));
    assert_eq!(owner.snapshot().unwrap().leg_count, 1, "IVR needs only the caller leg");
    let mut buffer = [0u8; 2048];
    tokio::time::timeout(Duration::from_secs(3), caller_rtp.recv_from(&mut buffer))
        .await.expect("IVR playback must reach the lone caller").unwrap();
    alice.send_dtmf_info(&alice_dialog_id, "2").await.unwrap();
    let (target_dialog, pbx_target_rtp) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for event in charlie.process_dialog_events().await.unwrap() {
                if let TestUaEvent::IncomingCall(id, Some(offer)) = event {
                    let answer = alice_sdp.replace(&format!("m=audio {}", caller_rtp.local_addr().unwrap().port()),
                        &format!("m=audio {}", target_rtp.local_addr().unwrap().port()));
                    charlie.answer_call(&id, Some(answer)).await.unwrap();
                    return (id, extract_media_endpoint(&offer).unwrap());
                }
            }
            sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("IVR must dial the new phone");
    let answer = alice.get_negotiated_answer_sdp(&alice_dialog_id).await.unwrap();
    let pbx_caller_rtp = extract_media_endpoint(&answer).unwrap();
    let sender = tokio::spawn({
        let a = caller_rtp.clone();
        let c = target_rtp.clone();
        async move {
            for seq in 0..150u16 {
                a.send_to(&RtpPacket::new(0, seq, u32::from(seq) * 160, 1234, vec![0x33; 160]).encode(), pbx_caller_rtp).await.unwrap();
                c.send_to(&RtpPacket::new(0, seq, u32::from(seq) * 160, 9876, vec![0x77; 160]).encode(), pbx_target_rtp).await.unwrap();
                sleep(Duration::from_millis(20)).await;
            }
        }
    });
    for (socket, expected) in [(&caller_rtp, 0x77), (&target_rtp, 0x33)] {
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let (len, _) = socket.recv_from(&mut buffer).await.unwrap();
                if RtpPacket::decode(&buffer[..len]).is_ok_and(|p| p.payload == vec![expected; 160]) { break; }
            }
        }).await.expect("IVR successor must bridge bidirectional audio");
    }
    sender.abort();
    assert_eq!(owner.snapshot().unwrap().leg_count, 2);
    charlie.hangup(&target_dialog).await.ok();
    alice.hangup(&alice_dialog_id).await.ok();
}

#[tokio::test]
async fn test_inbound_refer_known_unregistered_user() {
    let mut config = crate::common::test_helpers::test_proxy_config(portpicker::pick_unused_port().unwrap());
    config.media_proxy = MediaProxyMode::All;
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject {
        users, ..Default::default()
    }).await.unwrap());
    let alice = server
        .create_ua("alice")
        .await
        .expect("create alice failed");
    let bob = server.create_ua("bob").await.expect("create bob failed");

    let alice_sdp = "v=0\r\n\
        o=- 123456 123456 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 12345 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
        .to_string();

    let bob_sdp = "v=0\r\n\
        o=- 789012 789012 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 54321 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
        .to_string();

    // Alice calls Bob
    let caller_handle = rustpbx::utils::spawn({
        let a = alice.clone();
        let sdp = alice_sdp.clone();
        async move { a.make_call("bob", Some(sdp)).await }
    });

    // Bob receives and answers
    let mut bob_dialog_id = None;
    for _ in 0..50 {
        let events = bob
            .process_dialog_events()
            .await
            .expect("process events failed");
        for event in events {
            if let TestUaEvent::IncomingCall(id, _) = event {
                bob_dialog_id = Some(id.clone());
                bob.answer_call(&id, Some(bob_sdp.clone()))
                    .await
                    .expect("bob answer failed");
                break;
            }
        }
        if bob_dialog_id.is_some() {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert!(bob_dialog_id.is_some(), "Bob should receive the call");

    let alice_dialog_id = match tokio::time::timeout(Duration::from_secs(5), caller_handle).await {
        Ok(Ok(Ok(id))) => id,
        Ok(Ok(Err(e))) => panic!("Call failed: {:?}", e),
        _ => panic!("Call timed out"),
    };

    // The caller must answer the re-INVITE when a bypass call is anchored
    // at the PBX for the new dynamic target.
    alice.set_answer_sdp(&alice_dialog_id, &alice_sdp).await;

    // Wait for active call in registry
    server
        .wait_for_active_call(Duration::from_secs(3))
        .await
        .expect("Call should be in registry");


    // Charlie exists in the user backend, but no Charlie UA registers.
    bob.send_reinvite(bob_dialog_id.as_ref().unwrap(), Some(bob_sdp.replace("sendrecv", "sendonly"))).await.unwrap();
    let target = format!("sip:charlie@{}", server.proxy_addr);
    assert_eq!(bob.send_refer(bob_dialog_id.as_ref().unwrap(), &target).await.unwrap(), 202);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                match event {
                    TestUaEvent::ReferNotify(_, body, state) if state.starts_with("terminated") => {
                        assert!(body.starts_with("SIP/2.0 480"), "{body}");
                        return;
                    }
                    TestUaEvent::CallTerminated(_) => panic!("Offline target must preserve transferor dialog"),
                    _ => {}
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    let owner = server.server_ref.active_call_registry.get_handle_by_dialog(&bob_dialog_id.as_ref().unwrap().call_id).unwrap();
    assert_eq!(owner.snapshot().unwrap().leg_count, 2);
    assert_eq!(server.get_active_calls().len(), 1);
    bob.send_reinvite(bob_dialog_id.as_ref().unwrap(), Some(bob_sdp)).await.unwrap();
    assert!(!alice.process_dialog_events().await.unwrap().iter().any(|event|
        matches!(event, TestUaEvent::CallTerminated(_))));
    alice.hangup(&alice_dialog_id).await.ok();
}

struct CallerIvrHandoff {
    server: Arc<E2eTestServer>,
    _ivr: tempfile::NamedTempFile,
    agent: crate::common::test_ua::TestUa,
    customer: crate::common::test_ua::TestUa,
    agent_dialog: rsipstack::dialog::DialogId,
    customer_dialog: rsipstack::dialog::DialogId,
    agent_rtp: tokio::net::UdpSocket,
    customer_rtp: tokio::net::UdpSocket,
    customer_endpoint: std::net::SocketAddr,
    owner: rustpbx::proxy::proxy_call::sip_session::SipSessionHandle,
}

impl CallerIvrHandoff {
    async fn start(greeting: bool) -> Self {
        Self::start_case(greeting, false, false).await
    }

    async fn connected(greeting: bool, inbound: bool) -> Self {
        use crate::common::rtp_utils::extract_media_endpoint;
        if let Ok(filter) = std::env::var("RUST_LOG") {
            let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
        }
        let mut config =
            crate::common::test_helpers::test_proxy_config(portpicker::pick_unused_port().unwrap());
        config.media_proxy = MediaProxyMode::All;
        config.route_originated_calls = false;
        let ivr = tempfile::Builder::new()
            .prefix("handoff-")
            .suffix(".toml")
            .tempfile()
            .unwrap();
        let greeting = if greeting {
            "greeting = \"fixtures/sample.wav\""
        } else {
            "greeting = \"\""
        };
        std::fs::write(
            ivr.path(),
            format!(
                r#"
[ivr]
name = "handoff-menu"
ivr_mode = "tree"
[ivr.root]
{greeting}
timeout_ms = 60000
max_retries = 10
timeout_action = {{ type = "repeat" }}
[[ivr.root.entries]]
key = "2"
action = {{ type = "hangup", prompt = "fixtures/sample.wav" }}
"#
            ),
        )
        .unwrap();
        let route = RouteRule {
            name: "handoff-menu".to_string(),
            match_conditions: MatchConditions {
                to_user: Some("888".to_string()),
                ..Default::default()
            },
            action: RouteAction {
                app: Some("ivr".to_string()),
                app_params: Some(serde_json::json!({"file": ivr.path().to_str().unwrap()})),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut missing = route.clone();
        missing.name = "missing-menu".into();
        missing.match_conditions.to_user = Some("889".into());
        missing.action.app_params =
            Some(serde_json::json!({"file": "/nonexistent/survey-menu.toml"}));
        let mut conditional = route.clone();
        conditional.name = "conditional-menu".into();
        conditional.match_conditions.to_user = Some("890".into());
        conditional
            .match_conditions
            .headers
            .insert("header.X-Route-Mode".into(), "survey".into());
        config.routes = Some(vec![route, missing, conditional]);
        config.ivr_dir = Some(ivr.path().parent().unwrap().to_string_lossy().into_owned());
        let mut users = crate::common::test_helpers::standard_test_users();
        for user in &mut users {
            user.is_support_webrtc = false;
        }
        let cc_registry = Arc::new(rustpbx::addons::cc::agent::AgentRegistry::new());
        cc_registry
            .register("alice".into(), vec![], 1)
            .await
            .unwrap();
        let adapter = Arc::new(
            rustpbx::addons::cc::agent_registry_adapter::CcAgentRegistryAdapter::new(
                cc_registry,
                Arc::new(rustpbx::addons::cc::acd::AcdEngine::new(
                    rustpbx::addons::cc::acd::AcdConfig {
                        enabled: false,
                        ..Default::default()
                    },
                )),
                "example.test",
            ),
        );
        let server = Arc::new(
            E2eTestServer::start_with_inject(
                config,
                E2eTestServerInject {
                    users,
                    agent_registry: Some(adapter),
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
        );
        let agent = server.create_ua("alice").await.unwrap();
        let customer = server.create_ua("bob").await.unwrap();
        let agent_rtp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let customer_rtp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sdp = |port| {
            format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {port} RTP/AVP 0 101\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:101 telephone-event/8000\r\na=sendrecv\r\n"
            )
        };
        let agent_sdp = sdp(agent_rtp.local_addr().unwrap().port());
        let customer_sdp = sdp(customer_rtp.local_addr().unwrap().port());
        let (originator, receiver, destination, offer_sdp, answer_sdp) = if inbound {
            (
                customer.clone(),
                agent.clone(),
                "alice",
                customer_sdp.clone(),
                agent_sdp.clone(),
            )
        } else {
            (
                agent.clone(),
                customer.clone(),
                "bob",
                agent_sdp.clone(),
                customer_sdp.clone(),
            )
        };
        let call = rustpbx::utils::spawn({
            let originator = originator.clone();
            async move { originator.make_call(destination, Some(offer_sdp)).await }
        });
        let (receiver_dialog, receiver_endpoint) =
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    for event in receiver.process_dialog_events().await.unwrap() {
                        if let TestUaEvent::IncomingCall(dialog, Some(offer)) = event {
                            receiver
                                .answer_call(&dialog, Some(answer_sdp.clone()))
                                .await
                                .unwrap();
                            return (dialog, extract_media_endpoint(&offer).unwrap());
                        }
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("receiver must receive the call");
        let originator_dialog = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let (agent_dialog, customer_dialog, customer_endpoint) = if inbound {
            let answer = customer
                .get_negotiated_answer_sdp(&originator_dialog)
                .await
                .unwrap();
            (
                receiver_dialog,
                originator_dialog,
                extract_media_endpoint(&answer).unwrap(),
            )
        } else {
            (originator_dialog, receiver_dialog, receiver_endpoint)
        };
        agent.set_answer_sdp(&agent_dialog, &agent_sdp).await;
        customer
            .set_answer_sdp(&customer_dialog, &customer_sdp)
            .await;
        server
            .wait_for_active_call(Duration::from_secs(3))
            .await
            .unwrap();
        let owner = server
            .server_ref
            .active_call_registry
            .get_handle_by_dialog(&agent_dialog.call_id)
            .unwrap();
        // Establish the negotiated RTP source before telephone-event input;
        // a real customer has already sent voice during the conversation.
        for seq in 0..12 {
            let packet = crate::common::rtp_utils::RtpPacket::new(
                0,
                seq,
                u32::from(seq) * 160,
                4567,
                vec![0x33; 160],
            );
            customer_rtp
                .send_to(&packet.encode(), customer_endpoint)
                .await
                .unwrap();
            sleep(Duration::from_millis(20)).await;
        }
        let mut packet = [0u8; 2048];
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (len, _) = agent_rtp.recv_from(&mut packet).await.unwrap();
                if crate::common::rtp_utils::RtpPacket::decode(&packet[..len])
                    .is_ok_and(|rtp| rtp.payload == vec![0x33; 160])
                {
                    break;
                }
            }
        })
        .await
        .expect("customer voice must reach the agent before transfer");
        Self {
            server,
            _ivr: ivr,
            agent,
            customer,
            agent_dialog,
            customer_dialog,
            agent_rtp,
            customer_rtp,
            customer_endpoint,
            owner,
        }
    }

    async fn http_transfer(
        &self,
        target: &str,
        headers: serde_json::Value,
    ) -> axum::http::StatusCode {
        use rustpbx::addons::Addon;
        use tower::ServiceExt;
        let app = rustpbx::app::AppStateBuilder::new()
            .with_config(rustpbx::config::Config {
                database_url: "sqlite::memory:".into(),
                console: Some(rustpbx::config::ConsoleConfig {
                    api_tokens: vec![rustpbx::config::ApiTokenConfig {
                        token: "test-token".into(),
                        scopes: vec![],
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            })
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let mut cc = rustpbx::addons::cc::CcAddonState::new()
            .with_active_call_registry(self.server.registry.clone());
        cc.maybe_start_registrar_bridge(self.server.server_ref.clone())
            .await;
        app.insert_addon_state(cc);
        let router = rustpbx::addons::cc::CcAddon::new()
            .router(app.clone())
            .unwrap();
        let response = router
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/cc/calls/{}/transfer",
                        self.agent_dialog.call_id
                    ))
                    .header("Authorization", "Bearer test-token")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({"target":target,"headers":headers}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        app.token().cancel();
        status
    }

    async fn start_case(greeting: bool, inbound: bool, http: bool) -> Self {
        let call = Self::connected(greeting, inbound).await;
        if http {
            assert_eq!(
                call.http_transfer("888", serde_json::json!({"X-Context-Id":"survey-1"}))
                    .await,
                axum::http::StatusCode::OK
            );
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if call
                        .agent
                        .process_dialog_events()
                        .await
                        .unwrap()
                        .iter()
                        .any(|event| matches!(event, TestUaEvent::CallTerminated(_)))
                    {
                        break;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("HTTP handoff must release the agent without manual hangup");
        } else {
            let target = format!("sip:888@{}", call.server.proxy_addr);
            assert_eq!(
                call.agent
                    .send_refer(&call.agent_dialog, &target)
                    .await
                    .unwrap(),
                202
            );
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    for event in call.agent.process_dialog_events().await.unwrap() {
                        match event {
                            TestUaEvent::ReferNotify(_, body, state)
                                if state.starts_with("terminated") =>
                            {
                                assert!(body.starts_with("SIP/2.0 200"), "{body}");
                                return;
                            }
                            TestUaEvent::CallTerminated(_) => {
                                panic!("handoff must await the agent's BYE")
                            }
                            _ => {}
                        }
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("caller REFER must complete");
        }
        call
    }
}

#[tokio::test]
async fn test_inbound_refer_caller_customer_dtmf_completes_ivr() {
    use crate::common::rtp_utils::{RtpPacket, telephone_event_payload};
    for (inbound, http, rtp_dtmf) in [
        (false, false, true),
        (false, false, false),
        (true, false, true),
        (true, false, false),
        (false, true, true),
        (false, true, false),
        (true, true, true),
        (true, true, false),
    ] {
        let call = CallerIvrHandoff::start_case(true, inbound, http).await;
        if !http {
            call.agent.hangup(&call.agent_dialog).await.unwrap();
        }
        let mut buffer = [0u8; 2048];
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (len, _) = call.customer_rtp.recv_from(&mut buffer).await.unwrap();
                if RtpPacket::decode(&buffer[..len]).is_ok_and(|packet| {
                    packet.payload_type == 0
                        && packet
                            .payload
                            .iter()
                            .any(|byte| !matches!(byte, 0xff | 0x7f))
                }) {
                    break;
                }
            }
        })
        .await
        .expect("customer must hear non-silent IVR audio after agent BYE");
        assert!(
            !call
                .customer
                .process_dialog_events()
                .await
                .unwrap()
                .iter()
                .any(|event| matches!(event, TestUaEvent::CallTerminated(_))),
            "agent BYE must preserve the customer"
        );
        if rtp_dtmf {
            // Send from the negotiated customer socket, exactly one physical key.
            for (seq, end) in [(12, false), (13, true)] {
                let packet = RtpPacket::new(101, seq, 8000, 4567, telephone_event_payload(2, end));
                call.customer_rtp
                    .send_to(&packet.encode(), call.customer_endpoint)
                    .await
                    .unwrap();
                if !end {
                    sleep(Duration::from_millis(40)).await;
                }
            }
        } else {
            call.customer
                .send_dtmf_info(&call.customer_dialog, "2")
                .await
                .unwrap();
        }
        let started = std::time::Instant::now();
        let mut last_audio = Duration::ZERO;
        let mut packets = 0;
        tokio::time::timeout(Duration::from_secs(12), async {
            let mut poll = tokio::time::interval(Duration::from_millis(10));
            loop {
                tokio::select! {
                    result = call.customer_rtp.recv_from(&mut buffer) => {
                        let (len, _) = result.unwrap();
                        if RtpPacket::decode(&buffer[..len]).is_ok_and(|packet| packet.payload_type == 0) {
                            packets += 1;
                            last_audio = started.elapsed();
                        }
                    }
                    _ = poll.tick() => {
                        if call.customer.process_dialog_events().await.unwrap().iter().any(|event|
                            matches!(event, TestUaEvent::CallTerminated(_))) { break; }
                    }
                }
            }
        }).await.expect("customer DTMF must advance the IVR to its final hangup");
        // sample.wav lasts 7.51 seconds; the farewell must finish before BYE.
        assert!(
            packets > 100 && last_audio >= Duration::from_secs(7),
            "customer must hear the complete farewell: packets={packets}, last_audio={last_audio:?}"
        );
        crate::common::wait::wait_until(Duration::from_secs(3), || async {
            call.server.get_active_calls().is_empty()
        })
        .await
        .expect("completed IVR must release the session");
    }
}

#[tokio::test]
async fn test_inbound_refer_caller_preserves_explicit_play_target() {
    use rustpbx::call::domain::{CallCommand, LegId, MediaSource, PlayOptions};
    let call = CallerIvrHandoff::start(false).await;
    call.owner
        .send_command(CallCommand::Play {
            leg_id: Some(LegId::from("caller")),
            source: MediaSource::File {
                path: "fixtures/sample.wav".to_string(),
            },
            options: Some(PlayOptions {
                side_only: true,
                ..Default::default()
            }),
        })
        .unwrap();
    let mut buffer = [0u8; 2048];
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (len, _) = call.agent_rtp.recv_from(&mut buffer).await.unwrap();
            if crate::common::rtp_utils::RtpPacket::decode(&buffer[..len]).is_ok_and(|packet| {
                packet.payload_type == 0
                    && !packet.payload.iter().all(|byte| *byte == 0x33)
                    && packet
                        .payload
                        .iter()
                        .any(|byte| !matches!(byte, 0xff | 0x7f))
            }) {
                break;
            }
        }
    })
    .await
    .expect("external explicit caller playback must reach the actual caller");
    call.owner
        .send_command(CallCommand::Hangup(
            rustpbx::call::domain::HangupCommand::all(None, None),
        ))
        .unwrap();
    crate::common::wait::wait_until(Duration::from_secs(3), || async {
        call.server.get_active_calls().is_empty()
    })
    .await
    .expect("explicit session hangup must release both peers");
}

#[tokio::test]
async fn test_inbound_refer_caller_customer_bye_releases_session() {
    let call = CallerIvrHandoff::start(false).await;
    call.agent.hangup(&call.agent_dialog).await.unwrap();
    crate::common::wait::wait_until(Duration::from_secs(3), || async {
        call.owner
            .snapshot()
            .is_some_and(|snapshot| snapshot.leg_count == 1)
    })
    .await
    .expect("agent must exit while the customer stays connected");
    call.customer.hangup(&call.customer_dialog).await.unwrap();
    crate::common::wait::wait_until(Duration::from_secs(3), || async {
        call.server.get_active_calls().is_empty()
    })
    .await
    .expect("customer BYE must stop the IVR and release the root session");
}

#[tokio::test]
async fn test_http_application_start_failure_preserves_call() {
    for inbound in [false, true] {
        let call = CallerIvrHandoff::connected(false, inbound).await;
        for (target, status) in [
            ("8999", axum::http::StatusCode::UNPROCESSABLE_ENTITY),
            ("+12025550123", axum::http::StatusCode::FORBIDDEN),
            (
                "skill-group:missing",
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            assert_eq!(
                call.http_transfer(target, serde_json::json!({})).await,
                status
            );
        }
        assert_eq!(
            call.http_transfer("888", serde_json::json!({"Authorization":"forbidden"}))
                .await,
            axum::http::StatusCode::BAD_REQUEST
        );
        let status = call.http_transfer("889", serde_json::json!({})).await;
        assert!(
            status.is_server_error(),
            "app start failure must reach HTTP caller: {status}"
        );
        sleep(Duration::from_millis(100)).await;
        for ua in [&call.agent, &call.customer] {
            assert!(
                !ua.process_dialog_events()
                    .await
                    .unwrap()
                    .iter()
                    .any(|event| matches!(event, TestUaEvent::CallTerminated(_))),
                "failed transfer must preserve both parties"
            );
        }
        assert_eq!(call.owner.snapshot().unwrap().leg_count, 2);
        let packet = crate::common::rtp_utils::RtpPacket::new(0, 99, 15840, 4567, vec![0x44; 160]);
        call.customer_rtp
            .send_to(&packet.encode(), call.customer_endpoint)
            .await
            .unwrap();
        let mut buffer = [0; 2048];
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (len, _) = call.agent_rtp.recv_from(&mut buffer).await.unwrap();
                if crate::common::rtp_utils::RtpPacket::decode(&buffer[..len])
                    .is_ok_and(|packet| packet.payload == vec![0x44; 160])
                {
                    break;
                }
            }
        })
        .await
        .expect("original bridge must still forward voice");
        assert_eq!(
            call.http_transfer("888", serde_json::json!({})).await,
            axum::http::StatusCode::OK
        );
        call.customer.hangup(&call.customer_dialog).await.unwrap();
    }
}

#[tokio::test]
async fn test_http_application_route_uses_transfer_headers() {
    for inbound in [false, true] {
        let call = CallerIvrHandoff::connected(true, inbound).await;
        assert_eq!(
            call.http_transfer("890", serde_json::json!({"X-Route-Mode":"survey"}))
                .await,
            axum::http::StatusCode::OK
        );
        let mut buffer = [0; 2048];
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (len, _) = call.customer_rtp.recv_from(&mut buffer).await.unwrap();
                if crate::common::rtp_utils::RtpPacket::decode(&buffer[..len]).is_ok_and(|packet| {
                    packet
                        .payload
                        .iter()
                        .any(|byte| !matches!(byte, 0xff | 0x7f))
                }) {
                    break;
                }
            }
        })
        .await
        .expect("matched application must play customer audio");
        call.customer.hangup(&call.customer_dialog).await.unwrap();
    }
}

#[tokio::test]
async fn test_http_named_ivr_passes_headers_to_provider() {
    for inbound in [false, true] {
        let capture = crate::common::webhook_capture::WebhookCapture::start_with_response(
            &["/hook", "/hook/{event}"],
            serde_json::json!({"type":"hangup"}),
        )
        .await;
        let call = CallerIvrHandoff::connected(false, inbound).await;
        std::fs::write(call._ivr.path(), format!("[ivr]\nname = \"handoff-menu\"\nivr_mode = \"step\"\n[ivr.provider]\nurl = \"{}\"\n", capture.url)).unwrap();
        let target = format!(
            "ivr:{}",
            call._ivr.path().file_stem().unwrap().to_str().unwrap()
        );
        assert_eq!(
            call.http_transfer(&target, serde_json::json!({"X-Context-Id":"survey-direct"}))
                .await,
            axum::http::StatusCode::OK
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if !capture.received.lock().unwrap().is_empty() {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("IVR provider must receive start request");
        let requests = std::mem::take(&mut *capture.received.lock().unwrap());
        assert!(
            requests
                .iter()
                .any(|request| request["sip_headers"]
                    .as_object()
                    .is_some_and(|headers| headers
                        .iter()
                        .any(|(name, value)| name.eq_ignore_ascii_case("X-Context-Id")
                            && value == "survey-direct"))),
            "provider request missing transfer headers"
        );
    }
}

/// A REFER blind transfer to a REGISTERED AGENT target must carry the same
/// dial intent as the CTI transfer path on the target's INVITE: the RFC 7433
/// UUI declares the root session id (`session-id` correlation for the
/// target's side) plus `leg=agent`, and the target leg uses the agent-leg
/// Call-ID scheme. (2026-11-05: the in-session REFER used to dial the target
/// with empty headers / no purpose — the CTI path carried the UUI, the
/// REFER path didn't, so the transfer target lost its call correlation.)
#[tokio::test]
async fn test_inbound_refer_to_registered_agent_carries_session_id_uui() {
    assert_refer_agent_identity(&[0, 1], &[None, Some("0b9e6c1e1b404e8f")]).await;
}

#[tokio::test]
async fn test_inbound_refer_contact_cannot_claim_another_agent() {
    assert_refer_agent_identity(&[2], &[None]).await;
}

async fn assert_refer_agent_identity(target_kinds: &[u8], inherited_roots: &[Option<&str>]) {
    let _ = tracing_subscriber::fmt::try_init();
    for &target_kind in target_kinds {
        let registered_target = target_kind != 0;
        for &inherited_root in inherited_roots {
            let mut config = crate::common::test_helpers::test_proxy_config(
                portpicker::pick_unused_port().unwrap(),
            );
            config.media_proxy = MediaProxyMode::All;
            let mut users = crate::common::test_helpers::standard_test_users();
            for user in &mut users {
                user.is_support_webrtc = false;
            }
            use crate::common::agent_registry::StaticRegistry;
            use rustpbx::call::app::agent_registry::AgentRegistry;
            let registry = Arc::new(StaticRegistry::default());
            let gateway = RwiGateway::new();
            let mut events = gateway.subscribe_events();
            let gateway = Arc::new(parking_lot::RwLock::new(gateway));
            let server = Arc::new(
                E2eTestServer::start_with_inject(
                    config,
                    E2eTestServerInject {
                        users,
                        agent_registry: Some(registry.clone()),
                        rwi_gateway: Some(gateway),
                        ..Default::default()
                    },
                )
                .await
                .expect("E2E server start failed"),
            );

            let alice = server
                .create_ua("alice")
                .await
                .expect("create alice failed");
            let bob = server.create_ua("bob").await.expect("create bob failed");
            let bob_sdp = "v=0\r\n\
        o=- 789012 789012 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 54321 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
                .to_string();

            // Alice (customer) calls Bob; Bob answers.
            let alice_sdp = "v=0\r\n\
        o=- 123456 123456 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 12345 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
                .to_string();
            let incoming_headers = inherited_root
                .map(|root| {
                    vec![(
                        "User-to-User".into(),
                        format!("{root};encoding=hex;purpose=call-center"),
                    )]
                })
                .unwrap_or_default();
            let caller_handle = rustpbx::utils::spawn({
                let a = alice.clone();
                let sdp = alice_sdp.clone();
                async move {
                    a.make_call_with_headers("bob", Some(sdp), incoming_headers)
                        .await
                }
            });
            let mut bob_dialog_id = None;
            for _ in 0..50 {
                let events = bob
                    .process_dialog_events()
                    .await
                    .expect("process events failed");
                for event in events {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        bob.answer_call(&id, Some(bob_sdp.clone()))
                            .await
                            .expect("bob answer failed");
                        bob_dialog_id = Some(id.clone());
                        break;
                    }
                }
                if bob_dialog_id.is_some() {
                    break;
                }
                sleep(Duration::from_millis(100)).await;
            }
            assert!(bob_dialog_id.is_some(), "Bob should receive the call");
            let _ = tokio::time::timeout(Duration::from_secs(5), caller_handle)
                .await
                .expect("call setup timed out")
                .expect("call failed");

            // The root session id the UUI must carry — the owning session of the
            // original call (registry-resolved from the transferor's dialog).
            let calls = &server.server_ref.active_call_registry;
            let owner = calls
                .get_handle_by_dialog(&bob_dialog_id.as_ref().unwrap().call_id)
                .expect("original call must resolve for REFER");
            let root_session_id = inherited_root.unwrap_or(owner.session_id()).to_string();
            if inherited_root.is_some() {
                assert_ne!(
                    root_session_id,
                    owner.session_id(),
                    "child and root IDs must be distinct"
                );
            }

            // Charlie (registered agent) answers the transferred call.
            let charlie = server
                .create_ua("charlie")
                .await
                .expect("create charlie failed");
            let charlie_uri = format!("sip:charlie@127.0.0.1:{}", charlie.local_port());
            // The SIP extension differs from the canonical agent ID. Lookup must
            // use the registry's URI mapping, rather than treating charlie as an ID.
            let agent_uri = match target_kind {
                0 | 1 => server.server_ref.locator
                    .lookup(&charlie_uri.parse().unwrap()).await.unwrap()[0]
                    .registered_aor.as_ref().expect("registered canonical AOR").to_string(),
                _ => format!("sip:bob@127.0.0.1:{}", charlie.local_port()),
            };
            registry
                .register(
                    "agent-charlie".into(),
                    "Charlie".into(),
                    agent_uri.clone(),
                    vec![],
                    1,
                )
                .await
                .unwrap();
            if target_kind == 2 {
                // The Refer-To user also matches an unrelated agent ID.
                registry
                    .register(
                        "charlie".into(),
                        "Other agent".into(),
                        "sip:other@127.0.0.1".into(),
                        vec![],
                        1,
                    )
                    .await
                    .unwrap();
                // A non-agent's arbitrary Contact user must not claim another agent.
                let aor = "sip:charlie@127.0.0.1".parse().unwrap();
                let mut location = server
                    .server_ref
                    .locator
                    .lookup(&aor)
                    .await
                    .unwrap()
                    .remove(0);
                location.aor = agent_uri.parse().unwrap();
                location.registered_aor = Some(aor);
                server
                    .server_ref
                    .locator
                    .register("charlie", Some("127.0.0.1"), location)
                    .await
                    .unwrap();
            }
            let charlie_sdp = "v=0\r\n\
        o=- 111111 111111 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 33333 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
                .to_string();
            let mut ringing_events = server
                .server_ref
                .rwi_gateway
                .as_ref()
                .unwrap()
                .read()
                .subscribe_events();
            let charlie_clone = charlie.clone();
            let charlie_answer_handle = rustpbx::utils::spawn(async move {
                let mut charlie_dialog_id = None;
                for _ in 0..50 {
                    let events = charlie_clone
                        .process_dialog_events()
                        .await
                        .expect("charlie events failed");
                    for event in events {
                        if let TestUaEvent::IncomingCall(id, _) = event {
                            charlie_clone.send_ringing(&id, None).await.unwrap();
                            tokio::time::timeout(Duration::from_secs(3), async {
                                loop {
                                    let entry = ringing_events.recv().await.unwrap();
                                    if entry.event.event_type == "call_ringing"
                                        && entry.event.payload["leg_id"]
                                            .as_str()
                                            .is_some_and(|id| id.starts_with("transfer-"))
                                    {
                                        break;
                                    }
                                }
                            })
                            .await
                            .expect("REFER target must deliver its ringing event");
                            charlie_clone
                                .answer_call(&id, Some(charlie_sdp.clone()))
                                .await
                                .expect("charlie answer failed");
                            charlie_dialog_id = Some(id);
                            break;
                        }
                    }
                    if charlie_dialog_id.is_some() {
                        break;
                    }
                    sleep(Duration::from_millis(100)).await;
                }
                charlie_dialog_id
            });
            sleep(Duration::from_millis(300)).await;

            // Bob (the transferor) blind-transfers to the registered agent via
            // in-dialog REFER — the URL-handler / panel single-step path with the
            // CTI switch off.
            let refer_target = if registered_target {
                "sip:charlie@127.0.0.1".to_string()
            } else {
                charlie_uri.clone()
            };
            let refer_status = bob
                .send_refer(bob_dialog_id.as_ref().unwrap(), &refer_target)
                .await
                .expect("send_refer failed");
            assert_eq!(refer_status, 202, "REFER should be accepted with 202");

            let charlie_dialog_id =
                tokio::time::timeout(Duration::from_secs(5), charlie_answer_handle)
                    .await
                    .expect("Charlie answer timeout")
                    .expect("charlie answer task failed");
            assert!(
                charlie_dialog_id.is_some(),
                "Charlie should receive and answer the transfer call"
            );

            // The transferred INVITE must declare the root session id + the
            // `leg=agent` dial intent (CTI-path parity).
            let uui = charlie
                .incoming_invite_header(charlie_dialog_id.as_ref().unwrap(), "User-to-User")
                .await;
            let uui = uui.unwrap_or_default();
            if target_kind == 2 {
                assert!(
                    uui.is_empty(),
                    "a Contact username must not claim an agent: {uui}"
                );
            } else {
                assert!(
                    uui.to_ascii_lowercase().contains("purpose=call-center"),
                    "target INVITE must carry the CC UUI, got {uui:?}"
                );
                assert!(
                    uui.contains("leg=agent"),
                    "target INVITE must declare leg=agent, got {uui:?}"
                );
                let root = uui.split(';').next().unwrap_or_default().trim().to_string();
                assert_eq!(
                    root, root_session_id,
                    "UUI root must be the original call's session id: uui={uui:?} root_session_id={root_session_id}"
                );
            }
            let final_state = charlie_dialog_id.unwrap();
            assert!(!final_state.call_id.is_empty());
            if target_kind != 2 {
                assert_eq!(final_state.call_id, owner.session_id(),
                    "UUI root inheritance must not change the first agent leg's SIP Call-ID");
            }
            bob.hangup(bob_dialog_id.as_ref().unwrap()).await.unwrap();
            charlie.hangup(&final_state).await.unwrap();
            let records = server
                .cdr_capture
                .wait_for_records(1, Duration::from_secs(5))
                .await
                .expect("transferred call must publish its CDR");
            assert_eq!(
                records[0].session_id.as_deref(),
                Some(root_session_id.as_str())
            );
            let mut target_ringing = Vec::new();
            let mut hangups = Vec::new();
            while let Ok(entry) = events.try_recv() {
                if entry.event.event_type == "call_ringing"
                    && entry.event.payload["agent_id"] == "agent-charlie"
                {
                    target_ringing.push(entry.event.clone());
                }
                if entry.event.event_type == "call_hangup" {
                    hangups.push(entry.event);
                }
            }
            if target_kind == 2 {
                assert!(
                    target_ringing.is_empty(),
                    "ordinary extension must not inherit an agent"
                );
            } else {
                assert_eq!(
                    target_ringing.len(),
                    1,
                    "target leg must use its canonical agent identity"
                );
                assert_eq!(target_ringing[0].payload["leg_role"], "agent");
                assert_eq!(target_ringing[0].payload["session_id"], root_session_id);
                assert!(
                    hangups.iter().any(|event| event.payload["leg_id"]
                        == target_ringing[0].payload["leg_id"]
                        && event.payload["leg_role"] == "agent"
                        && event.payload["session_id"] == root_session_id),
                    "the same target leg must report its teardown"
                );
            }
            server.stop();
        }
    }
}

/// Vendor scenario (RWI `seat_transfer_release`, V1.1): a queue agent hands
/// the customer to a satisfaction IVR via SIP REFER and then leaves with her
/// own BYE. The transfer callback and the agent leg's leg-scoped hangup carry
/// the IDENTICAL release object (correlated by `operation_id`); the
/// whole-call teardown stays clean. Single-node shape: the queue dispatch
/// stamps the dialed agent leg's identity (core registry lookup), so the
/// transferor leg is agent-attributed at REFER time.
#[tokio::test]
async fn test_agent_refer_to_ivr_publishes_the_seat_transfer_release() {
    use crate::common::agent_registry::StaticRegistry;

    let _ = tracing_subscriber::fmt::try_init();

    const QUEUE_NAME: &str = "seat_entry_queue";
    const ENTRY_NUMBER: &str = "8001";
    const IVR_NUMBER: &str = "888";
    const WEBHOOK_EVENTS: &[&str] = &[
        "call_created",
        "call_answered",
        "call_transferred",
        "queue_joined",
        "queue_agent_connected",
        "call_hangup",
    ];

    let capture = WebhookCapture::start().await;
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

    let mut config = ProxyConfig {
        addr: "127.0.0.1".to_string(),
        udp_port: Some(portpicker::pick_unused_port().unwrap_or(15060)),
        modules: Some(vec![
            "auth".to_string(),
            "registrar".to_string(),
            "call".to_string(),
        ]),
        media_proxy: MediaProxyMode::All,
        ..Default::default()
    };
    config.route_originated_calls = false;
    config.queues.insert(
        QUEUE_NAME.to_string(),
        RouteQueueConfig {
            name: Some(QUEUE_NAME.to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "sip:agent@127.0.0.1".to_string(),
                    label: Some("Seat Agent".to_string()),
                }],
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let ivr = tempfile::NamedTempFile::with_suffix(".toml").unwrap();
    std::fs::write(ivr.path(), r#"
[ivr]
name = "satisfaction_ivr"
ivr_mode = "tree"
[ivr.root]
greeting = "fixtures/sample.wav"
timeout_ms = 60000
max_retries = 10
timeout_action = { type = "repeat" }
"#).unwrap();
    config.routes = Some(vec![
        RouteRule {
            name: "seat_entry".to_string(),
            priority: 10,
            match_conditions: MatchConditions {
                to_user: Some(ENTRY_NUMBER.to_string()),
                ..Default::default()
            },
            action: RouteAction {
                queue: Some(QUEUE_NAME.to_string()),
                ..Default::default()
            },
            ..Default::default()
        },
        RouteRule {
            name: "satisfaction_ivr".to_string(),
            priority: 10,
            match_conditions: MatchConditions {
                to_user: Some(IVR_NUMBER.to_string()),
                ..Default::default()
            },
            action: RouteAction {
                app: Some("ivr".to_string()),
                app_params: Some(serde_json::json!({"file": ivr.path().to_str().unwrap()})),
                ..Default::default()
            },
            ..Default::default()
        },
    ]);

    let server = Arc::new(
        E2eTestServer::start_with_inject(
            config,
            E2eTestServerInject {
                queue_enricher: None,
                users: vec![
                    SipUser {
                        id: 1,
                        username: "alice".to_string(),
                        password: Some("password123".to_string()),
                        enabled: true,
                        realm: Some("127.0.0.1".to_string()),
                        ..Default::default()
                    },
                    SipUser {
                        id: 2,
                        username: "agent".to_string(),
                        password: Some("password".to_string()),
                        enabled: true,
                        realm: Some("127.0.0.1".to_string()),
                        ..Default::default()
                    },
                ],
                session_hook: None,
                agent_registry: Some(StaticRegistry::with_agents(&[("agent", "Seat Agent")])),
                rwi_gateway: Some(gateway),
                #[cfg(feature = "addon-cc")]
                cc_policy_db: None,
            },
        )
        .await
        .expect("E2E server start failed"),
    );

    let alice = server.create_ua("alice").await.expect("create alice failed");
    let agent = server.create_ua("agent").await.expect("create agent failed");

    let alice_sdp = "v=0\r\n\
        o=- 123456 123456 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 12347 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
        .to_string();
    let agent_sdp = "v=0\r\n\
        o=- 789014 789014 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 33335 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n"
        .to_string();

    // The customer enters the queue; the dispatched agent answers.
    let caller_handle = rustpbx::utils::spawn({
        let a = alice.clone();
        let sdp = alice_sdp.clone();
        async move { a.make_call(ENTRY_NUMBER, Some(sdp)).await }
    });
    let agent_answer = rustpbx::utils::spawn({
        let agent = agent.clone();
        let sdp = agent_sdp.clone();
        async move {
            for _ in 0..150 {
                for event in agent.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        agent.answer_call(&id, Some(sdp)).await.expect("agent answer failed");
                        return id;
                    }
                }
                sleep(Duration::from_millis(100)).await;
            }
            panic!("queue dispatch must reach the agent");
        }
    });
    let agent_dialog = tokio::time::timeout(Duration::from_secs(10), agent_answer)
        .await
        .expect("agent answer timeout")
        .expect("agent answer task failed");
    let alice_dialog = tokio::time::timeout(Duration::from_secs(5), caller_handle)
        .await
        .expect("caller timeout")
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let events = capture.received.lock().unwrap().clone();
            if events.iter().any(|v| v["event_type"] == "queue_agent_connected") { break; }
            sleep(Duration::from_millis(50)).await;
        }
    }).await.expect("queue must report the agent connection");

    // The agent hands the customer to the satisfaction IVR and leaves.
    let refer_target = format!("sip:{}@{}", IVR_NUMBER, server.proxy_addr);
    assert_eq!(
        agent.send_refer(&agent_dialog, &refer_target).await.unwrap(),
        202
    );
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            for event in agent.process_dialog_events().await.unwrap() {
                if let TestUaEvent::ReferNotify(_, body, state) = event {
                    if state.starts_with("terminated") {
                        assert!(body.starts_with("SIP/2.0 200"), "{body}");
                        return;
                    }
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("satisfaction IVR handoff final NOTIFY");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let events = capture.received.lock().unwrap().clone();
            if events.iter().any(|v| v["event_type"] == "call_transferred") { break; }
            sleep(Duration::from_millis(50)).await;
        }
    }).await.expect("webhook must receive call_transferred for the seat transfer");
    let transferred = {
        let events = capture.received.lock().unwrap().clone();
        events.iter().find(|v| v["event_type"] == "call_transferred").cloned().unwrap()
    };
    let release = transferred["event"]["seat_transfer_release"]
        .as_object()
        .expect("the agent-attributed IVR transfer carries the seat release")
        .clone();
    assert_eq!(release["source_agent_id"], "agent");
    assert_eq!(
        release["target_type"], transferred["event"]["transfer_target_type"],
        "target_type mirrors the transfer callback's vocabulary (a routed app target reports route_point)",
    );
    assert_eq!(release["target_type"], "route_point");
    assert!(
        release["target"].as_str().unwrap_or("").contains(IVR_NUMBER),
        "target keeps the dialed number: {release:?}",
    );
    assert!(
        release["operation_id"].as_str().is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()),
        "operation_id is a UUID: {release:?}",
    );
    assert_eq!(
        release["root_session_id"], transferred["event"]["call_id"],
        "root_session_id is the logical root of the queue call: {release:?}",
    );

    // The transferor leaves with her own BYE: the leg hangup repeats the
    // IDENTICAL object and keeps the real reason.
    agent.hangup(&agent_dialog).await.unwrap();
    let leg_hangup = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let events = capture.received.lock().unwrap().clone();
            if let Some(ev) = events.iter().find(|v|
                v["event_type"] == "call_hangup" && v["event"]["scope"] == "leg"
                && v["event"].get("seat_transfer_release").is_some())
            {
                return Some(ev.clone());
            }
            sleep(Duration::from_millis(50)).await;
        }
    }).await.expect("agent leg hangup must carry the seat release")
    .expect("the matching hangup existed");
    assert_eq!(leg_hangup["event"]["reason"], "UasBye", "real reason preserved");
    assert_eq!(leg_hangup["event"]["hangup_by"], "agent");
    assert_eq!(
        leg_hangup["event"]["seat_transfer_release"],
        serde_json::Value::Object(release.clone()),
        "E2 carries the same object as E1",
    );

    // The customer ends the satisfaction call: the whole-call teardown is clean.
    alice.hangup(&alice_dialog).await.unwrap();
    let call_hangup = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let events = capture.received.lock().unwrap().clone();
            if let Some(ev) = events.iter().find(|v|
                v["event_type"] == "call_hangup" && v["event"]["scope"] == "call")
            {
                return Some(ev.clone());
            }
            sleep(Duration::from_millis(50)).await;
        }
    }).await.expect("whole-call teardown must arrive")
    .expect("the session teardown existed");
    assert!(
        call_hangup["event"].get("seat_transfer_release").is_none(),
        "the whole-call hangup never carries a seat release: {:?}",
        call_hangup["event"],
    );

    server.stop();
}
