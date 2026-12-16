//! Semi-attended transfer: B consults C and completes the transfer while C
//! still rings. Desk phones (e.g. Yealink) then send a REFER whose Replaces
//! names the ringing consultation.

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::test_ua::{TestUa, TestUaEvent};
use rsipstack::dialog::DialogId;
use rustpbx::config::MediaProxyMode;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{sleep, timeout};

const SDP: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n";

/// First INVITE that reaches `ua`, ignoring the dialogs in `known`.
async fn next_incoming(ua: &TestUa, known: &[DialogId]) -> DialogId {
    timeout(Duration::from_secs(5), async {
        loop {
            for event in ua.process_dialog_events().await.unwrap() {
                if let TestUaEvent::IncomingCall(id, _) = event
                    && !known.contains(&id)
                {
                    return id;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("incoming call")
}

/// A -> B answered, B -> C ringing, B sends REFER with Replaces naming the
/// ringing consultation: the consultation ends and C rings again for A.
#[tokio::test]
async fn refer_replacing_a_ringing_consultation_transfers_blind() {
    let _ = tracing_subscriber::fmt::try_init();
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users {
        user.is_support_webrtc = false;
    }
    let server = E2eTestServer::start_with_inject(
        config,
        E2eTestServerInject {
            users,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let alice = Arc::new(server.create_ua("alice").await.unwrap());
    let bob = Arc::new(server.create_ua("bob").await.unwrap());
    let charlie = server.create_ua("charlie").await.unwrap();

    // A -> B, answered.
    let dial = rustpbx::utils::spawn({
        let alice = alice.clone();
        async move { alice.make_call("bob", Some(SDP.to_string())).await }
    });
    let at_bob = next_incoming(&bob, &[]).await;
    bob.answer_call(&at_bob, Some(SDP.to_string()))
        .await
        .unwrap();
    let at_alice = dial.await.unwrap().unwrap();

    // B -> C, ringing only.
    let consult = rustpbx::utils::spawn({
        let bob = bob.clone();
        async move { bob.make_call("charlie", Some(SDP.to_string())).await }
    });
    let consult_at_charlie = next_incoming(&charlie, &[]).await;
    charlie.ring_call(&consult_at_charlie).await.unwrap();
    let consult_at_bob = timeout(Duration::from_secs(5), async {
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                if let TestUaEvent::CallRinging(id) = event
                    && id != at_bob
                {
                    return id;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("B hears the consultation ring");

    // B completes the transfer while C still rings.
    let replaces = format!(
        "{};to-tag={};from-tag={}",
        consult_at_bob.call_id, consult_at_bob.remote_tag, consult_at_bob.local_tag
    );
    let target = format!(
        "sip:charlie@{}?Replaces={}",
        server.proxy_addr,
        urlencoding::encode(&replaces)
    );
    assert_eq!(bob.send_refer(&at_bob, &target).await.unwrap(), 202);

    // The consultation is cancelled, and C rings again for A.
    let transferred = next_incoming(&charlie, &[consult_at_charlie.clone()]).await;
    assert_ne!(transferred.call_id, consult_at_charlie.call_id);
    assert!(
        timeout(Duration::from_secs(5), consult)
            .await
            .unwrap()
            .unwrap()
            .is_err(),
        "the consultation must end unanswered"
    );
    charlie
        .answer_call(&transferred, Some(SDP.to_string()))
        .await
        .unwrap();

    // B gets a successful final NOTIFY and keeps no call.
    let notify = timeout(Duration::from_secs(8), async {
        loop {
            for event in bob.process_dialog_events().await.unwrap() {
                if let TestUaEvent::ReferNotify(_, body, state) = event
                    && state.starts_with("terminated")
                {
                    return body;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("final REFER NOTIFY");
    assert!(notify.contains("SIP/2.0 200"), "{notify}");

    // A's dialog survives the transfer ...
    for event in alice.process_dialog_events().await.unwrap() {
        assert!(
            !matches!(event, TestUaEvent::CallTerminated(ref id) if id == &at_alice),
            "A must stay connected: {event:?}"
        );
    }
    // ... and is bridged to C: C hanging up ends A's call.
    charlie.hangup(&transferred).await.unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            for event in alice.process_dialog_events().await.unwrap() {
                if matches!(event, TestUaEvent::CallTerminated(ref id) if id == &at_alice) {
                    return;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("C hanging up must end A's call");
    server.stop();
}
