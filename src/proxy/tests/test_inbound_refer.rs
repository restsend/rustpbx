//! Inbound REFER configuration. Real subscription/lifecycle coverage lives in proxy_e2e.

use crate::config::ProxyConfig;

#[test]
fn inbound_refer_in_session_defaults_enabled() {
    let config = ProxyConfig::default();
    assert!(
        config.inbound_refer_in_session,
        "blind inbound REFERs must execute in-session by default"
    );
}

/// Queue dispatch uses a dynamic agent leg; attended REFER must preserve
/// the existing customer and consultation dialogs through the handoff.
#[tokio::test]
async fn attended_refer_from_queue_agent_preserves_existing_dialogs() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    use super::e2e_test_server::E2eTestServer;
    use super::test_ua::TestUaEvent;
    use crate::proxy::routing::{
        MatchConditions, RouteAction, RouteQueueConfig, RouteQueueStrategyConfig,
        RouteQueueTargetConfig, RouteRule,
    };
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    let mut config = ProxyConfig::default();
    config.media_proxy = crate::config::MediaProxyMode::All;

    // The transfer-room fallback path: opt out of the REFER-Replaces relay.
    config.refer_replaces_relay = false;
    config.queues.insert(
        "support".into(),
        RouteQueueConfig {
            name: Some("support".into()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "sip:bob@127.0.0.1".into(),
                    label: None,
                }],
                ..Default::default()
            },
            accept_immediately: false,
            ..Default::default()
        },
    );
    config.routes = Some(vec![RouteRule {
        direction: Default::default(),
        name: "support".into(),
        priority: 10,
        match_conditions: MatchConditions {
            to_user: Some("support".into()),
            ..Default::default()
        },
        action: RouteAction {
            queue: Some("support".into()),
            ..Default::default()
        },
        ..Default::default()
    }]);
    let server = E2eTestServer::start_with_config(config).await.unwrap();
    for mut user in super::test_helpers::standard_test_users() {
        user.is_support_webrtc = false;
        server
            .server_ref
            .user_backend
            .create_user(user)
            .await
            .unwrap();
    }
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let mut calls = Vec::new();
    for (caller, callee, target) in [(&alice, &bob, "support"), (&bob, &charlie, "charlie")] {
        let caller = caller.clone();
        let offer = sdp.clone();
        let dial =
            crate::utils::spawn(
                async move { caller.make_call(target, Some(offer)).await.unwrap() },
            );
        let incoming = timeout(Duration::from_secs(5), async {
            loop {
                for event in callee.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        callee.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        calls.push((dial.await.unwrap(), incoming));
    }
    bob.send_reinvite(&calls[0].1, Some(sdp.replace("sendrecv", "sendonly")))
        .await
        .unwrap();
    let consult = &calls[1].0;
    let replaces = format!(
        "{};to-tag={};from-tag={}",
        consult.call_id, consult.remote_tag, consult.local_tag
    );
    let target = format!(
        "sip:charlie@{}?Replaces={}",
        server.proxy_addr,
        urlencoding::encode(&replaces)
    );
    assert_eq!(bob.send_refer(&calls[0].1, &target).await.unwrap(), 202);
    timeout(Duration::from_secs(8), async {
        loop {
            for ua in [&alice, &bob, &charlie] {
                ua.process_dialog_events().await.unwrap();
            }
            if let Some(room) = server
                .server_ref
                .conference_server
                .list_conferences_detail()
                .await
                .into_iter()
                .find(|room| room.participant_count() == 2)
            {
                assert!(room.focus_uri.is_none());
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("queue agent REFER must join the surviving dialogs");
    bob.hangup(&calls[0].1).await.unwrap();
    bob.hangup(&calls[1].0).await.unwrap();
    assert_eq!(server.registry.count(), 2);
    alice.hangup(&calls[0].0).await.unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            // Keep every UA polled: the final attended-REFER NOTIFY is still
            // in flight to the transferor when the room first appears, and an
            // unpolled test UA would let it time out (5 s) instead of ACKing.
            for ua in [&alice, &bob, &charlie] {
                ua.process_dialog_events().await.unwrap();
            }
            if server.registry.count() == 0 {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("customer departure must release both transferred sessions");
    server.stop();
}

/// Attended transfer then the transfer TARGET holds: the held party (the
/// customer) must receive the hold re-INVITE routed through the partner
/// session. After the transferor departs, the in-session bridged peer is the
/// retired consult dialog — without the cross-session partner routing the
/// hold never reaches the customer (regression: no hold music, then silence +
/// garbage after resume, prd 2026-11-12 audio_f4).
#[tokio::test]
async fn attended_transfer_hold_reaches_customer_via_partner_session() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    use super::e2e_test_server::E2eTestServer;
    use super::test_ua::TestUaEvent;
    use crate::proxy::routing::{
        MatchConditions, RouteAction, RouteQueueConfig, RouteQueueStrategyConfig,
        RouteQueueTargetConfig, RouteRule,
    };
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    let mut config = ProxyConfig::default();
    config.media_proxy = crate::config::MediaProxyMode::All;

    // The transfer-room fallback path: opt out of the REFER-Replaces relay.
    config.refer_replaces_relay = false;
    config.queues.insert(
        "support".into(),
        RouteQueueConfig {
            name: Some("support".into()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "sip:bob@127.0.0.1".into(),
                    label: None,
                }],
                ..Default::default()
            },
            accept_immediately: false,
            ..Default::default()
        },
    );
    config.routes = Some(vec![RouteRule {
        direction: Default::default(),
        name: "support".into(),
        priority: 10,
        match_conditions: MatchConditions {
            to_user: Some("support".into()),
            ..Default::default()
        },
        action: RouteAction {
            queue: Some("support".into()),
            ..Default::default()
        },
        ..Default::default()
    }]);
    let server = E2eTestServer::start_with_config(config).await.unwrap();
    for mut user in super::test_helpers::standard_test_users() {
        user.is_support_webrtc = false;
        server
            .server_ref
            .user_backend
            .create_user(user)
            .await
            .unwrap();
    }
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let mut calls = Vec::new();
    for (caller, callee, target) in [(&alice, &bob, "support"), (&bob, &charlie, "charlie")] {
        let caller = caller.clone();
        let offer = sdp.clone();
        let dial =
            crate::utils::spawn(
                async move { caller.make_call(target, Some(offer)).await.unwrap() },
            );
        let incoming = timeout(Duration::from_secs(5), async {
            loop {
                for event in callee.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        callee.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        calls.push((dial.await.unwrap(), incoming));
    }
    bob.send_reinvite(&calls[0].1, Some(sdp.replace("sendrecv", "sendonly")))
        .await
        .unwrap();
    let consult = &calls[1].0;
    let replaces = format!(
        "{};to-tag={};from-tag={}",
        consult.call_id, consult.remote_tag, consult.local_tag
    );
    let target = format!(
        "sip:charlie@{}?Replaces={}",
        server.proxy_addr,
        urlencoding::encode(&replaces)
    );
    assert_eq!(bob.send_refer(&calls[0].1, &target).await.unwrap(), 202);
    timeout(Duration::from_secs(8), async {
        loop {
            for ua in [&alice, &bob, &charlie] {
                ua.process_dialog_events().await.unwrap();
            }
            if let Some(room) = server
                .server_ref
                .conference_server
                .list_conferences_detail()
                .await
                .into_iter()
                .find(|room| room.participant_count() == 2)
            {
                assert!(room.focus_uri.is_none());
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("queue agent REFER must join the surviving dialogs");

    // Transferor departs: BYE the consult dialog and the customer-side
    // dialog (the client exits the call entirely after completing a
    // transfer). The room keeps the customer and the transfer target.
    bob.hangup(&calls[1].0).await.unwrap();
    bob.hangup(&calls[0].1).await.unwrap();
    // Wait briefly for the PBX to process Bob's BYEs while keeping the two
    // surviving conference participants intact, then drain any UA events.
    super::wait::wait_until(Duration::from_secs(2), || async {
        server
            .server_ref
            .conference_manager
            .list_conferences_detail()
            .await
            .into_iter()
            .any(|room| room.participant_count() == 2)
    })
    .await
    .expect("surviving conference participants must remain active");
    for ua in [&alice, &charlie] {
        ua.process_dialog_events().await.unwrap();
    }

    // The transfer target holds: the hold re-INVITE must reach the CUSTOMER
    // (sendonly) via the cross-session partner routing.
    charlie
        .send_reinvite(&calls[1].1, Some(sdp.replace("sendrecv", "sendonly")))
        .await
        .unwrap();
    let alice_dialog = calls[0].0.clone();
    timeout(Duration::from_secs(8), async {
        loop {
            for event in alice.process_dialog_events().await.unwrap() {
                if let TestUaEvent::CallUpdated(id, method, Some(body)) = event {
                    if id == alice_dialog
                        && method == rsipstack::sip::Method::Invite
                        && body.contains("a=sendonly")
                    {
                        return true;
                    }
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("hold re-INVITE must reach the customer via the partner session");

    // Unhold: the customer must be restored (sendrecv re-INVITE).
    charlie.send_reinvite(&calls[1].1, Some(sdp.clone())).await.unwrap();
    timeout(Duration::from_secs(8), async {
        loop {
            for event in alice.process_dialog_events().await.unwrap() {
                if let TestUaEvent::CallUpdated(id, method, Some(body)) = event {
                    if id == alice_dialog
                        && method == rsipstack::sip::Method::Invite
                        && body.contains("a=sendrecv")
                    {
                        return true;
                    }
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("unhold re-INVITE must reach the customer via the partner session");

    // Cleanup: target hangs up — the customer call must release cleanly.
    charlie.hangup(&calls[1].1).await.unwrap();
    timeout(Duration::from_secs(6), async {
        loop {
            alice.process_dialog_events().await.unwrap();
            if server.registry.count() == 0 {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("target departure must release the transferred customer call");
    server.stop();
}

/// Attended transfer via the REFER-Replaces chain (no transfer room): the
/// transferor's REFER is RELAYED to the customer's UA, which executes the
/// standard transferee role — INVITE(Replaces=<consult dialog>) — and the
/// replacement attaches as a normal in-session bridge on this node. Asserts
/// the whole chain: the REFER reaches the customer, the replacement INVITE
/// carries the Replaces header, no transfer room is created, the replaced
/// (consult) session releases, and A↔C stay in call.
#[tokio::test]
async fn attended_transfer_relayed_via_refer_replaces_without_room() {
    relay_attended_transfer(|uri| format!("<{uri}>")).await;
}

/// Display name, header parameter and a second embedded header must not end
/// up in the target or in the Replaces dialog identity.
#[tokio::test]
async fn attended_transfer_accepts_a_full_name_addr_refer_to() {
    relay_attended_transfer(|uri| format!("\"Charlie <Lager>\" <{uri}&Require=replaces>;x=y"))
        .await;
}

/// `refer_to` turns the target URI into the Refer-To value the transferor sends.
async fn relay_attended_transfer(refer_to: fn(&str) -> String) {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    use super::e2e_test_server::E2eTestServer;
    use super::test_ua::TestUaEvent;
    use crate::proxy::routing::{
        MatchConditions, RouteAction, RouteQueueConfig, RouteQueueStrategyConfig,
        RouteQueueTargetConfig, RouteRule,
    };
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    let mut config = ProxyConfig::default();
    config.media_proxy = crate::config::MediaProxyMode::All;
    config.queues.insert(
        "support".into(),
        RouteQueueConfig {
            name: Some("support".into()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "sip:bob@127.0.0.1".into(),
                    label: None,
                }],
                ..Default::default()
            },
            accept_immediately: false,
            ..Default::default()
        },
    );
    config.routes = Some(vec![RouteRule {
        direction: Default::default(),
        name: "support".into(),
        priority: 10,
        match_conditions: MatchConditions {
            to_user: Some("support".into()),
            ..Default::default()
        },
        action: RouteAction {
            queue: Some("support".into()),
            ..Default::default()
        },
        ..Default::default()
    }]);
    // The customer arrives via a Replaces-capable trunk (refer_replaces
    // defaults to true) — the REFER-Replaces relay path engages.
    config.modules = Some(vec![
        "acl".to_string(),
        "auth".to_string(),
        "registrar".to_string(),
        "call".to_string(),
    ]);
    config.trunks.insert(
        "pstn_test".to_string(),
        crate::proxy::routing::TrunkConfig {
            dest: "sip:pstn.example.com:5060".to_string(),
            inbound_hosts: vec!["127.0.0.1".to_string()],
            ..Default::default()
        },
    );
    let server = E2eTestServer::start_with_config(config).await.unwrap();
    for mut user in super::test_helpers::standard_test_users() {
        user.is_support_webrtc = false;
        server
            .server_ref
            .user_backend
            .create_user(user)
            .await
            .unwrap();
    }
    // Unregistered, unauthenticated trunk UA representing the inbound PSTN customer.
    let mut alice = super::test_ua::TestUa::new(super::test_ua::TestUaConfig {
        webrtc: false,
        username: "customer".to_string(),
        password: String::new(),
        realm: "127.0.0.1".to_string(),
        local_port: portpicker::pick_unused_port().unwrap_or(25000),
        proxy_addr: server.proxy_addr,
        extra_invite_headers: Vec::new(),
    });
    alice.start().await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let mut calls = Vec::new();
    for (caller, callee, target) in [(&alice, &bob, "support"), (&bob, &charlie, "charlie")] {
        let caller = caller.clone();
        let offer = sdp.clone();
        let dial =
            crate::utils::spawn(
                async move { caller.make_call(target, Some(offer)).await.unwrap() },
            );
        let incoming = timeout(Duration::from_secs(5), async {
            loop {
                for event in callee.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        callee.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        calls.push((dial.await.unwrap(), incoming));
    }
    bob.send_reinvite(&calls[0].1, Some(sdp.replace("sendrecv", "sendonly")))
        .await
        .unwrap();
    let consult = &calls[1].0;
    let replaces = format!(
        "{};to-tag={};from-tag={}",
        consult.call_id, consult.remote_tag, consult.local_tag
    );
    // The consult dialog's target identity carries the *branded realm* of the
    // transferor's registration (prod: a WSS-only domain like
    // `pbx.ruzhila.cn` with no UDP/TCP SIP route). A third-party transferee
    // (baresip / PSTN-style) dials the Refer-To host literally — against a
    // WSS-only realm that INVITE never reaches us and the transfer times out
    // (~15s failure NOTIFY; the 2026-11-19 prd-mac incident). The relay must
    // repoint the target at the node's routable SIP address before handing
    // the REFER to the transferee, so the REFER here deliberately carries a
    // realm the TestUa cannot dial.
    let target = format!(
        "sip:charlie@wss-only-realm.example.com?Replaces={}",
        urlencoding::encode(&replaces)
    );
    let status = bob
        .send_refer_value(&calls[0].1, &refer_to(&target))
        .await
        .unwrap();
    assert_eq!(status, 202);

    // The REFER must be RELAYED to the customer's UA (the transferee).
    let referred = timeout(Duration::from_secs(8), async {
        loop {
            for event in alice.process_dialog_events().await.unwrap_or_else(|e| {
                eprintln!("alice process_dialog_events error: {e}");
                Vec::new()
            }) {
                if let TestUaEvent::Referred(_, refer_to) = event {
                    return refer_to;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("REFER must be relayed to the customer UA");
    assert!(
        referred.contains("charlie") && referred.contains("Replaces="),
        "Refer-To must point at the transfer target with Replaces: {referred}"
    );
    assert!(
        referred.starts_with("<sip:charlie@") && referred.ends_with('>'),
        "RFC 8217: a Refer-To URI with `?` must be in angle brackets: {referred}"
    );
    assert!(
        referred.contains(&server.proxy_addr.to_string()),
        "Refer-To host must be repointed at the node's routable SIP address \
         (a third-party transferee dials the host literally — an unroutable \
         branded realm kills the transfer): {referred}"
    );
    assert!(
        !referred.contains("wss-only-realm.example.com"),
        "the unroutable branded realm must not survive the relay: {referred}"
    );

    // No transfer room may exist (the relay skips the room handshake).
    let rooms = server
        .server_ref
        .conference_server
        .list_conferences_detail()
        .await;
    assert!(
        !rooms.iter().any(|room| room.participant_count() >= 2),
        "REFER-Replaces chain must not create a transfer room"
    );

    // The customer executes the transferee role: INVITE(Replaces) → charlie
    // answers (the event loop runs concurrently with the INVITE); the
    // replacement bridges in a normal session.
    let charlie_replacement = std::sync::Arc::new(tokio::sync::Mutex::new(None));
    let charlie_replacement_loop = charlie_replacement.clone();
    let _replacement = tokio::select! {
        r = alice.execute_referred(&referred, Some(sdp.clone())) => {
            r.expect("customer replacement call must establish")
        }
        _ = async {
            loop {
                for event in charlie.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        charlie.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        *charlie_replacement_loop.lock().await = Some(id);
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        } => {
            panic!("charlie event loop ended unexpectedly");
        }
    };
    let charlie_replacement_dialog = charlie_replacement
        .lock()
        .await
        .clone()
        .expect("charlie replacement dialog must be captured");
    timeout(Duration::from_secs(8), async {
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                if let TestUaEvent::CallTerminated(id) = event {
                    if id == calls[1].0 {
                        return true;
                    }
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("replaced consult dialog must terminate once the replacement answers");

    // The transferee reports the replacement outcome on the implicit REFER
    // subscription. A STANDARD transferee (baresip) stamps the RFC 3515 `id`
    // parameter: `Event: refer;id=40999`. The server must match the package
    // token, deliver the deferred final NOTIFY to the transferor (bob) and
    // release its original (customer-side) leg.
    alice
        .send_refer_notify(&calls[0].0, 200, "refer;id=40999")
        .await
        .unwrap();

    timeout(Duration::from_secs(8), async {
        let mut notified = false;
        let mut released = false;
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                match event {
                    TestUaEvent::ReferNotify(id, status) => {
                        assert_eq!(id, calls[0].1, "final NOTIFY must ride the REFER dialog");
                        assert_eq!(status, 200, "transferor's final NOTIFY must carry 200");
                        notified = true;
                    }
                    TestUaEvent::CallTerminated(id) if id == calls[0].1 => {
                        released = true;
                    }
                    _ => {}
                }
            }
            if notified && released {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect(
        "transferor must get the final NOTIFY (Event: refer;id=…) and release its original leg",
    );

    // Charlie then hangs up the replacement — everything must release.
    charlie.hangup(&charlie_replacement_dialog).await.unwrap();
    timeout(Duration::from_secs(6), async {
        loop {
            for ua in [&alice, &bob, &charlie] {
                ua.process_dialog_events().await.unwrap();
            }
            if server.registry.count() == 0 {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("all transferred sessions must release after the replacement ends");
    server.stop();
}

/// Two registered phones, alice calling bob. Returns their dialogs.
async fn established_call(
    config: ProxyConfig,
) -> (
    super::e2e_test_server::E2eTestServer,
    super::test_ua::TestUa,
    super::test_ua::TestUa,
    rsipstack::dialog::DialogId,
    rsipstack::dialog::DialogId,
) {
    use super::test_ua::TestUaEvent;
    use std::time::Duration;

    let server = super::e2e_test_server::E2eTestServer::start_with_config(config)
        .await
        .unwrap();
    for mut user in super::test_helpers::standard_test_users() {
        user.is_support_webrtc = false;
        server
            .server_ref
            .user_backend
            .create_user(user)
            .await
            .unwrap();
    }
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let dial = {
        let alice = alice.clone();
        crate::utils::spawn(async move {
            alice
                .make_call("bob", Some(REFER_TEST_SDP.to_string()))
                .await
                .unwrap()
        })
    };
    let bob_dialog = next_event(&bob, Duration::from_secs(5), |event| match event {
        TestUaEvent::IncomingCall(id, _) => Some(id),
        _ => None,
    })
    .await
    .expect("bob must ring");
    bob.answer_call(&bob_dialog, Some(REFER_TEST_SDP.to_string()))
        .await
        .unwrap();
    let alice_dialog = dial.await.unwrap();
    (server, alice, bob, alice_dialog, bob_dialog)
}

const REFER_TEST_SDP: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n";

/// First event of `ua` that `pick` accepts.
async fn next_event<T>(
    ua: &super::test_ua::TestUa,
    within: std::time::Duration,
    pick: impl Fn(super::test_ua::TestUaEvent) -> Option<T>,
) -> Option<T> {
    let mut poll = tokio::time::interval(std::time::Duration::from_millis(20));
    tokio::time::timeout(within, async {
        loop {
            poll.tick().await;
            for event in ua.process_dialog_events().await.unwrap() {
                if let Some(found) = pick(event) {
                    return found;
                }
            }
        }
    })
    .await
    .ok()
}

/// Blind transfer with the Refer-To form desk phones send: the target rings.
#[tokio::test]
async fn blind_refer_accepts_display_name_and_header_parameters() {
    use super::test_ua::TestUaEvent;
    use std::time::Duration;

    let (server, _alice, bob, _, bob_dialog) = established_call(ProxyConfig::default()).await;
    let charlie = server.create_ua("charlie").await.unwrap();
    let refer_to = format!("\"Charlie\" <sip:charlie@{}>;x=y", server.proxy_addr);
    let status = bob.send_refer_value(&bob_dialog, &refer_to).await.unwrap();
    assert_eq!(status, 202);

    next_event(&charlie, Duration::from_secs(5), |event| {
        matches!(event, TestUaEvent::IncomingCall(..)).then_some(())
    })
    .await
    .expect("the Refer-To target must ring");
    server.stop();
}

/// RFC 7647 deprecates 202: a phone may accept our REFER with 200. Both mean
/// the same, a 603 still fails the transfer.
#[tokio::test]
async fn outgoing_refer_is_accepted_with_200_or_202() {
    use super::test_ua::TestUaEvent;
    use crate::call::domain::{CallCommand, LegId};
    use std::time::Duration;

    for (status, accepted) in [(200, true), (202, true), (603, false)] {
        let config = ProxyConfig {
            blind_transfer_use_refer: true,
            ..Default::default()
        };
        let (server, alice, _bob, _, _) = established_call(config).await;
        alice.set_refer_status(status);

        let session_id = server
            .wait_for_active_call(Duration::from_secs(5))
            .await
            .expect("active call");
        let handle = server.registry.get_handle(&session_id).unwrap();
        // The session refuses the transfer until it has processed alice's ACK.
        let mut retry = tokio::time::interval(Duration::from_millis(50));
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                retry.tick().await;
                let (completion, result) = tokio::sync::oneshot::channel();
                handle
                    .send_command(CallCommand::TransferWithCompletion {
                        leg_id: LegId::from("caller"),
                        target: "sip:charlie@example.com".to_string(),
                        headers: Default::default(),
                        completion: Some(completion),
                    })
                    .unwrap();
                match result.await.unwrap() {
                    Err(error) if error.contains("invalid state Initializing") => continue,
                    result => return result,
                }
            }
        })
        .await
        .expect("transfer must complete");

        let referred = next_event(&alice, Duration::from_secs(5), |event| match event {
            TestUaEvent::Referred(_, refer_to) => Some(refer_to),
            _ => None,
        })
        .await
        .expect("alice must get the REFER");
        assert_eq!(referred, "<sip:charlie@example.com>");
        assert_eq!(result.is_ok(), accepted, "{status}: {result:?}");
        server.stop();
    }
}

/// An unanswered outbound REFER must not stall the session for the 32 s RFC
/// 3261 Timer F window: peer BYE aborts it immediately, and a silent peer that
/// stays on the line times out at `REFER_RESPONSE_TIMEOUT` (~5 s).
#[tokio::test]
async fn outgoing_refer_unanswered_aborts_on_peer_bye_and_timeout() {
    use super::test_ua::TestUaEvent;
    use crate::call::domain::{CallCommand, LegId};
    use std::time::{Duration, Instant};

    async fn start_transfer_command(
        handle: crate::proxy::proxy_call::sip_session::SipSessionHandle,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let mut retry = tokio::time::interval(Duration::from_millis(50));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                retry.tick().await;
                let (completion, mut result_rx) = tokio::sync::oneshot::channel();
                handle
                    .send_command(CallCommand::TransferWithCompletion {
                        leg_id: LegId::from("caller"),
                        target: "sip:charlie@example.com".to_string(),
                        headers: Default::default(),
                        completion: Some(completion),
                    })
                    .unwrap();
                match tokio::time::timeout(Duration::from_millis(120), &mut result_rx).await {
                    Ok(Ok(Err(error))) if error.contains("invalid state Initializing") => continue,
                    Ok(Ok(res)) => {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let _ = tx.send(res);
                        return rx;
                    }
                    Ok(Err(e)) => panic!("completion channel dropped: {e}"),
                    Err(_) => return result_rx,
                }
            }
        })
        .await
        .expect("transfer command must start")
    }

    // Case 1: peer ignores REFER and immediately sends BYE.
    {
        let config = ProxyConfig {
            blind_transfer_use_refer: true,
            ..Default::default()
        };
        let (server, alice, bob, alice_dialog, _bob_dialog) = established_call(config).await;
        alice.set_refer_status(0);

        let session_id = server
            .wait_for_active_call(Duration::from_secs(5))
            .await
            .expect("active call");
        let handle = server.registry.get_handle(&session_id).unwrap();
        let result_rx = start_transfer_command(handle).await;

        let referred = next_event(&alice, Duration::from_secs(5), |event| match event {
            TestUaEvent::Referred(_, refer_to) => Some(refer_to),
            _ => None,
        })
        .await
        .expect("alice must receive the outbound REFER");
        assert_eq!(referred, "<sip:charlie@example.com>");

        let bye_started = Instant::now();
        alice.hangup(&alice_dialog).await.unwrap();

        let result = tokio::time::timeout(Duration::from_secs(8), result_rx)
            .await
            .expect("peer BYE must abort unanswered REFER well before 32s Timer F")
            .expect("completion channel must deliver result");
        assert!(result.is_err(), "aborted REFER must fail, got: {result:?}");
        assert!(
            bye_started.elapsed() < Duration::from_secs(8),
            "peer BYE must not stall REFER for Timer F, took {:?}",
            bye_started.elapsed()
        );

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let _ = alice.process_dialog_events().await;
                let _ = bob.process_dialog_events().await;
                if server.registry.count() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("session must tear down cleanly after peer BYE");
        server.stop();
    }

    // Case 2: peer stays silent (never replies, never sends BYE) -> times out at ~5s, not 32s.
    {
        let config = ProxyConfig {
            blind_transfer_use_refer: true,
            ..Default::default()
        };
        let (server, alice, _bob, _alice_dialog, _bob_dialog) = established_call(config).await;
        alice.set_refer_status(0);

        let session_id = server
            .wait_for_active_call(Duration::from_secs(5))
            .await
            .expect("active call");
        let handle = server.registry.get_handle(&session_id).unwrap();
        let started = Instant::now();
        let result_rx = start_transfer_command(handle).await;

        let referred = next_event(&alice, Duration::from_secs(5), |event| match event {
            TestUaEvent::Referred(_, refer_to) => Some(refer_to),
            _ => None,
        })
        .await
        .expect("alice must receive the outbound REFER");
        assert_eq!(referred, "<sip:charlie@example.com>");

        let result = tokio::time::timeout(Duration::from_secs(8), result_rx)
            .await
            .expect("silent REFER must time out at ~5s instead of 32s Timer F")
            .expect("completion channel must deliver result");
        let err = result.expect_err("silent REFER must fail with timeout");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(
            started.elapsed() >= Duration::from_secs(4),
            "REFER should wait for REFER_RESPONSE_TIMEOUT before timing out, elapsed={:?}",
            started.elapsed()
        );
        server.stop();
    }
}

/// Regression test for the relayed REFER + peer BYE stall:
/// When an attended REFER is relayed to a transferee UA that never responds to
/// the REFER and instead sends BYE, the relay must abort immediately (never
/// treating `Ok(None)` as 202), skip the transfer-room fallback, report 487 to
/// the transferor, and tear down the customer session without stalling 32 s.
#[tokio::test]
async fn relayed_refer_aborts_cleanly_when_transferee_sends_bye_without_answering() {
    use super::e2e_test_server::E2eTestServer;
    use super::test_ua::TestUaEvent;
    use crate::proxy::routing::{
        MatchConditions, RouteAction, RouteQueueConfig, RouteQueueStrategyConfig,
        RouteQueueTargetConfig, RouteRule, TrunkConfig,
    };
    use std::time::{Duration, Instant};
    use tokio::time::{sleep, timeout};

    let mut config = ProxyConfig::default();
    config.media_proxy = crate::config::MediaProxyMode::All;
    config.queues.insert(
        "support".into(),
        RouteQueueConfig {
            name: Some("support".into()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "sip:bob@127.0.0.1".into(),
                    label: None,
                }],
                ..Default::default()
            },
            accept_immediately: false,
            ..Default::default()
        },
    );
    config.routes = Some(vec![RouteRule {
        direction: Default::default(),
        name: "support".into(),
        priority: 10,
        match_conditions: MatchConditions {
            to_user: Some("support".into()),
            ..Default::default()
        },
        action: RouteAction {
            queue: Some("support".into()),
            ..Default::default()
        },
        ..Default::default()
    }]);
    config.modules = Some(vec![
        "acl".to_string(),
        "auth".to_string(),
        "registrar".to_string(),
        "call".to_string(),
    ]);
    config.trunks.insert(
        "pstn_test".to_string(),
        TrunkConfig {
            dest: "sip:pstn.example.com:5060".to_string(),
            inbound_hosts: vec!["127.0.0.1".to_string()],
            ..Default::default()
        },
    );
    let server = E2eTestServer::start_with_config(config).await.unwrap();
    for mut user in super::test_helpers::standard_test_users() {
        user.is_support_webrtc = false;
        server
            .server_ref
            .user_backend
            .create_user(user)
            .await
            .unwrap();
    }
    let mut alice = super::test_ua::TestUa::new(super::test_ua::TestUaConfig {
        webrtc: false,
        username: "customer".to_string(),
        password: String::new(),
        realm: "127.0.0.1".to_string(),
        local_port: portpicker::pick_unused_port().unwrap_or(25001),
        proxy_addr: server.proxy_addr,
        extra_invite_headers: Vec::new(),
    });
    alice.start().await.unwrap();
    // Simulate a transferee UA that never replies to incoming REFER.
    alice.set_refer_status(0);

    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = REFER_TEST_SDP.to_string();
    let mut calls = Vec::new();
    for (caller, callee, target) in [(&alice, &bob, "support"), (&bob, &charlie, "charlie")] {
        let caller = caller.clone();
        let offer = sdp.clone();
        let dial =
            crate::utils::spawn(
                async move { caller.make_call(target, Some(offer)).await.unwrap() },
            );
        let incoming = timeout(Duration::from_secs(5), async {
            loop {
                for event in callee.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        callee.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        calls.push((dial.await.unwrap(), incoming));
    }

    bob.send_reinvite(&calls[0].1, Some(sdp.replace("sendrecv", "sendonly")))
        .await
        .unwrap();
    let consult = &calls[1].0;
    let replaces = format!(
        "{};to-tag={};from-tag={}",
        consult.call_id, consult.remote_tag, consult.local_tag
    );
    let target = format!(
        "sip:charlie@{}?Replaces={}",
        server.proxy_addr,
        urlencoding::encode(&replaces)
    );
    assert_eq!(bob.send_refer(&calls[0].1, &target).await.unwrap(), 202);

    // Confirm the PBX relayed the REFER to alice (who does NOT reply).
    let referred = next_event(&alice, Duration::from_secs(5), |event| match event {
        TestUaEvent::Referred(_, refer_to) => Some(refer_to),
        _ => None,
    })
    .await
    .expect("REFER must be relayed to alice");
    assert!(referred.contains("Replaces="), "unexpected Refer-To: {referred}");

    // Alice hangs up without ever replying to REFER.
    let bye_started = Instant::now();
    alice.hangup(&calls[0].0).await.unwrap();

    // Bob must get the 487 final NOTIFY promptly (not 200, not 32s Timer F),
    // and the customer-side leg must tear down without entering a transfer room.
    let (notify_status, terminated) = timeout(Duration::from_secs(8), async {
        let mut notify_status = None;
        let mut terminated = false;
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                match event {
                    TestUaEvent::ReferNotify(id, status) if id == calls[0].1 => {
                        notify_status = Some(status);
                    }
                    TestUaEvent::CallTerminated(id) if id == calls[0].1 => {
                        terminated = true;
                    }
                    _ => {}
                }
            }
            if notify_status.is_some() && terminated {
                return (notify_status.unwrap(), terminated);
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("transferor must receive 487 NOTIFY and teardown promptly after transferee BYE");
    assert_eq!(notify_status, 487, "aborted REFER relay must report 487");
    assert!(terminated);
    assert!(
        bye_started.elapsed() < Duration::from_secs(8),
        "teardown stalled after transferee BYE: {:?}",
        bye_started.elapsed()
    );

    let rooms = server
        .server_ref
        .conference_server
        .list_conferences_detail()
        .await;
    assert!(
        !rooms.iter().any(|room| room.participant_count() >= 2),
        "must not fall back to a transfer room once the transferee dialog is terminated"
    );

    // Hanging up the consult call leaves zero active sessions.
    bob.hangup(&calls[1].0).await.unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            for ua in [&alice, &bob, &charlie] {
                let _ = ua.process_dialog_events().await;
            }
            if server.registry.count() == 0 {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("all sessions must release cleanly");
    server.stop();
}
