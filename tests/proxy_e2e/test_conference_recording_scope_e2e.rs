//! Recording scope at a conference join, end to end.
//!
//! Two established calls are moved by REFER into a conference room — the
//! network-conference flow of `test_network_conference_factory_and_existing_
//! calls` — and the `three_way` scope rule decides what happens to each
//! session's own recording. Recorder state is read from the live sessions
//! involved: the two moved calls, and the call that created the room (which,
//! being a dial-in session, has no auto recorder).

use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

use rustpbx::call::domain::CallCommand;
use rustpbx::config::{MediaProxyMode, RecordingPolicy};
use rustpbx::proxy::proxy_call::sip_session::SipSessionHandle;

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::test_ua::TestUaEvent;

const SDP: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n";

/// The three sessions of one conference, as seen by the PBX.
struct Sessions {
    /// The call that was alice ↔ bob; alice's leg is in the room.
    first_call: SipSessionHandle,
    /// The call that was bob ↔ charlie; charlie's leg is in the room.
    second_call: SipSessionHandle,
    /// bob's call to the conference factory; it put the first participant
    /// into the room. It has no auto recorder (dial-in conference sessions
    /// are handled before the recording policy is applied).
    room_creator: SipSessionHandle,
}

async fn recorder_active(handle: &SipSessionHandle) -> bool {
    let (reply, response) = tokio::sync::oneshot::channel();
    handle
        .send_command(CallCommand::QueryRecorderStatus { reply })
        .expect("the session accepts commands");
    tokio::time::timeout(Duration::from_secs(5), response)
        .await
        .expect("the session answers the recorder query")
        .expect("the recorder query is delivered")
        .expect("the recorder query succeeds")
        .active
}

/// Wait until every listed session's recorder is in the given state.
async fn wait_until_recorders(handles: &[&SipSessionHandle], active: bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut settled = true;
            for handle in handles {
                if recorder_active(handle).await != active {
                    settled = false;
                }
            }
            if settled {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("recorders did not all become active={active}"));
}

/// Observe for about a second that every listed session's recorder keeps
/// the given state.
async fn assert_recorders_hold(handles: &[&SipSessionHandle], active: bool) {
    for _ in 0..12 {
        for handle in handles {
            assert_eq!(
                recorder_active(handle).await,
                active,
                "recorder state must hold while the conference is up"
            );
        }
        sleep(Duration::from_millis(80)).await;
    }
}

