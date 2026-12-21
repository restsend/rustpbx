//! Connected line after a transfer: the parties that stay in the call learn
//! who they now talk to through an in-dialog UPDATE with
//! `P-Asserted-Identity`, so their phones stop showing the transferor.

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::test_ua::{TestUa, TestUaEvent};
use rsipstack::dialog::DialogId;
use rustpbx::config::MediaProxyMode;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

const SDP: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n";

async fn start_server() -> Arc<E2eTestServer> {
    start_server_with_display_update(true).await
}

async fn start_server_with_display_update(send_display_update: bool) -> Arc<E2eTestServer> {
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    config.send_display_update = send_display_update;
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users {
        user.is_support_webrtc = false;
        user.display_name = match user.username.as_str() {
            "alice" => Some("Alice Example".to_string()),
            "charlie" => Some("Charlie Example".to_string()),
            _ => None,
        };
    }
    Arc::new(
        E2eTestServer::start_with_inject(
            config,
            E2eTestServerInject {
                users,
                ..Default::default()
            },
        )
        .await
        .expect("E2E server start failed"),
    )
}

/// `caller` calls `name`; `callee` answers. Returns (caller side, callee side).
async fn connect(caller: &TestUa, callee: &TestUa, name: &str) -> (DialogId, DialogId) {
    let dial = rustpbx::utils::spawn({
        let caller = caller.clone();
        let name = name.to_string();
        async move {
            caller
                .make_call(&name, Some(SDP.to_string()))
                .await
                .unwrap()
        }
    });
    let received = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for event in callee.process_dialog_events().await.unwrap() {
                if let TestUaEvent::IncomingCall(id, _) = event {
                    callee
                        .answer_call(&id, Some(SDP.to_string()))
                        .await
                        .unwrap();
                    return id;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("callee must receive the call");
    let sent = dial.await.unwrap();
    caller.set_answer_sdp(&sent, SDP).await;
    callee.set_answer_sdp(&received, SDP).await;
    (sent, received)
}

/// Process events of all `uas` until each of `expected` (UA index, dialog)
/// has received a connected-party UPDATE; returns the identities in order.
async fn wait_connected_parties(uas: &[&TestUa], expected: &[(usize, &DialogId)]) -> Vec<String> {
    let mut found: Vec<Option<String>> = vec![None; expected.len()];
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            for (index, ua) in uas.iter().enumerate() {
                for event in ua.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::ConnectedParty(id, identity) = event {
                        for (slot, (ua_index, dialog)) in expected.iter().enumerate() {
                            if *ua_index == index && **dialog == id {
                                found[slot] = Some(identity.clone());
                            }
                        }
                    }
                }
            }
            if found.iter().all(Option::is_some) {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("connected-party UPDATEs missing: {found:?}"));
    found.into_iter().map(Option::unwrap).collect()
}

/// Blind transfer inside one session: alice calls bob, bob transfers alice
/// to charlie. Alice learns she talks to charlie, charlie that he got alice.
#[tokio::test]
async fn blind_transfer_tells_both_parties_who_they_talk_to() {
    let _ = tracing_subscriber::fmt::try_init();
    let server = start_server().await;
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let (alice_dialog, bob_dialog) = connect(&alice, &bob, "bob").await;
    server
        .wait_for_active_call(Duration::from_secs(3))
        .await
        .expect("call must be active");

    let charlie_answer = rustpbx::utils::spawn({
        let charlie = charlie.clone();
        async move {
            loop {
                for event in charlie.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        charlie
                            .answer_call(&id, Some(SDP.to_string()))
                            .await
                            .unwrap();
                        charlie.set_answer_sdp(&id, SDP).await;
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }
    });
    let charlie_uri = format!("sip:charlie@127.0.0.1:{}", charlie.local_port());
    assert_eq!(
        bob.send_refer(&bob_dialog, &charlie_uri).await.unwrap(),
        202
    );
    let charlie_dialog = tokio::time::timeout(Duration::from_secs(5), charlie_answer)
        .await
        .expect("charlie must receive the transferred call")
        .unwrap();

    let identities = wait_connected_parties(
        &[&alice, &charlie],
        &[(0, &alice_dialog), (1, &charlie_dialog)],
    )
    .await;
    // Both name the PBX as host, never a phone's own contact address.
    assert_eq!(
        identities[0],
        format!("\"Charlie Example\" <sip:charlie@{}>", server.proxy_addr),
        "alice must see charlie"
    );
    assert_eq!(
        identities[1],
        format!("\"Alice Example\" <sip:alice@{}>", server.proxy_addr),
        "charlie must see alice"
    );
    for event in bob.process_dialog_events().await.unwrap() {
        assert!(
            !matches!(event, TestUaEvent::ConnectedParty(..)),
            "the transferor leaves and needs no update"
        );
    }
    server.stop();
}

/// Attended transfer across two sessions: alice calls bob, bob consults
/// charlie, then bob transfers alice to charlie with Replaces.
#[tokio::test]
async fn attended_transfer_tells_both_parties_who_they_talk_to() {
    let _ = tracing_subscriber::fmt::try_init();
    let server = start_server().await;
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let (alice_dialog, bob_main) = connect(&alice, &bob, "bob").await;
    let (bob_consult, charlie_dialog) = connect(&bob, &charlie, "charlie").await;
    bob.send_reinvite(&bob_main, Some(SDP.replace("sendrecv", "sendonly")))
        .await
        .unwrap();

    let replaces = format!(
        "{};to-tag={};from-tag={}",
        bob_consult.call_id, bob_consult.remote_tag, bob_consult.local_tag
    );
    let target = format!(
        "sip:charlie@{}?Replaces={}",
        server.proxy_addr,
        urlencoding::encode(&replaces)
    );
    assert_eq!(bob.send_refer(&bob_main, &target).await.unwrap(), 202);

    let identities = wait_connected_parties(
        &[&alice, &charlie],
        &[(0, &alice_dialog), (1, &charlie_dialog)],
    )
    .await;
    // Both name the PBX as host, never a phone's own contact address.
    assert_eq!(
        identities[0],
        format!("\"Charlie Example\" <sip:charlie@{}>", server.proxy_addr),
        "alice must see charlie"
    );
    assert_eq!(
        identities[1],
        format!("\"Alice Example\" <sip:alice@{}>", server.proxy_addr),
        "charlie must see alice"
    );
    server.stop();
}

/// By default (`[proxy] send_display_update = false`), no connected-party
/// UPDATE is sent to either remaining party after a transfer.
#[tokio::test]
async fn send_display_update_defaults_off_and_skips_transfer_updates() {
    let _ = tracing_subscriber::fmt::try_init();
    let server = start_server_with_display_update(false).await;
    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let (_alice_dialog, bob_dialog) = connect(&alice, &bob, "bob").await;
    server
        .wait_for_active_call(Duration::from_secs(3))
        .await
        .expect("call must be active");

    let charlie_answer = rustpbx::utils::spawn({
        let charlie = charlie.clone();
        async move {
            loop {
                for event in charlie.process_dialog_events().await.unwrap() {
                    if let TestUaEvent::IncomingCall(id, _) = event {
                        charlie
                            .answer_call(&id, Some(SDP.to_string()))
                            .await
                            .unwrap();
                        charlie.set_answer_sdp(&id, SDP).await;
                        return id;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }
    });
    let charlie_uri = format!("sip:charlie@127.0.0.1:{}", charlie.local_port());
    assert_eq!(
        bob.send_refer(&bob_dialog, &charlie_uri).await.unwrap(),
        202
    );
    let _charlie_dialog = tokio::time::timeout(Duration::from_secs(5), charlie_answer)
        .await
        .expect("charlie must receive the transferred call")
        .unwrap();

    // Poll briefly to confirm neither party receives a connected-party UPDATE.
    let _ = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            for (name, ua) in [("alice", &alice), ("charlie", &charlie)] {
                for event in ua.process_dialog_events().await.unwrap() {
                    assert!(
                        !matches!(event, TestUaEvent::ConnectedParty(..)),
                        "{name} must not receive a connected-party UPDATE when send_display_update = false"
                    );
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    server.stop();
}
