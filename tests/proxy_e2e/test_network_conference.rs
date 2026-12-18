use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::test_ua::{TestUa, TestUaConfig, TestUaEvent};
use rustpbx::config::MediaProxyMode;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

/// Yealink network conference: REFER on each old dialog to the room URI.
/// One old dialog was incoming to B and the other outgoing.
#[tokio::test]
async fn test_network_conference_factory_and_existing_calls() {
    let _ = tracing_subscriber::fmt::try_init();
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    let factory = format!("sip:conference@127.0.0.1:{port}");
    config.conference_factory_uri = Some(factory.clone());
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject {
            queue_enricher: None, users, ..Default::default() }).await.unwrap());
    let factory = format!("sip:conference@{}", server.proxy_addr);
    let mut effective = (*server.server_ref.proxy_config.load_full()).clone();
    effective.conference_factory_uri = Some(factory.clone());
    server.server_ref.proxy_config.store(Arc::new(effective));
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let mut original = Vec::new();
    for (caller, callee, name) in [(alice.clone(), bob.clone(), "bob"), (bob.clone(), charlie.clone(), "charlie")] {
        let dial = rustpbx::utils::spawn({ let caller = caller.clone(); let sdp = sdp.clone(); async move { caller.make_call(name, Some(sdp)).await.unwrap() } });
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for event in callee.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        callee.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        let sent = dial.await.unwrap();
        caller.set_answer_sdp(&sent, &sdp).await;
        callee.set_answer_sdp(&received, &sdp).await;
        original.push((sent, received));
    }
    bob.send_reinvite(&original[0].1, Some(sdp.replace("sendrecv", "sendonly"))).await.unwrap();
    let focus_dialog = bob.make_call("conference", Some(sdp.clone())).await.unwrap();
    let room = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(room) = server.server_ref.conference_server.list_conferences_detail().await.into_iter().find(|room| room.focus_uri.is_some() && room.participant_count() == 1) { return room; }
            bob.process_dialog_events().await.unwrap();
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    assert_ne!(room.focus_uri.as_deref(), Some(factory.as_str()));
    // Discover the actual focus through OPTIONS, including the normal
    // out-of-dialog filtering in SipServer.
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = socket.local_addr().unwrap();
    let room_uri = room.focus_uri.as_ref().unwrap();
    let options = format!("OPTIONS {room_uri} SIP/2.0\r\nVia: SIP/2.0/UDP {local};branch=z9hG4bKconference-options;rport\r\nFrom: <sip:bob@127.0.0.1>;tag=discovery\r\nTo: <{room_uri}>\r\nCall-ID: conference-discovery\r\nCSeq: 1 OPTIONS\r\nMax-Forwards: 70\r\nContent-Length: 0\r\n\r\n");
    socket.send_to(options.as_bytes(), server.proxy_addr).await.unwrap();
    let mut response = [0u8; 4096];
    let count = tokio::time::timeout(Duration::from_secs(3), socket.recv(&mut response)).await.unwrap().unwrap();
    let response = String::from_utf8_lossy(&response[..count]);
    assert!(response.starts_with("SIP/2.0 200"), "{response}");
    assert!(response.contains(";isfocus"), "{response}");
    assert_eq!(response.lines().filter(|line| line.to_ascii_lowercase().starts_with("contact:")).count(), 1);
    let dial_in = alice.make_call(&room.id.0, Some(sdp.clone())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if server.server_ref.conference_server.get_conference(&room.id).await.unwrap().participant_count() == 2 { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    alice.hangup(&dial_in).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if server.server_ref.conference_server.get_conference(&room.id).await.unwrap().participant_count() == 1 { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    let registry = &server.server_ref.active_call_registry;
    let a_owner = registry.get_handle_by_dialog(&original[0].0.call_id).unwrap();
    let c_owner = registry.get_handle_by_dialog(&original[1].0.call_id).unwrap();
    alice.process_dialog_events().await.unwrap();
    charlie.process_dialog_events().await.unwrap();
    for old in [original[0].1.clone(), original[1].0.clone()] {
        assert_eq!(bob.send_refer(&old, room_uri).await.unwrap(), 202);
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                for (ua, expected) in [(&alice, &original[0].0), (&charlie, &original[1].1)] {
                    let events = ua.process_dialog_events().await.unwrap();
                    assert!(!events.iter().any(|event| match event {
                        TestUaEvent::IncomingCall(id, _) => id.call_id != expected.call_id && id.call_id != dial_in.call_id,
                        TestUaEvent::CallTerminated(id) => id == expected,
                        _ => false,
                    }), "existing A/C dialog must survive migration: {events:?}");
                }
                for event in bob.process_dialog_events().await.unwrap() {
                    assert!(!matches!(&event, TestUaEvent::CallTerminated(id) if id == &old),
                        "PBX must wait for the transferor's BYE");
                    if let TestUaEvent::ReferNotify(_, body, state) = event {
                        if state.starts_with("terminated") { assert!(body.contains("200 OK"), "{body}"); return; }
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        bob.hangup(&old).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let old_b_dialogs = [original[0].1.clone(), original[1].0.clone()];
            if old_b_dialogs.iter().all(|id| {
                let peer_id = rsipstack::dialog::DialogId {
                    call_id: id.call_id.clone(), local_tag: id.remote_tag.clone(), remote_tag: id.local_tag.clone(),
                };
                server.server_ref.dialog_layer.get_dialog(&peer_id).is_none()
            }) { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    assert_eq!(server.server_ref.active_call_registry.count(), 3, "No self-dialed conference sessions");
    assert_eq!(server.server_ref.conference_server.get_conference(&room.id).await.unwrap().participant_count(), 3);
    for (owner, leg) in [(a_owner, "caller"), (c_owner, "callee")] {
        let participant = rustpbx::call::domain::LegId::from(format!("{}-{leg}", owner.session_id()));
        assert_eq!(server.server_ref.conference_server.get_conference_id_for_leg(&participant).await, Some(room.id.clone()));
    }
    alice.hangup(&original[0].0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if server.server_ref.conference_server.get_conference(&room.id).await.unwrap().participant_count() == 2 { break; }
            alice.process_dialog_events().await.unwrap(); bob.process_dialog_events().await.unwrap(); charlie.process_dialog_events().await.unwrap();
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    bob.hangup(&focus_dialog).await.unwrap();
    let mut charlie_ended = false;
    // Room teardown must issue BYE immediately, not after the 3s drain timeout.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            for event in charlie.process_dialog_events().await.unwrap() {
                if matches!(event, TestUaEvent::CallTerminated(id) if id == original[1].1) {
                    charlie_ended = true;
                }
            }
            if charlie_ended && server.server_ref.conference_server.get_conference(&room.id).await.is_none()
                && server.server_ref.active_call_registry.count() == 0 { break; }
            bob.process_dialog_events().await.unwrap();
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("Creator leaving must destroy the room and hang up C");
    let expired = alice.make_call(&room.id.0, Some(sdp)).await.unwrap_err();
    assert!(expired.to_string().contains("404"), "expired room must not route as a normal user: {expired}");
    server.stop();
}

/// A -> B and B -> C remain separate sessions; REFER must reuse A/C dialogs.
#[tokio::test]
async fn test_attended_refer_existing_cross_session_dialogs() {
    for caller_leaves in [true, false] {
    let _ = tracing_subscriber::fmt::try_init();
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    let factory = format!("sip:conference@127.0.0.1:{port}");
    config.conference_factory_uri = Some(factory.clone());
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let gateway = rustpbx::rwi::gateway::RwiGateway::new();
    let mut rwi_events = gateway.subscribe_events();
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject {
        users, rwi_gateway: Some(Arc::new(parking_lot::RwLock::new(gateway))), ..Default::default()
    }).await.unwrap());
    let factory = format!("sip:conference@{}", server.proxy_addr);
    let mut effective = (*server.server_ref.proxy_config.load_full()).clone();
    effective.conference_factory_uri = Some(factory.clone());
    server.server_ref.proxy_config.store(Arc::new(effective));
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let mut original = Vec::new();
    for (caller, callee, name) in [(alice.clone(), bob.clone(), "bob"), (bob.clone(), charlie.clone(), "charlie")] {
        let dial = rustpbx::utils::spawn({ let caller = caller.clone(); let sdp = sdp.clone(); async move { caller.make_call(name, Some(sdp)).await.unwrap() } });
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for event in callee.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        callee.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        let sent = dial.await.unwrap();
        caller.set_answer_sdp(&sent, &sdp).await;
        callee.set_answer_sdp(&received, &sdp).await;
        original.push((sent, received));
    }
    bob.send_reinvite(&original[0].1, Some(sdp.replace("sendrecv", "sendonly"))).await.unwrap();

    let registry = &server.server_ref.active_call_registry;
    let a_owner = registry.get_handle_by_dialog(&original[0].0.call_id).unwrap();
    let c_owner = registry.get_handle_by_dialog(&original[1].0.call_id).unwrap();
    assert_ne!(a_owner.session_id(), c_owner.session_id());
    let consult = &original[1].0;
    for (tag, expected) in [("wrong-tag".to_string(), 481), (consult.remote_tag.clone(), 200)] {
        let replaces = format!("{};to-tag={};from-tag={}", consult.call_id, tag, consult.local_tag);
        let target = format!("sip:charlie@{}?Replaces={}", server.proxy_addr, urlencoding::encode(&replaces));
        assert_eq!(bob.send_refer(&original[0].1, &target).await.unwrap(), 202);
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                for (ua, existing) in [(&alice, &original[0].0), (&charlie, &original[1].1)] {
                    let events = ua.process_dialog_events().await.unwrap();
                    assert!(!events.iter().any(|event| matches!(event, TestUaEvent::IncomingCall(id, _) if id.call_id != existing.call_id)),
                        "attended REFER must not originate another call: {events:?}");
                    assert!(!events.iter().any(|event| matches!(event, TestUaEvent::CallTerminated(..))),
                        "existing participants must survive: {events:?}");
                }
                for event in bob.process_dialog_events().await.unwrap() {
                    assert!(!matches!(event, TestUaEvent::CallTerminated(_)), "B owns its BYEs");
                    if let TestUaEvent::ReferNotify(_, body, state) = event {
                        if state.starts_with("terminated") {
                            assert!(body.contains(&format!("SIP/2.0 {expected}")), "{body}");
                            return;
                        }
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        let mut transfers = Vec::new();
        while let Ok(entry) = rwi_events.try_recv() {
            if entry.event.event_type == "call_transferred" { transfers.push(entry.event); }
        }
        assert_eq!(transfers.len(), if expected == 200 { 1 } else { 0 },
            "only successful attended REFER emits one transfer event");
        if let Some(event) = transfers.first() {
            assert_eq!(event.payload["call_id"], a_owner.session_id());
            // Attended REFER completion: the stashed origin (the
            // transferring party) rides the terminal event.
            assert_eq!(
                event.payload["transfer_source"]["source_type"], "agent",
                "transfer origin: {}",
                event.payload
            );
            assert_eq!(
                event.payload["transfer_source"]["agent_id"], "bob",
                "transfer origin agent: {}",
                event.payload
            );
        }
    }
    let room = server.server_ref.conference_server.list_conferences_detail().await.into_iter()
        .find(|room| room.host_leg_id == Some(rustpbx::call::domain::LegId::from(format!("{}-caller", a_owner.session_id()))))
        .expect("surviving caller owns the transfer room");
    assert_eq!(room.participant_count(), 2);
    assert!(room.focus_uri.is_none());
    assert_eq!(registry.count(), 2, "no replacement INVITE/session");
    for (owner, leg) in [(&a_owner, "caller"), (&c_owner, "callee")] {
        let participant = rustpbx::call::domain::LegId::from(format!("{}-{leg}", owner.session_id()));
        assert_eq!(server.server_ref.conference_server.get_conference_id_for_leg(&participant).await, Some(room.id.clone()));
    }
    bob.hangup(&original[0].1).await.unwrap();
    bob.hangup(&original[1].0).await.unwrap();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(registry.count(), 2);
    assert_eq!(server.server_ref.conference_server.get_conference(&room.id).await.unwrap().participant_count(), 2);
    if caller_leaves { alice.hangup(&original[0].0).await.unwrap(); }
    else { charlie.hangup(&original[1].1).await.unwrap(); }
    let mut ended = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (survivor, expected) = if caller_leaves { (&charlie, &original[1].1) } else { (&alice, &original[0].0) };
            for event in survivor.process_dialog_events().await.unwrap() {
                if matches!(event, TestUaEvent::CallTerminated(id) if &id == expected) { ended = true; }
            }
            if ended && registry.count() == 0 && server.server_ref.conference_server.get_conference(&room.id).await.is_none() { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("either participant leaving must end the transferred call");
    server.stop();
    }
}

/// Attended REFER from the CALLER leg (agent-placed outbound call): alice
/// (agent) dials charlie (customer) — alice is the session's caller leg —
/// consults bob, then sends the attended REFER on her caller-leg dialog.
/// RFC 5589 allows either party to transfer; the guard must not reject the
/// REFER for not originating from the callee leg.
#[tokio::test]
async fn test_attended_refer_from_caller_leg_agent_outbound() {
    let _ = tracing_subscriber::fmt::try_init();
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject {
        users, ..Default::default()
    }).await.unwrap());
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let mut original = Vec::new();
    // call1: alice (agent, caller) -> charlie (customer); call2: alice -> bob (consult)
    for (caller, callee, name) in [(alice.clone(), charlie.clone(), "charlie"), (alice.clone(), bob.clone(), "bob")] {
        let dial = rustpbx::utils::spawn({ let caller = caller.clone(); let sdp = sdp.clone(); async move { caller.make_call(name, Some(sdp)).await.unwrap() } });
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for event in callee.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        callee.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        let sent = dial.await.unwrap();
        caller.set_answer_sdp(&sent, &sdp).await;
        callee.set_answer_sdp(&received, &sdp).await;
        original.push((sent, received));
    }
    let registry = &server.server_ref.active_call_registry;
    let s1 = registry.get_handle_by_dialog(&original[0].0.call_id).unwrap();
    let s2 = registry.get_handle_by_dialog(&original[1].0.call_id).unwrap();
    assert_ne!(s1.session_id(), s2.session_id(), "consult must be a separate session");
    let consult = &original[1].0;
    let replaces = format!("{};to-tag={};from-tag={}", consult.call_id, consult.remote_tag, consult.local_tag);
    let target = format!("sip:bob@{}?Replaces={}", server.proxy_addr, urlencoding::encode(&replaces));
    assert_eq!(alice.send_refer(&original[0].0, &target).await.unwrap(), 202);
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            for event in alice.process_dialog_events().await.unwrap() {
                if let TestUaEvent::ReferNotify(_, body, state) = event {
                    if state.starts_with("terminated") {
                        assert!(body.contains("SIP/2.0 200"), "attended REFER from the caller leg must succeed: {body}");                        return;
                    }
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("final NOTIFY must arrive");
    // The transferor releases its superseded dialogs (client-side duty, same
    // as the existing test); a transfer room bridges the surviving parties.
    alice.hangup(&original[0].0).await.unwrap();
    alice.hangup(&original[1].0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if registry.count() == 2 { break; }
            alice.process_dialog_events().await.unwrap();
            charlie.process_dialog_events().await.unwrap();
            bob.process_dialog_events().await.unwrap();
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("transferor legs must be released after hand-off");
    let room = server.server_ref.conference_server.list_conferences_detail().await.into_iter()
        .find(|room| room.participant_count() == 2)
        .expect("transfer room bridges the surviving parties");
    assert!(room.focus_uri.is_none());
    server.stop();
}

#[tokio::test]
async fn test_blind_refer_from_replacement_leg() {
    let _ = tracing_subscriber::fmt::try_init();
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    let factory = format!("sip:conference@127.0.0.1:{port}");
    config.conference_factory_uri = Some(factory.clone());
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject { users, ..Default::default() }).await.unwrap());
    let factory = format!("sip:conference@{}", server.proxy_addr);
    let mut effective = (*server.server_ref.proxy_config.load_full()).clone();
    effective.conference_factory_uri = Some(factory.clone());
    server.server_ref.proxy_config.store(Arc::new(effective));
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let mut original = Vec::new();
    for (caller, callee, name) in [(alice.clone(), bob.clone(), "bob")] {
        let dial = rustpbx::utils::spawn({ let caller = caller.clone(); let sdp = sdp.clone(); async move { caller.make_call(name, Some(sdp)).await.unwrap() } });
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for event in callee.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        callee.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        let sent = dial.await.unwrap();
        caller.set_answer_sdp(&sent, &sdp).await;
        callee.set_answer_sdp(&received, &sdp).await;
        original.push((sent, received));
    }

    let mut current = original[0].1.clone();
    for (referrer, target, name) in [(&bob, &charlie, "charlie"), (&charlie, &bob, "bob")] {
        target.process_dialog_events().await.unwrap();
        let uri = format!("sip:{name}@{}", server.proxy_addr);
        assert_eq!(referrer.send_refer(&current, &uri).await.unwrap(), 202);
        let mut answered = None;
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                for event in target.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        if answered.is_none() {
                            target.answer_call(&id, Some(sdp.clone())).await.unwrap();
                            target.set_answer_sdp(&id, &sdp).await;
                            answered = Some(id);
                        }
                    }
                }
                for event in referrer.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::ReferNotify(_, body, state) = event {
                        if state.starts_with("terminated") {
                            assert!(body.contains("200 OK"), "{body}");
                            return;
                        }
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("replacement agent must be able to REFER again");
        referrer.hangup(&current).await.unwrap();
        current = answered.unwrap();
        sleep(Duration::from_millis(50)).await;
        assert_eq!(server.server_ref.active_call_registry.count(), 1);
    }
    bob.hangup(&current).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            alice.process_dialog_events().await.unwrap();
            if server.server_ref.active_call_registry.count() == 0 { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    server.stop();
}

/// R1: an attended REFER to an app target runs the in-session hand-off —
/// no originate, no transfer room; the customer lands in the IVR.
#[tokio::test]
async fn test_attended_refer_to_ivr_moves_customer_into_app() {
    
    let _ = tracing_subscriber::fmt::try_init();
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    let ivr = tempfile::NamedTempFile::with_suffix(".toml").unwrap();
    std::fs::write(ivr.path(), r#"
[ivr]
name = "attended_refer_ivr"
ivr_mode = "tree"
[ivr.root]
greeting = "fixtures/sample.wav"
timeout_ms = 60000
max_retries = 10
timeout_action = { type = "repeat" }
"#).unwrap();
    config.routes = Some(vec![rustpbx::proxy::routing::RouteRule {
        name: "attended_refer_ivr".to_string(),
        match_conditions: rustpbx::proxy::routing::MatchConditions {
            to_user: Some("888".to_string()),
            ..Default::default()
        },
        action: rustpbx::proxy::routing::RouteAction {
            app: Some("ivr".to_string()),
            app_params: Some(serde_json::json!({"file": ivr.path().to_str().unwrap()})),
            ..Default::default()
        },
        ..Default::default()
    }]);
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let gateway = rustpbx::rwi::gateway::RwiGateway::new();
    let mut rwi_events = gateway.subscribe_events();
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject {
        users, rwi_gateway: Some(Arc::new(parking_lot::RwLock::new(gateway))), ..Default::default()
    }).await.unwrap());
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let caller_rtp = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string()
        .replace("m=audio 23456", &format!("m=audio {}", caller_rtp.local_addr().unwrap().port()));

    // A -> B (established).
    let dial = rustpbx::utils::spawn({ let a = alice.clone(); let sdp = sdp.clone(); async move { a.make_call("bob", Some(sdp.clone())).await.unwrap() } });
    let bob_main = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                if let TestUaEvent::IncomingCall(id, _) = event {
                    bob.answer_call(&id, Some(sdp.clone())).await.unwrap();
                    return id;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    let alice_main = dial.await.unwrap();
    alice.set_answer_sdp(&alice_main, &sdp).await;
    bob.set_answer_sdp(&bob_main, &sdp).await;
    server.wait_for_active_call(Duration::from_secs(3)).await.unwrap();

    // B holds A, then consults the IVR number (app answers; B hears the greeting).
    bob.send_reinvite(&bob_main, Some(sdp.replace("sendrecv", "sendonly"))).await.unwrap();
    let consult = bob.make_call("888", Some(sdp.clone())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if server.server_ref.active_call_registry.count() == 2 { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("consult session must be registered");

    // Attended REFER on the main dialog: Refer-To = the consult number with
    // Replaces pointing at the consult dialog.
    let replaces = format!("{};to-tag={};from-tag={}", consult.call_id, consult.remote_tag, consult.local_tag);
    let target = format!("sip:888@{}?Replaces={}", server.proxy_addr, urlencoding::encode(&replaces));
    assert_eq!(bob.send_refer(&bob_main, &target).await.unwrap(), 202);
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                match event {
                    TestUaEvent::ReferNotify(_, body, state) if state.starts_with("terminated") => {
                        assert!(body.starts_with("SIP/2.0 200"), "{body}");
                        return;
                    }
                    TestUaEvent::CallTerminated(_) => panic!("handoff must await the transferor's BYEs"),
                    _ => {}
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("attended IVR handoff final NOTIFY");

    // No originate: both pre-existing dialogs survive; no new session exists.
    // (Drain the setup-era events first so only post-REFER events assert.)
    let _ = alice.process_dialog_events().await.unwrap();
    let events = alice.process_dialog_events().await.unwrap();
    assert!(!events.iter().any(|event| matches!(event, TestUaEvent::IncomingCall(..))),
        "customer must not be re-dialed: {events:?}");
    assert!(!events.iter().any(|event| matches!(event, TestUaEvent::CallTerminated(..))),
        "customer dialog must survive the handoff");
    assert_eq!(server.server_ref.active_call_registry.count(), 2,
        "handoff stays in the original two sessions");

    // Transferor leaves with its own BYEs; the IVR stays in the original session.
    bob.hangup(&bob_main).await.unwrap();
    bob.hangup(&consult).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if server.server_ref.active_call_registry.count() == 1 { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("consult session must retire with the transferor's BYEs");
    let calls = server.get_active_calls();
    assert_eq!(calls.len(), 1, "IVR must stay in the original session");
    assert!(!alice.process_dialog_events().await.unwrap().iter().any(|event|
        matches!(event, TestUaEvent::CallTerminated(_))), "customer call stays up");

    // The customer hears the IVR greeting (app media on the original leg).
    let mut buffer = [0u8; 2048];
    tokio::time::timeout(Duration::from_secs(4), caller_rtp.recv_from(&mut buffer))
        .await.expect("IVR greeting must reach the moved customer").unwrap();

    // Exactly one transfer event carrying the dialed number.
    let mut transfers = Vec::new();
    while let Ok(entry) = rwi_events.try_recv() {
        if entry.event.event_type == "call_transferred" { transfers.push(entry.event); }
    }
    assert_eq!(transfers.len(), 1, "one app hand-off = one transfer event");
    assert!(transfers[0].payload["transfer_target"].as_str().unwrap_or("").contains("888"),
        "transfer_target must keep the dialed number: {:?}", transfers[0].payload);
    assert!(server.server_ref.conference_server.list_conferences_detail().await.is_empty(),
        "no transfer room may exist for an app hand-off");
    server.stop();
}

/// R2: a failed transfer-room join rolls back atomically — customer held
/// with the agent, both sessions and all four dialogs stay up.
#[tokio::test]
async fn test_attended_refer_attachment_failure_rolls_back_atomically() {
    let _ = tracing_subscriber::fmt::try_init();
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    let factory = format!("sip:conference@127.0.0.1:{port}");
    config.conference_factory_uri = Some(factory.clone());
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject { users, ..Default::default() }).await.unwrap());
    let factory = format!("sip:conference@{}", server.proxy_addr);
    let mut effective = (*server.server_ref.proxy_config.load_full()).clone();
    effective.conference_factory_uri = Some(factory.clone());
    server.server_ref.proxy_config.store(Arc::new(effective));
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let mut original = Vec::new();
    for (caller, callee, name) in [(alice.clone(), bob.clone(), "bob"), (bob.clone(), charlie.clone(), "charlie")] {
        let dial = rustpbx::utils::spawn({ let caller = caller.clone(); let sdp = sdp.clone(); async move { caller.make_call(name, Some(sdp)).await.unwrap() } });
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for event in callee.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        callee.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        let sent = dial.await.unwrap();
        caller.set_answer_sdp(&sent, &sdp).await;
        callee.set_answer_sdp(&received, &sdp).await;
        original.push((sent, received));
    }
    bob.send_reinvite(&original[0].1, Some(sdp.replace("sendrecv", "sendonly"))).await.unwrap();

    let registry = &server.server_ref.active_call_registry;
    let c_owner = registry.get_handle_by_dialog(&original[1].0.call_id).unwrap();
    let manager = &server.server_ref.conference_server;
    let occupied = rustpbx::call::runtime::ConferenceId::from("occupied-consultation");
    manager.create_conference(occupied.clone(), None).await.unwrap();
    manager.set_focus(&occupied, format!("sip:occupied@{}", server.proxy_addr)).unwrap();
    c_owner.send_command(rustpbx::call::domain::CallCommand::JoinMixerLeg {
        mixer_id: occupied.0.clone(), leg_id: rustpbx::call::domain::LegId::from("callee"),
    }).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if manager.get_conference(&occupied).await.unwrap().participant_count() == 1 { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    let consult = &original[1].0;
    let replaces = format!("{};to-tag={};from-tag={}", consult.call_id, consult.remote_tag, consult.local_tag);
    let target = format!("sip:charlie@{}?Replaces={}", server.proxy_addr, urlencoding::encode(&replaces));
    assert_eq!(bob.send_refer(&original[0].1, &target).await.unwrap(), 202);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                if let TestUaEvent::ReferNotify(_, body, state) = event {
                    if state.starts_with("terminated") {
                        assert!(body.contains("SIP/2.0 500"), "{body}");
                        return;
                    }
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("failed attachment must notify with an error status");

    // Atomic rollback: all four dialogs, both sessions, C's room membership.
    sleep(Duration::from_millis(400)).await;
    assert_eq!(registry.count(), 2, "both sessions must survive the failed transfer");
    assert!(!bob.process_dialog_events().await.unwrap().iter().any(|event|
        matches!(event, TestUaEvent::CallTerminated(_))), "B owns its BYEs — none may be sent by the PBX");
    assert!(!alice.process_dialog_events().await.unwrap().iter().any(|event|
        matches!(event, TestUaEvent::CallTerminated(_))), "customer must NOT be hung up on a failed transfer");
    assert!(!charlie.process_dialog_events().await.unwrap().iter().any(|event|
        matches!(event, TestUaEvent::CallTerminated(_))), "consult dialog must survive");
    assert!(server.server_ref.conference_server.list_conferences_detail().await.into_iter()
        .all(|room| room.id == occupied),
        "the aborted transfer room must be destroyed, occupied room untouched");
    assert_eq!(manager.get_conference(&occupied).await.unwrap().participant_count(), 1,
        "C keeps its pre-existing membership");

    // The customer is released by the agent's BYE — proof the failed
    // transfer never wedged the original call.
    bob.hangup(&original[0].1).await.unwrap();
    bob.hangup(&original[1].0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let alice_gone = alice.process_dialog_events().await.unwrap().iter().any(|event|
                matches!(event, TestUaEvent::CallTerminated(id) if *id == original[0].0));
            if alice_gone { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("agent BYE must release the customer after a rolled-back transfer");

    charlie.hangup(&original[1].1).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let charlie_gone = charlie.process_dialog_events().await.unwrap().iter().any(|event|
                matches!(event, TestUaEvent::CallTerminated(id) if *id == original[1].1));
            if charlie_gone && registry.count() == 0 { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("consult session must retire when C leaves its room");
    assert!(server.server_ref.conference_server.list_conferences_detail().await.is_empty(),
        "every room (transfer + occupied) must be gone after full teardown");
    server.stop();
}

/// Attended REFER sent on the CONSULT dialog with Replaces naming the ORIGINAL
/// dialog (RFC 5589-correct shape; production 2026-11-26 e95aaca…). The
/// transfer room then binds the other way around: BindTransferPartner lands
/// on the original-call session, whose room leg is the customer side. The
/// commit duty must follow the retained participant's leg instead of riding
/// whichever session received the binding — observable as the consult-state
/// talk edge reaching the consult target's handset, and the customer's
/// dialog never seeing a stray marker.
#[tokio::test]
async fn test_attended_refer_on_consult_dialog_targets_the_retained_participant() {
    let _ = tracing_subscriber::fmt().try_init();
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let gateway = rustpbx::rwi::gateway::RwiGateway::new();
    let mut rwi_events = gateway.subscribe_events();
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject {
        users, rwi_gateway: Some(Arc::new(parking_lot::RwLock::new(gateway))), ..Default::default()
    }).await.unwrap());
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let mut original = Vec::new();
    // The consult INVITE carries the production restsend shape: the UUI
    // declares `leg=consult`, so the consult session knows it is the consult
    // side (`dial_leg_role = consult`) and owns the retained-commit duty.
    let consult_headers = vec![(
        "User-to-User".to_string(),
        "self-dial;encoding=ascii;purpose=call-center;leg=consult;session-id=0199aaaa-bbbb-4ccc-8ddd-eeeeffff0000".to_string(),
    )];
    for (caller, callee, name, extra_headers) in [
        (alice.clone(), bob.clone(), "bob", Vec::new()),
        (bob.clone(), charlie.clone(), "charlie", consult_headers),
    ] {
        let dial = rustpbx::utils::spawn({ let caller = caller.clone(); let sdp = sdp.clone(); let extra_headers = extra_headers.clone(); async move {
            caller.make_call_with_headers(name, Some(sdp), extra_headers).await.unwrap()
        } });
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for event in callee.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        callee.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        let sent = dial.await.unwrap();
        caller.set_answer_sdp(&sent, &sdp).await;
        callee.set_answer_sdp(&received, &sdp).await;
        original.push((sent, received));
    }
    bob.send_reinvite(&original[0].1, Some(sdp.replace("sendrecv", "sendonly"))).await.unwrap();

    // Replaces names the ORIGINAL dialog (bob's dialog of the alice↔bob
    // call); the REFER itself rides the CONSULT dialog.
    let replaced = &original[0].1;
    let replaces = format!("{};to-tag={};from-tag={}",
        replaced.call_id, replaced.remote_tag, replaced.local_tag);
    let target = format!("sip:alice@{}?Replaces={}", server.proxy_addr, urlencoding::encode(&replaces));
    assert_eq!(bob.send_refer(&original[1].0, &target).await.unwrap(), 202);
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                if let TestUaEvent::ReferNotify(_, body, state) = event {
                    if state.starts_with("terminated") {
                        assert!(body.contains("SIP/2.0 200"), "transfer must complete: {body}");
                        return;
                    }
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("attended REFER must complete");

    // Sanity: the transfer itself is published exactly once.
    let mut transfers = 0;
    while let Ok(entry) = rwi_events.try_recv() {
        if entry.event.event_type == "call_transferred" { transfers += 1; }
    }
    assert_eq!(transfers, 1, "one successful attended REFER emits one transfer event");

    // The retained participant (charlie) must receive the talk edge on its
    // own dialog — the commit/presentation duty follows the retained leg.
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            for event in charlie.process_dialog_events().await.unwrap() {
                if matches!(event, TestUaEvent::ConsultStateUpdated(_, ref phase) if phase == "talk") {
                    return;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("consult target must receive the consult-state talk edge");

    // The customer's dialog must never see a stray marker (production
    // e95aaca…: the commit-intended UPDATE landed on the transferor's
    // endpoint instead of the retained participant's).
    sleep(Duration::from_millis(300)).await;
    for event in alice.process_dialog_events().await.unwrap() {
        assert!(
            !matches!(event, TestUaEvent::ConsultStateUpdated(..)),
            "stray consult-state marker on the customer dialog: {event:?}"
        );
    }

    bob.hangup(&original[0].1).await.unwrap();
    bob.hangup(&original[1].0).await.unwrap();
    server.stop();
}

/// The migration flow must surface the RWI event face and CDR rows that the
/// production consumers read: `conference_created` for the room, per-call
/// `call_hangup` attribution (with the transfer_source from the REFER), and
/// one CDR per established call. Distinct Contact AoRs per device give the
/// locator separate rows for the seat's two WSS bindings (per-device rows).
#[tokio::test]
async fn test_network_conference_emits_rwi_and_cdr_surface() {
    use crate::common::webhook_capture::WebhookCapture;
    use rustpbx::config::LocatorWebhookConfig;
    use rustpbx::rwi::webhook::WEBHOOK_CHANNEL_SIZE;
    use rustpbx::rwi::{RwiGateway, webhook::start_rwi_webhook_handler};

    let _ = tracing_subscriber::fmt::try_init();
    let capture = WebhookCapture::start().await;
    let gateway: rustpbx::rwi::RwiGatewayRef = Arc::new(parking_lot::RwLock::new({
        let mut gw = RwiGateway::new();
        gw.set_webhook_tx(start_rwi_webhook_handler(
            LocatorWebhookConfig {
                url: capture.url.clone(),
                events: ["call_created", "call_ringing", "call_answered", "call_hangup",
                    "call_held", "call_unheld", "conference_created"]
                    .iter().map(|s| s.to_string()).collect(),
                headers: None,
                timeout_ms: Some(5000),
                retries: None,
                track_queue_latency: None,
                require_event_ack: None,
            },
            WEBHOOK_CHANNEL_SIZE,
        ));
        gw
    }));
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject {
        queue_enricher: None, users, rwi_gateway: Some(gateway), ..Default::default()
    }).await.unwrap());
    let factory = format!("sip:conference@{}", server.proxy_addr);
    let mut effective = (*server.server_ref.proxy_config.load_full()).clone();
    effective.conference_factory_uri = Some(factory.clone());
    server.server_ref.proxy_config.store(Arc::new(effective));
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let mut original = Vec::new();
    for (caller, callee, name) in [(alice.clone(), bob.clone(), "bob"), (bob.clone(), charlie.clone(), "charlie")] {
        let dial = rustpbx::utils::spawn({ let caller = caller.clone(); let sdp = sdp.clone(); async move { caller.make_call(name, Some(sdp)).await.unwrap() } });
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for event in callee.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        callee.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        let sent = dial.await.unwrap();
        caller.set_answer_sdp(&sent, &sdp).await;
        callee.set_answer_sdp(&received, &sdp).await;
        original.push((sent, received));
    }
    bob.send_reinvite(&original[0].1, Some(sdp.replace("sendrecv", "sendonly"))).await.unwrap();
    let focus_dialog = bob.make_call("conference", Some(sdp.clone())).await.unwrap();
    let room = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(room) = server.server_ref.conference_server.list_conferences_detail().await.into_iter().find(|room| room.focus_uri.is_some() && room.participant_count() == 1) { return room; }
            bob.process_dialog_events().await.unwrap();
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    assert_ne!(room.focus_uri.as_deref(), Some(factory.as_str()));
    let dial_in = alice.make_call(&room.id.0, Some(sdp.clone())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if server.server_ref.conference_server.get_conference(&room.id).await.unwrap().participant_count() == 2 { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    alice.hangup(&dial_in).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if server.server_ref.conference_server.get_conference(&room.id).await.unwrap().participant_count() == 1 { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    let registry = &server.server_ref.active_call_registry;
    let a_owner = registry.get_handle_by_dialog(&original[0].0.call_id).unwrap();
    let c_owner = registry.get_handle_by_dialog(&original[1].0.call_id).unwrap();
    let room_uri = room.focus_uri.as_ref().unwrap().clone();
    alice.process_dialog_events().await.unwrap();
    charlie.process_dialog_events().await.unwrap();
    for old in [original[0].1.clone(), original[1].0.clone()] {
        assert_eq!(bob.send_refer(&old, &room_uri).await.unwrap(), 202);
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                for (ua, expected) in [(&alice, &original[0].0), (&charlie, &original[1].1)] {
                    let events = ua.process_dialog_events().await.unwrap();
                    assert!(!events.iter().any(|event| match event {
                        TestUaEvent::IncomingCall(id, _) => id.call_id != expected.call_id && id.call_id != dial_in.call_id,
                        TestUaEvent::CallTerminated(id) => id == expected,
                        _ => false,
                    }), "existing A/C dialog must survive migration: {events:?}");
                }
                for event in bob.process_dialog_events().await.unwrap() {
                    assert!(!matches!(&event, TestUaEvent::CallTerminated(id) if id == &old),
                        "PBX must wait for the transferor's BYE");
                    if let TestUaEvent::ReferNotify(_, body, state) = event {
                        if state.starts_with("terminated") { assert!(body.contains("200 OK"), "{body}"); return; }
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        bob.hangup(&old).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let old_b_dialogs = [original[0].1.clone(), original[1].0.clone()];
            if old_b_dialogs.iter().all(|id| {
                let peer_id = rsipstack::dialog::DialogId {
                    call_id: id.call_id.clone(), local_tag: id.remote_tag.clone(), remote_tag: id.local_tag.clone(),
                };
                server.server_ref.dialog_layer.get_dialog(&peer_id).is_none()
            }) { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    assert_eq!(server.server_ref.active_call_registry.count(), 3, "No self-dialed conference sessions");
    assert_eq!(server.server_ref.conference_server.get_conference(&room.id).await.unwrap().participant_count(), 3);
    for (owner, leg) in [(a_owner, "caller"), (c_owner, "callee")] {
        let participant = rustpbx::call::domain::LegId::from(format!("{}-{leg}", owner.session_id()));
        assert_eq!(server.server_ref.conference_server.get_conference_id_for_leg(&participant).await, Some(room.id.clone()));
    }
    alice.hangup(&original[0].0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if server.server_ref.conference_server.get_conference(&room.id).await.unwrap().participant_count() == 2 { break; }
            alice.process_dialog_events().await.unwrap(); bob.process_dialog_events().await.unwrap(); charlie.process_dialog_events().await.unwrap();
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    bob.hangup(&focus_dialog).await.unwrap();
    let mut charlie_ended = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            for event in charlie.process_dialog_events().await.unwrap() {
                if matches!(event, TestUaEvent::CallTerminated(id) if id == original[1].1) { charlie_ended = true; }
            }
            if charlie_ended && server.server_ref.conference_server.get_conference(&room.id).await.is_none()
                && server.server_ref.active_call_registry.count() == 0 { break; }
            bob.process_dialog_events().await.unwrap(); charlie.process_dialog_events().await.unwrap();
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("Creator leaving must destroy the room and hang up C");

    // ── RWI event face: the webhook capture sees the room and the hangups ──
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let hangups = capture.received.lock().unwrap().iter()
                .filter(|e| e["event_type"] == "call_hangup").count();
            if hangups >= 3 { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    let events = capture.received.lock().unwrap();
    // Four SIP calls happened (A-B, B-C, the factory room dial, the room
    // dial-in) and each closed with a `call_hangup`. NOTE: the server
    // events carry the SERVER's session id (@restsend.com) — a different
    // identifier namespace than the UA-side SIP Call-IDs (@miuda.ai), so
    // matching by the UA Call-ID would never hit.
    let all_hangup_calls: Vec<String> = events
        .iter()
        .filter(|e| e["event_type"] == "call_hangup")
        .filter_map(|e| e["event"]["call_id"].as_str().map(String::from))
        .collect();
    assert!(
        all_hangup_calls.len() >= 4,
        "all four calls must report hangups: {all_hangup_calls:?}"
    );
    // The REFER migration carries the transfer attribution on the hangup
    // (the ownership/attribution contract from origin).
    let attributed = events.iter().any(|e| {
        e["event_type"] == "call_hangup"
            && !e["event"]["transfer_source"]["agent_id"].is_null()
    });
    assert!(
        attributed,
        "the REFER migration must carry transfer attribution on the hangup"
    );

    // ── CDR: one row per established call ──
    let records = server.cdr_capture.get_all_records().await;
    let answered: Vec<_> = records
        .iter()
        .filter(|r| {
            [original[0].0.call_id.as_str(), original[1].1.call_id.as_str(),
             original[0].1.call_id.as_str(), original[1].0.call_id.as_str()]
                .contains(&r.call_id.as_str())
        })
        .collect();
    assert!(answered.len() >= 2, "both migrated calls must close CDR rows: {answered:?}");
    server.stop();
}

type Tap = tokio::sync::broadcast::Receiver<rustpbx::rwi::EventCacheEntry>;

/// The RWI payloads of one event type published since `events` last drained.
fn rwi_events_of(events: &mut Tap, event_type: &str) -> Vec<serde_json::Value> {
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|entry| entry.event)
        .filter(|event| event.event_type == event_type)
        .map(|event| event.payload)
        .collect()
}

/// Wait for the final REFER NOTIFY on `ua` and check its outcome line.
async fn wait_refer_outcome(ua: &TestUa, expected: &str) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            for event in ua.process_dialog_events().await.unwrap() {
                if let TestUaEvent::ReferNotify(_, body, state) = event
                    && state.starts_with("terminated")
                {
                    assert!(body.contains(expected), "REFER outcome: {body}");
                    return;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the final REFER NOTIFY must arrive");
}

/// The production shape of an attended transfer (vendor review 2026-12-18
/// 2.4.2): agent A (alice) talks to customer U (charlie) on the main call M,
/// then consults B (bob). The consult INVITE declares the `leg=consult`
/// intent while A is Busy on M, so the PBX records M as the consult's
/// parent — the relationship an attended-transfer pairing is confirmed
/// against, and the one the consult's own `call_consultation_origin`
/// events report.
struct MarkedConsult {
    server: Arc<E2eTestServer>,
    alice: TestUa,
    bob: TestUa,
    charlie: TestUa,
    sdp: String,
    /// Per call, as alice and the other party see it: `[0]` = the main call
    /// M (alice↔charlie), `[1]` = the consult Q (alice↔bob).
    dialogs: Vec<(rsipstack::dialog::DialogId, rsipstack::dialog::DialogId)>,
}

impl MarkedConsult {
    /// alice's side of the main call M.
    fn main(&self) -> &rsipstack::dialog::DialogId {
        &self.dialogs[0].0
    }

    /// alice's side of the consult Q.
    fn consult(&self) -> &rsipstack::dialog::DialogId {
        &self.dialogs[1].0
    }
}

/// `E2eTestServer::create_ua`, with an optional endpoint `User-Agent`.
async fn create_ua(
    server: &E2eTestServer,
    username: &str,
    user_agent: Option<&str>,
) -> anyhow::Result<TestUa> {
    let password = match username {
        "alice" => "password123",
        "bob" => "password456",
        "charlie" => "password789",
        _ => "password",
    };
    let config = TestUaConfig {
        webrtc: false,
        username: username.to_string(),
        password: password.to_string(),
        realm: "127.0.0.1".to_string(),
        local_port: portpicker::pick_unused_port().unwrap_or(25000),
        proxy_addr: server.proxy_addr,
    };
    let mut ua = TestUa::new(config);
    if let Some(user_agent) = user_agent {
        ua.set_user_agent(user_agent);
    }
    ua.start().await?;
    ua.register().await?;
    Ok(ua)
}

/// The consulted party is an EXTERNAL number behind a carrier trunk (the
/// vendor shape: an outbound consult to an outside line) — the consult is an
/// outbound call, which is what makes the consult side report its own
/// consultation events.
const EXTERNAL_CONSULT: &str = "91300000000";

/// `customer_calls_in` builds the main call the other way round — the
/// customer dials the agent, the shape in which the PBX relays an attended
/// REFER to the transferee instead of handing off itself; then
/// `transferee_user_agent` is the customer's endpoint `User-Agent`.
async fn marked_consult(
    gateway: rustpbx::rwi::RwiGatewayRef,
    customer_calls_in: bool,
    transferee_user_agent: Option<&str>,
) -> MarkedConsult {
    use crate::common::agent_registry::StaticRegistry;
    use rustpbx::call::app::agent_registry::{AgentRegistry, PresenceState};
    use rustpbx::proxy::routing::{
        DestConfig, MatchConditions, RouteAction, RouteRule, TrunkConfig,
    };

    let _ = tracing_subscriber::fmt::try_init();
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    let factory = format!("sip:conference@127.0.0.1:{port}");
    config.conference_factory_uri = Some(factory.clone());
    let carrier_port = portpicker::pick_unused_port().unwrap();
    config.trunks.insert(
        "carrier".to_string(),
        TrunkConfig {
            dest: format!("127.0.0.1:{carrier_port}"),
            ..Default::default()
        },
    );
    config.routes = Some(vec![RouteRule {
        name: "external".to_string(),
        match_conditions: MatchConditions {
            to_user: Some("^913".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            action: Some("forward".to_string()),
            dest: Some(DestConfig::Single("carrier".to_string())),
            ..Default::default()
        },
        ..Default::default()
    }]);
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let agents = StaticRegistry::with_agents(&[("alice", "Agent A")]);
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject {
        users,
        agent_registry: Some(agents.clone()),
        rwi_gateway: Some(gateway),
        ..Default::default()
    }).await.unwrap());
    let alice = create_ua(&server, "alice", None).await.unwrap();
    let charlie = create_ua(&server, "charlie", transferee_user_agent)
        .await
        .unwrap();
    // The carrier-side endpoint: an unregistered UA on the trunk's
    // destination, like a PSTN party.
    let mut bob = TestUa::new(TestUaConfig {
        webrtc: false,
        username: "carrier".to_string(),
        password: String::new(),
        realm: "127.0.0.1".to_string(),
        local_port: carrier_port,
        proxy_addr: server.proxy_addr,
    });
    bob.start().await.unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let registry = &server.server_ref.active_call_registry;
    let mut dialogs: Vec<(rsipstack::dialog::DialogId, rsipstack::dialog::DialogId)> =
        Vec::new();
    // call1: the main call M (alice dials charlie, or the customer calls
    // alice); call2: alice -> the carrier's party (the consult Q).
    let calls = [
        if customer_calls_in {
            (charlie.clone(), alice.clone(), "alice")
        } else {
            (alice.clone(), charlie.clone(), "charlie")
        },
        (alice.clone(), bob.clone(), EXTERNAL_CONSULT),
    ];
    for (idx, (caller, callee, name)) in calls.into_iter().enumerate() {
        // The consult dial declares its leg intent once A is Busy on M.
        let extra_headers: Vec<(String, String)> = if idx == 1 {
            let main_session = registry
                .get_handle_by_dialog(&dialogs[0].0.call_id)
                .expect("the main call is registered");
            agents
                .update_presence(
                    "alice",
                    PresenceState::Busy {
                        call_id: Some(main_session.session_id().to_string()),
                    },
                )
                .await
                .unwrap();
            vec![(
                "User-to-User".to_string(),
                "self-dial;encoding=ascii;purpose=call-center;leg=consult".to_string(),
            )]
        } else {
            Vec::new()
        };
        let dial = rustpbx::utils::spawn({
            let caller = caller.clone();
            let sdp = sdp.clone();
            let name = name.to_string();
            async move {
                if extra_headers.is_empty() {
                    caller.make_call(&name, Some(sdp)).await.unwrap()
                } else {
                    caller
                        .make_call_with_headers(&name, Some(sdp), extra_headers)
                        .await
                        .unwrap()
                }
            }
        });
        let received = tokio::time::timeout(Duration::from_secs(5), async {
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
        let sent = dial.await.unwrap();
        caller.set_answer_sdp(&sent, &sdp).await;
        callee.set_answer_sdp(&received, &sdp).await;
        // alice's side first, the other party second.
        dialogs.push(if idx == 0 && customer_calls_in {
            (received, sent)
        } else {
            (sent, received)
        });
    }
    MarkedConsult {
        server,
        alice,
        bob,
        charlie,
        sdp,
        dialogs,
    }
}

/// Pump the UAs' dialog events until `done` holds over everything collected
/// so far, adding every RWI event published meanwhile to `collected` as
/// `{ "event_type", "payload" }`.
async fn settle_until(
    events: &mut Tap,
    uas: &[&TestUa],
    collected: &mut Vec<serde_json::Value>,
    done: impl Fn(&[serde_json::Value]) -> bool,
) {
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            for ua in uas {
                let _ = ua.process_dialog_events().await;
            }
            collected.extend(
                std::iter::from_fn(|| events.try_recv().ok()).map(|entry| {
                    serde_json::json!({
                        "event_type": entry.event.event_type,
                        "payload": entry.event.payload,
                    })
                }),
            );
            if done(collected) {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}

fn payloads_of<'a>(
    collected: &'a [serde_json::Value],
    event_type: &str,
) -> Vec<&'a serde_json::Value> {
    collected
        .iter()
        .filter(|event| event["event_type"] == event_type)
        .map(|event| &event["payload"])
        .collect()
}

fn is_released_consult(event: &serde_json::Value) -> bool {
    event["event_type"] == "call_consultation_origin"
        && event["payload"]["consultation_stage"] == "released"
}

/// Release A's legs with her own BYEs and wait until the consult has
/// REPORTED its release — the proof the PBX processed the transferor's BYEs,
/// not merely that the room still stands. Every RWI event published while
/// waiting is returned.
async fn release_transferor_and_settle(events: &mut Tap, scene: &MarkedConsult) -> Vec<serde_json::Value> {
    scene.alice.hangup(&scene.dialogs[0].0).await.unwrap();
    scene.alice.hangup(&scene.dialogs[1].0).await.unwrap();
    let uas = [&scene.alice, &scene.charlie, &scene.bob];
    let mut rest = Vec::new();
    settle_until(events, &uas, &mut rest, |seen| seen.iter().any(is_released_consult)).await;
    rest
}

/// The two sides of one transfer must agree: the consult reports its release
/// with exactly the M / Q / A the callback's pairing names.
fn assert_consult_side_agrees(released: &serde_json::Value, pairing: &serde_json::Value) {
    assert_eq!(
        released["consult_parent_session_id"], pairing["main_session_id"],
        "consult-side parent == pairing main"
    );
    assert_eq!(
        released["consult_session_id"], pairing["consult_session_id"],
        "consult-side session == pairing consult"
    );
    assert_eq!(
        released["agent_id"], pairing["source_agent_id"],
        "consult-side agent == pairing agent"
    );
}

fn assert_is_pairing_object(pairing: &serde_json::Value) {
    assert!(pairing["operation_id"]
        .as_str()
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()));
    assert!(pairing["committed_at"]
        .as_str()
        .is_some_and(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok()));
}

/// Vendor scenario (RWI `attended_transfer`, V1.1; vendor review 2026-12-18
/// 2.4.2): agent A dials customer U (main call M), consults external B
/// (consult Q), then completes the attended transfer with a REFER(Replaces)
/// on her main dialog. The confirmed success carries the M↔Q pairing with
/// the departing agent, and the consult side reports the SAME three values
/// on its own `call_consultation_origin(released)` — both contracts are
/// read from one run.
#[tokio::test]
async fn test_attended_refer_publishes_the_mq_a_pairing() {
    let gateway = rustpbx::rwi::gateway::RwiGateway::new();
    let mut rwi_events = gateway.subscribe_events();
    let scene = marked_consult(Arc::new(parking_lot::RwLock::new(gateway)), false, None).await;
    let (main, consult) = (scene.main().clone(), scene.consult().clone());
    let registry = &scene.server.server_ref.active_call_registry;
    let main_session = registry
        .get_handle_by_dialog(&main.call_id)
        .unwrap()
        .session_id()
        .to_string();
    let consult_session = registry
        .get_handle_by_dialog(&consult.call_id)
        .unwrap()
        .session_id()
        .to_string();
    assert_ne!(main_session, consult_session, "consult must be a separate session");

    // A wrong-tag Replaces fails the transfer: no transfer callback, no pairing.
    let bad_replaces = format!("{};to-tag=wrong-tag;from-tag={}", consult.call_id, consult.local_tag);
    let bad_target = format!("sip:{EXTERNAL_CONSULT}@{}?Replaces={}", scene.server.proxy_addr, urlencoding::encode(&bad_replaces));
    assert_eq!(scene.alice.send_refer(&main, &bad_target).await.unwrap(), 202);
    wait_refer_outcome(&scene.alice, "SIP/2.0 481").await;
    assert!(
        rwi_events_of(&mut rwi_events, "call_transferred")
            .iter()
            .all(|event| event.get("attended_transfer").is_none()),
        "a failed attended transfer never synthesizes the pairing"
    );

    // The real attended REFER: Replaces names the consult dialog.
    let replaces = format!("{};to-tag={};from-tag={}", consult.call_id, consult.remote_tag, consult.local_tag);
    let target = format!("sip:{EXTERNAL_CONSULT}@{}?Replaces={}", scene.server.proxy_addr, urlencoding::encode(&replaces));
    assert_eq!(scene.alice.send_refer(&main, &target).await.unwrap(), 202);
    wait_refer_outcome(&scene.alice, "SIP/2.0 200").await;

    // A leaves with her own BYEs; U and B keep talking in the transfer room.
    let mut collected = rwi_events_of(&mut rwi_events, "call_transferred");
    assert_eq!(collected.len(), 1, "exactly one confirmed transfer");
    let mut rest = release_transferor_and_settle(&mut rwi_events, &scene).await;
    collected.extend(
        rest
            .iter()
            .filter(|event| event["event_type"] == "call_transferred")
            .map(|event| event["payload"].clone()),
    );
    assert_eq!(collected.len(), 1, "still exactly one confirmed transfer");
    let room = scene
        .server
        .server_ref
        .conference_server
        .list_conferences_detail()
        .await
        .into_iter()
        .find(|room| room.participant_count() == 2)
        .expect("transfer room bridges the surviving parties");
    assert!(room.focus_uri.is_none());

    let transfers = collected;
    let transfer = &transfers[0];
    assert_eq!(transfer["call_id"], main_session, "the callback rides the main call");
    let pairing = transfer
        .get("attended_transfer")
        .expect("confirmed attended transfer carries the M↔Q pairing");
    assert_eq!(pairing["main_session_id"], main_session, "main is the customer call M");
    assert_eq!(pairing["consult_session_id"], consult_session, "consult is the replaced dialog's session Q");
    assert_eq!(pairing["source_agent_id"], "alice");
    assert_is_pairing_object(pairing);

    let released: Vec<_> = rest
        .iter()
        .filter(|event| event["event_type"] == "call_consultation_origin")
        .map(|event| event["payload"].clone())
        .filter(|event| event["consultation_stage"] == "released")
        .collect();
    assert_eq!(released.len(), 1, "the consult reports its release exactly once");
    assert_consult_side_agrees(&released[0], pairing);

    scene.charlie.hangup(&scene.dialogs[0].1).await.unwrap();
    // Vendor review 2026-12-18 #1: the final NOTIFY reaches the REFER
    // subscriber (alice, asserted above) only — neither the customer (U) nor
    // the consult peer (B) holds a REFER subscription on any dialog here.
    for (name, bystander) in [("charlie", &scene.charlie), ("bob", &scene.bob)] {
        let strays = bystander.notifies_received().await;
        assert!(strays.is_empty(), "{name} holds no REFER subscription, yet received {strays:?}");
    }
    scene.server.stop();
}

/// The other direction of the same scenario (vendor review 2026-12-18 2.4.2):
/// A sends the attended REFER on her CONSULT dialog, replacing the main
/// dialog. The roles do not swap — the callback rides Q and still names M
/// as the main — and the consult side agrees.
#[tokio::test]
async fn test_consult_side_attended_refer_publishes_the_same_pairing() {
    let gateway = rustpbx::rwi::gateway::RwiGateway::new();
    let mut rwi_events = gateway.subscribe_events();
    let scene = marked_consult(Arc::new(parking_lot::RwLock::new(gateway)), false, None).await;
    let (main, consult) = (scene.main().clone(), scene.consult().clone());
    let registry = &scene.server.server_ref.active_call_registry;
    let main_session = registry
        .get_handle_by_dialog(&main.call_id)
        .unwrap()
        .session_id()
        .to_string();
    let consult_session = registry
        .get_handle_by_dialog(&consult.call_id)
        .unwrap()
        .session_id()
        .to_string();

    let replaces = format!("{};to-tag={};from-tag={}", main.call_id, main.remote_tag, main.local_tag);
    let target = format!("sip:charlie@{}?Replaces={}", scene.server.proxy_addr, urlencoding::encode(&replaces));
    assert_eq!(scene.alice.send_refer(&consult, &target).await.unwrap(), 202);
    wait_refer_outcome(&scene.alice, "SIP/2.0 200").await;

    let mut collected = rwi_events_of(&mut rwi_events, "call_transferred");
    assert_eq!(collected.len(), 1, "exactly one confirmed transfer");
    let rest = release_transferor_and_settle(&mut rwi_events, &scene).await;
    assert!(
        rest
            .iter()
            .all(|event| event["event_type"] != "call_transferred"),
        "the release publishes no second transfer"
    );
    let transfers = collected;
    let transfer = &transfers[0];
    assert_eq!(transfer["call_id"], consult_session, "the consult-side callback rides Q");
    let pairing = transfer
        .get("attended_transfer")
        .expect("confirmed attended transfer carries the M↔Q pairing");
    assert_eq!(pairing["main_session_id"], main_session, "main stays the replaced dialog's call");
    assert_eq!(pairing["consult_session_id"], consult_session, "consult stays the consulting session");
    assert_eq!(pairing["source_agent_id"], "alice");
    assert_is_pairing_object(pairing);

    let released: Vec<_> = rest
        .iter()
        .filter(|event| event["event_type"] == "call_consultation_origin")
        .map(|event| event["payload"].clone())
        .filter(|event| event["consultation_stage"] == "released")
        .collect();
    assert_eq!(released.len(), 1, "the consult reports its release exactly once");
    assert_consult_side_agrees(&released[0], pairing);

    scene.bob.hangup(&scene.dialogs[1].1).await.unwrap();
    // Vendor review 2026-12-18 #1: the final NOTIFY reaches the REFER
    // subscriber (alice, asserted above) only — neither the customer (U) nor
    // the consult peer (B) holds a REFER subscription on any dialog here.
    for (name, bystander) in [("charlie", &scene.charlie), ("bob", &scene.bob)] {
        let strays = bystander.notifies_received().await;
        assert!(strays.is_empty(), "{name} holds no REFER subscription, yet received {strays:?}");
    }
    scene.server.stop();
}

/// The relayed path (vendor review 2026-12-18 2.1, acceptance row 4): the
/// customer called A, so the PBX hands the attended REFER to the transferee
/// U, which dials the consulted party itself and reports the outcome with
/// its own NOTIFY. The replaced consult dialog is retired BEFORE that NOTIFY
/// — the window in which a completion-time lookup finds nothing — and the
/// pairing is still published, because it was confirmed at acceptance.
#[tokio::test]
async fn test_relayed_attended_refer_keeps_the_pairing_after_the_replaced_dialog_is_gone() {
    let gateway = rustpbx::rwi::gateway::RwiGateway::new();
    let mut rwi_events = gateway.subscribe_events();
    let scene = marked_consult(
        Arc::new(parking_lot::RwLock::new(gateway)),
        true,
        Some("restsend-test/1.0"),
    )
    .await;
    let (main, consult) = (scene.main().clone(), scene.consult().clone());
    let registry = &scene.server.server_ref.active_call_registry;
    let main_session = registry
        .get_handle_by_dialog(&main.call_id)
        .unwrap()
        .session_id()
        .to_string();
    let consult_session = registry
        .get_handle_by_dialog(&consult.call_id)
        .unwrap()
        .session_id()
        .to_string();

    let replaces = format!("{};to-tag={};from-tag={}", consult.call_id, consult.remote_tag, consult.local_tag);
    let target = format!("sip:{EXTERNAL_CONSULT}@{}?Replaces={}", scene.server.proxy_addr, urlencoding::encode(&replaces));
    assert_eq!(scene.alice.send_refer(&main, &target).await.unwrap(), 202);

    // The PBX relays the REFER to U on U's main dialog.
    let (relayed_dialog, relayed_target) = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            for event in scene.charlie.process_dialog_events().await.unwrap() {
                if let TestUaEvent::Referred(dialog, refer_to) = event {
                    return (dialog, refer_to);
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the transferee receives the relayed REFER");
    assert_eq!(relayed_dialog, scene.dialogs[0].1, "relayed on U's main dialog");
    let replaces_value = urlencoding::decode(
        relayed_target
            .split("?Replaces=")
            .nth(1)
            .expect("Refer-To carries the Replaces"),
    )
    .unwrap()
    .into_owned();
    assert!(
        replaces_value.starts_with(&consult.call_id),
        "the relayed Replaces names the consult dialog: {replaces_value}"
    );

    // U dials the consulted party with that Replaces; B answers the replacement.
    let dial = rustpbx::utils::spawn({
        let charlie = scene.charlie.clone();
        let sdp = scene.sdp.clone();
        let replaces_value = replaces_value.clone();
        async move {
            charlie
                .make_call_with_headers(
                    EXTERNAL_CONSULT,
                    Some(sdp),
                    vec![("Replaces".to_string(), replaces_value)],
                )
                .await
                .unwrap()
        }
    });
    let received = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            for event in scene.bob.process_dialog_events().await.unwrap() {
                if let TestUaEvent::IncomingCall(id, _) = event {
                    scene
                        .bob
                        .answer_call(&id, Some(scene.sdp.clone()))
                        .await
                        .unwrap();
                    return id;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("B receives the replacement INVITE");
    let sent = dial.await.unwrap();
    scene.charlie.set_answer_sdp(&sent, &scene.sdp).await;
    scene.bob.set_answer_sdp(&received, &scene.sdp).await;

    // The window: the replaced consult dialog is retired BEFORE U's final
    // NOTIFY, and nothing is published until then.
    let uas = [&scene.alice, &scene.charlie, &scene.bob];
    let mut collected = Vec::new();
    settle_until(&mut rwi_events, &uas, &mut collected, |_| {
        registry.get_handle_by_dialog(&consult.call_id).is_none()
    })
    .await;
    assert!(
        registry.get_handle_by_dialog(&consult.call_id).is_none(),
        "the replaced consult dialog is retired by the replacement"
    );
    assert!(
        !collected
            .iter()
            .any(|event| event["event_type"] == "call_transferred"),
        "no callback before the transferee's final NOTIFY"
    );

    // U reports success.
    scene
        .charlie
        .send_refer_notify(&scene.dialogs[0].1, 200, "terminated;reason=noresource")
        .await
        .unwrap();
    settle_until(&mut rwi_events, &uas, &mut collected, |seen| {
        seen.iter()
            .any(|event| event["event_type"] == "call_transferred")
    })
    .await;

    let transfers: Vec<_> = payloads_of(&collected, "call_transferred")
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(transfers.len(), 1, "exactly one confirmed transfer");
    let transfer = &transfers[0];
    assert_eq!(transfer["call_id"], main_session, "the callback rides the main call");
    let pairing = transfer
        .get("attended_transfer")
        .expect("the pairing confirmed at acceptance survives the window");
    assert_eq!(pairing["main_session_id"], main_session);
    assert_eq!(pairing["consult_session_id"], consult_session);
    assert_eq!(pairing["source_agent_id"], "alice");
    assert_is_pairing_object(pairing);

    // The consult side: the takeover ended the consultation, and the consult
    // reported its release BY the transfer — the same M / Q / A.
    settle_until(&mut rwi_events, &uas, &mut collected, |seen| {
        seen.iter().any(is_released_consult)
    })
    .await;
    let released: Vec<_> = payloads_of(&collected, "call_consultation_origin")
        .into_iter()
        .filter(|event| event["consultation_stage"] == "released")
        .cloned()
        .collect();
    assert_eq!(released.len(), 1, "the consult reports its release exactly once");
    assert_consult_side_agrees(&released[0], pairing);

    // A leaves with her own BYEs, as the handset does once the transfer
    // completed; that publishes no second transfer and no second release.
    scene.alice.hangup(&main).await.unwrap();
    let before = collected.len();
    settle_until(&mut rwi_events, &uas, &mut collected, |seen| seen.len() > before).await;
    assert_eq!(payloads_of(&collected, "call_transferred").len(), 1, "still exactly one transfer");
    assert_eq!(
        payloads_of(&collected, "call_consultation_origin")
            .into_iter()
            .filter(|event| event["consultation_stage"] == "released")
            .count(),
        1,
        "still exactly one release report"
    );

    // Vendor review 2026-12-18 #1: the final NOTIFY reaches the REFER
    // subscriber (alice, asserted above) only — neither the customer (U) nor
    // the consult peer (B) holds a REFER subscription on any dialog here.
    for (name, bystander) in [("charlie", &scene.charlie), ("bob", &scene.bob)] {
        let strays = bystander.notifies_received().await;
        assert!(strays.is_empty(), "{name} holds no REFER subscription, yet received {strays:?}");
    }
    scene.server.stop();
}

/// A Replaces takeover INVITE that arrives with NO REFER behind it — nobody
/// holds a REFER subscription on any dialog — must complete the takeover and
/// send no `Event: refer` NOTIFY to anybody (vendor review 2026-12-18 #1: a
/// blind NOTIFY to a subscription-less customer/trunk-side dialog draws 481s
/// from strict peers). The transferor's final NOTIFY is the REFER
/// completion's job on the referrer's own dialog (`finish_attended_refer`,
/// asserted by the pairing tests above). Red while the takeover teardown
/// blind-notified the replaced session's caller dialog.
#[tokio::test]
async fn test_replaces_takeover_without_a_refer_notifies_nobody() {
    let _ = tracing_subscriber::fmt::try_init();
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users { user.is_support_webrtc = false; }
    let server = Arc::new(E2eTestServer::start_with_inject(config, E2eTestServerInject {
        users, ..Default::default()
    }).await.unwrap());
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let mut original = Vec::new();
    // call1: alice -> charlie (main); call2: alice -> bob (consult)
    for (caller, callee, name) in [(alice.clone(), charlie.clone(), "charlie"), (alice.clone(), bob.clone(), "bob")] {
        let dial = rustpbx::utils::spawn({ let caller = caller.clone(); let sdp = sdp.clone(); async move { caller.make_call(name, Some(sdp)).await.unwrap() } });
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for event in callee.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        callee.answer_call(&id, Some(sdp.clone())).await.unwrap();
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        let sent = dial.await.unwrap();
        caller.set_answer_sdp(&sent, &sdp).await;
        callee.set_answer_sdp(&received, &sdp).await;
        original.push((sent, received));
    }
    let registry = &server.server_ref.active_call_registry;
    let consult = &original[1].0;
    let replaces = format!("{};to-tag={};from-tag={}", consult.call_id, consult.remote_tag, consult.local_tag);
    // The transferee (charlie) dials the consult target directly with the
    // Replaces header — no REFER anywhere, no subscription on any dialog.
    let takeover = rustpbx::utils::spawn({
        let charlie = charlie.clone();
        let sdp = sdp.clone();
        let replaces = replaces.clone();
        async move {
            charlie
                .make_call_with_headers("bob", Some(sdp), vec![("Replaces".to_string(), replaces)])
                .await
                .unwrap()
        }
    });
    let answered = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                if let TestUaEvent::IncomingCall(id, _) = event {
                    bob.answer_call(&id, Some(sdp.clone())).await.unwrap();
                    return id;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("the takeover INVITE rings the consult target");
    let takeover_sent = takeover.await.unwrap();
    charlie.set_answer_sdp(&takeover_sent, &sdp).await;
    bob.set_answer_sdp(&answered, &sdp).await;

    // The takeover completes: the replaced consult session is released and
    // the surviving parties are bridged in the replacement session —
    // deliberately no transfer room.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if registry.count() == 2 { break; }
            alice.process_dialog_events().await.unwrap();
            charlie.process_dialog_events().await.unwrap();
            bob.process_dialog_events().await.unwrap();
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("the replaced consult session must be released after the takeover");
    let rooms: Vec<usize> = server.server_ref.conference_server.list_conferences_detail().await
        .into_iter().map(|room| room.participant_count()).collect();
    assert!(rooms.is_empty(), "the direct takeover must not build a transfer room: {rooms:?}");

    // Quiet window after the takeover: no dialog here holds a REFER
    // subscription, so no `Event: refer` NOTIFY may reach anyone — not the
    // replaced session's caller (alice), not the takeover originator.
    sleep(Duration::from_millis(1500)).await;
    for (name, ua) in [("alice", &alice), ("charlie", &charlie), ("bob", &bob)] {
        let strays = ua.notifies_received().await;
        assert!(strays.is_empty(), "{name} holds no REFER subscription, yet received {strays:?}");
    }
    server.stop();
}