/// Move two established calls into a conference room under a recording
/// policy with the given scopes. All three auto recorders are running
/// before the move.
async fn conference_under(scopes: &[(&str, bool)]) -> (Arc<E2eTestServer>, Sessions) {
    let recordings = tempfile::tempdir().expect("recording directory");
    let port = portpicker::pick_unused_port().unwrap();
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.media_proxy = MediaProxyMode::All;
    config.conference_factory_uri = Some(format!("sip:conference@127.0.0.1:{port}"));
    config.recording = Some(RecordingPolicy {
        enabled: Some(true),
        path: Some(recordings.path().to_string_lossy().to_string()),
        scopes: scopes
            .iter()
            .map(|(key, record)| (key.to_string(), *record))
            .collect(),
        ..Default::default()
    });
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users {
        user.is_support_webrtc = false;
    }
    let server = Arc::new(
        E2eTestServer::start_with_inject(
            config,
            E2eTestServerInject {
            realtime_presets: None,
                bans: None,
                queue_enricher: None,
                users,
                ..Default::default()
            },
        )
        .await
        .expect("server"),
    );
    let factory = format!("sip:conference@{}", server.proxy_addr);
    let mut effective = (*server.server_ref.proxy_config.load_full()).clone();
    effective.conference_factory_uri = Some(factory);
    server.server_ref.proxy_config.store(Arc::new(effective));

    let alice = server.create_ua("alice").await.unwrap();
    let bob = server.create_ua("bob").await.unwrap();
    let charlie = server.create_ua("charlie").await.unwrap();
    let sdp = SDP.to_string();

    let mut original = Vec::new();
    for (caller, callee, name) in [
        (alice.clone(), bob.clone(), "bob"),
        (bob.clone(), charlie.clone(), "charlie"),
    ] {
        let dial = rustpbx::utils::spawn({
            let caller = caller.clone();
            let sdp = sdp.clone();
            async move { caller.make_call(name, Some(sdp)).await.unwrap() }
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
        original.push((sent, received));
    }

    let registry = &server.server_ref.active_call_registry;
    let first_call = registry
        .get_handle_by_dialog(&original[0].0.call_id)
        .expect("the first call is a session");
    let second_call = registry
        .get_handle_by_dialog(&original[1].0.call_id)
        .expect("the second call is a session");

    // bob opens the room with a call to the factory.
    bob.send_reinvite(&original[0].1, Some(sdp.replace("sendrecv", "sendonly")))
        .await
        .unwrap();
    let focus_dialog = bob.make_call("conference", Some(sdp.clone())).await.unwrap();
    let room = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(room) = server
                .server_ref
                .conference_server
                .list_conferences_detail()
                .await
                .into_iter()
                .find(|room| room.focus_uri.is_some() && room.participant_count() == 1)
            {
                return room;
            }
            bob.process_dialog_events().await.unwrap();
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let room_uri = room.focus_uri.unwrap();
    let sessions = Sessions {
        first_call,
        second_call,
        room_creator: registry
            .get_handle_by_dialog(&focus_dialog.call_id)
            .expect("the room creator is a session"),
    };

    // The two ordinary calls auto-record. The room creator does not: a
    // dial-in conference session (the factory call) is handled before the
    // recording policy is applied to a plan, so it has no recorder to begin
    // with — which is why the conference's recording cannot simply be "the
    // room creator's".
    let recorded = [&sessions.first_call, &sessions.second_call];
    wait_until_recorders(&recorded, true).await;
    wait_until_recorders(&[&sessions.room_creator], false).await;

    // Both existing calls are referred into the room.
    for old in [original[0].1.clone(), original[1].0.clone()] {
        assert_eq!(bob.send_refer(&old, &room_uri).await.unwrap(), 202);
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                for (ua, expected) in [(&alice, &original[0].0), (&charlie, &original[1].1)] {
                    let events = ua.process_dialog_events().await.unwrap();
                    assert!(
                        !events.iter().any(|event| match event {
                            TestUaEvent::CallTerminated(id) => id == expected,
                            _ => false,
                        }),
                        "the migrated dialog must survive: {events:?}"
                    );
                }
                for event in bob.process_dialog_events().await.unwrap() {
                    assert!(
                        !matches!(&event, TestUaEvent::CallTerminated(id) if id == &old),
                        "PBX must wait for the transferor's BYE"
                    );
                    if let TestUaEvent::ReferNotify(_, body, state) = event
                        && state.starts_with("terminated")
                    {
                        assert!(body.contains("200 OK"), "{body}");
                        return;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        bob.hangup(&old).await.unwrap();
    }

    (server, sessions)
}

/// `three_way = false`: conferences are not recorded — both moved calls end
/// their own recording at the join.
#[tokio::test]
async fn three_way_off_ends_every_sessions_recording() {
    let _ = tracing_subscriber::fmt::try_init();
    let (server, sessions) = conference_under(&[("three_way", false)]).await;

    let moved = [&sessions.first_call, &sessions.second_call];
    wait_until_recorders(&moved, false).await;
    assert_recorders_hold(&moved, false).await;

    server.stop();
}

/// `three_way = true`: the conference is recorded as ONE file. The session
/// whose recording stands for it is the first to join that has a recording
/// of its own — here the first moved call, since the room creator has none.
/// The second moved call ends its own.
#[tokio::test]
async fn three_way_on_keeps_a_single_recording() {
    let _ = tracing_subscriber::fmt::try_init();
    let (server, sessions) = conference_under(&[("three_way", true)]).await;

    wait_until_recorders(&[&sessions.second_call], false).await;
    assert_recorders_hold(&[&sessions.second_call], false).await;
    assert_recorders_hold(&[&sessions.first_call], true).await;

    server.stop();
}

/// Without a `three_way` rule nothing changes: both calls keep their own
/// recording, as before.
#[tokio::test]
async fn without_a_rule_every_session_keeps_recording() {
    let _ = tracing_subscriber::fmt::try_init();
    let (server, sessions) = conference_under(&[]).await;

    let moved = [&sessions.first_call, &sessions.second_call];
    assert_recorders_hold(&moved, true).await;

    server.stop();
}
