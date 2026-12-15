//! The merge retrieve mark. A device that announces a client-local merge
//! BEFORE resuming its held main leg (restsend-call announces first) gets that
//! resume's `call_unheld` after the room events, carrying the reason; every
//! other retrieve stays a plain `call_unheld`.
use super::*;
use crate::call::domain::LegState;
use crate::call::{DialDirection, Dialplan};
use crate::proxy::tests::common::{create_test_request, create_test_server_with_rwi_gateway};
use crate::proxy::tests::test_sip_session_regressions::build_session_with_cmd_rx_on;
use tokio::sync::broadcast;

const MAIN: &str = "main-call";
const CONSULT: &str = "consult-call";
/// The chairman's dialog on the main call: the leg that is held and resumed.
const CHAIRMAN: &str = "callee";
/// The consulted seat's leg on the consult connection.
const THIRD: &str = "consult-x";

type Tap = broadcast::Receiver<crate::rwi::gateway::EventCacheEntry>;

/// A held main call (`main-call`, chairman 1001) and its connected consult
/// connection (`consult-call`, consulted seat 1002). Each lives on its own
/// server; they share nothing but the RWI gateway, which is where the mark
/// lives. Setup events are drained.
async fn held_main_call_and_consult()
-> (Tap, crate::rwi::RwiGatewayRef, SipSession, SipSession) {
    let gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        MAIN.into(),
        crate::rwi::proto::CallMeta {
            session_id: Some(MAIN.into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    gateway.meta_store.insert(
        CONSULT.into(),
        crate::rwi::proto::CallMeta {
            session_id: Some(MAIN.into()),
            agent_id: Some("1002".into()),
            direction: Some("outbound".into()),
            consult_parent_session_id: Some(MAIN.into()),
            ..Default::default()
        },
    );
    let tap = gateway.subscribe_events();
    let gateway = crate::rwi::RwiGatewayRef::new(parking_lot::RwLock::new(gateway));
    let config = crate::config::ProxyConfig {
        route_originated_calls: false,
        ..Default::default()
    };
    let dialplan = |name: &str| {
        Dialplan::new(
            name.into(),
            create_test_request(
                rsipstack::sip::Method::Invite,
                "customer",
                None,
                "example.test",
                None,
            ),
            DialDirection::Inbound,
        )
    };
    let (main_server, _) =
        create_test_server_with_rwi_gateway(config.clone(), gateway.clone()).await;
    let (consult_server, _) = create_test_server_with_rwi_gateway(config, gateway.clone()).await;

    let (mut main, main_handle, _main_commands) =
        build_session_with_cmd_rx_on(main_server, dialplan("merge-main")).await;
    main.context.session_id = MAIN.into();
    let mut chairman = crate::call::domain::Leg::new(LegId::from(CHAIRMAN));
    chairman.agent_id = Some("1001".into());
    main.legs.insert(LegId::from(CHAIRMAN), chairman);
    hold_chairman(&mut main).await;

    let (mut consult, _consult_handle, _consult_commands) =
        build_session_with_cmd_rx_on(consult_server.clone(), dialplan("merge-consult")).await;
    consult.context.session_id = CONSULT.into();
    // The main call is alive on the consult's node (the standard topology):
    // a room end is classified against a live parent and keeps the main
    // call's meta, so the mark can only go away by an explicit clear.
    consult_server
        .active_call_registry
        .register_call_id(MAIN.into(), main_handle);
    consult.routed_consultation_origin = Some(RoutedConsultationOrigin {
        agent_id: "1001".into(),
        root_session_id: MAIN.into(),
        connected: true,
    });
    consult.meta.consult_parent_session_id = Some(MAIN.into());
    consult.update_leg_state(&LegId::from("caller"), LegState::Connected);
    let mut third = crate::call::domain::Leg::new(LegId::from(THIRD));
    third.remote_registered = true;
    third.agent_id = Some("1002".into());
    consult.legs.insert(LegId::from(THIRD), third);
    consult.update_leg_state(&LegId::from(THIRD), LegState::Connected);

    let mut tap = tap;
    drain(&mut tap);
    (tap, gateway, main, consult)
}

fn drain(tap: &mut Tap) -> Vec<crate::rwi::RwiEvent> {
    std::iter::from_fn(|| tap.try_recv().ok())
        .map(|entry| entry.event)
        .collect()
}

fn order(events: &[crate::rwi::RwiEvent]) -> Vec<&str> {
    events.iter().map(|event| event.event_type).collect()
}

fn unhelds(events: Vec<crate::rwi::RwiEvent>) -> Vec<crate::rwi::RwiEvent> {
    events
        .into_iter()
        .filter(|event| event.event_type == "call_unheld")
        .collect()
}

/// The device resumes the held chairman leg: the physical Hold -> Connected
/// edge and the hook that reports it (what an inbound re-INVITE does).
async fn resume_chairman(main: &mut SipSession) {
    let leg = LegId::from(CHAIRMAN);
    main.update_leg_state(&leg, LegState::Connected);
    main.fire_hold_transition_hooks(&leg, Some(LegState::Hold), LegState::Connected)
        .await;
}

async fn hold_chairman(main: &mut SipSession) {
    let leg = LegId::from(CHAIRMAN);
    main.update_leg_state(&leg, LegState::Hold);
    main.fire_hold_transition_hooks(&leg, Some(LegState::Connected), LegState::Hold)
        .await;
}

fn mark_of(gateway: &crate::rwi::RwiGatewayRef) -> Option<crate::rwi::proto::MergeResumeMark> {
    gateway
        .read()
        .meta_store
        .get_sync(MAIN)
        .and_then(|meta| meta.merge_resume_mark)
}

/// The announcement reports the room first, with no retrieve on the wire; the
/// resume that follows is the merge's own retrieve — last, with its reason,
/// under the main call's identity and enrichment.
#[tokio::test]
async fn merge_first_marker_orders_room_events_before_the_reasoned_unheld() {
    let (mut tap, gateway, mut main, mut consult) = held_main_call_and_consult().await;

    consult.note_local_three_way_merged();
    let announced = drain(&mut tap);
    assert_eq!(
        order(&announced),
        [
            "call_consultation_released",
            "call_consultation_released",
            "conference_created",
            "conference_member_joined",
        ],
        "the announcement reports the room and no retrieve: {announced:?}"
    );
    assert!(mark_of(&gateway).is_some(), "the announcement arms the mark");

    resume_chairman(&mut main).await;
    let resumed = drain(&mut tap);
    assert_eq!(order(&resumed), ["call_unheld"], "{resumed:?}");
    let unheld = &resumed[0];
    assert_eq!(unheld.call_id.as_deref(), Some(MAIN));
    assert_eq!(unheld.payload["leg_id"], CHAIRMAN);
    assert_eq!(unheld.payload["unhold_reason"], "conference_merge");
    assert_eq!(unheld.payload["merge_consult_session_id"], CONSULT);
    assert_eq!(unheld.payload["conference_mode"], "client_local");
    assert!(
        unheld.payload["media_resumed_at"]
            .as_str()
            .is_some_and(|at| !at.is_empty()),
        "{}",
        unheld.payload
    );
    assert_eq!(unheld.payload["agent_id"], "1001", "enrichment still applies");
    assert!(
        mark_of(&gateway).is_none(),
        "the retrieve spends the mark"
    );
}

/// Legacy device order (resume first, announce after): that retrieve is
/// already on the wire as a plain retrieve, and the late announcement must
/// not be worn by any later retrieve — a held leg precedes every later
/// retrieve and clears the mark.
#[tokio::test]
async fn legacy_marker_after_resume_never_stamps_a_later_unheld() {
    let (mut tap, gateway, mut main, mut consult) = held_main_call_and_consult().await;

    resume_chairman(&mut main).await;
    let resumed = drain(&mut tap);
    assert_eq!(order(&resumed), ["call_unheld"], "{resumed:?}");
    assert!(resumed[0].payload.get("unhold_reason").is_none());

    consult.note_local_three_way_merged();
    let announced = drain(&mut tap);
    assert_eq!(announced.iter().filter(|e| e.event_type == "call_unheld").count(), 0);

    hold_chairman(&mut main).await;
    assert_eq!(order(&drain(&mut tap)), ["call_held"]);
    assert!(
        mark_of(&gateway).is_none(),
        "a held leg clears the late mark before any later retrieve"
    );

    resume_chairman(&mut main).await;
    let resumed = drain(&mut tap);
    assert_eq!(order(&resumed), ["call_unheld"], "{resumed:?}");
    assert!(
        resumed[0].payload.get("unhold_reason").is_none(),
        "a retrieve after a fresh hold is a plain retrieve: {}",
        resumed[0].payload
    );
}

/// The mark is spent by the first retrieve: a hold/resume cycle after the
/// merge is ordinary call control.
#[tokio::test]
async fn merge_resume_mark_is_consumed_by_the_first_unheld() {
    let (mut tap, gateway, mut main, mut consult) = held_main_call_and_consult().await;

    consult.note_local_three_way_merged();
    drain(&mut tap);
    resume_chairman(&mut main).await;
    let first = unhelds(drain(&mut tap));
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].payload["unhold_reason"], "conference_merge");
    assert!(mark_of(&gateway).is_none(), "the retrieve spends the mark");

    hold_chairman(&mut main).await;
    drain(&mut tap);
    resume_chairman(&mut main).await;
    let second = unhelds(drain(&mut tap));
    assert_eq!(second.len(), 1);
    assert!(
        second[0].payload.get("unhold_reason").is_none(),
        "{}",
        second[0].payload
    );
}

/// A split (`talk` edge) ends the announced room: the main call's next
/// retrieve is not the merge's.
#[tokio::test]
async fn talk_split_clears_the_merge_resume_mark() {
    let (mut tap, gateway, mut main, mut consult) = held_main_call_and_consult().await;

    consult.note_local_three_way_merged();
    drain(&mut tap);
    assert!(mark_of(&gateway).is_some());

    consult.end_local_three_way(true);
    assert!(mark_of(&gateway).is_none(), "the split clears the mark");

    resume_chairman(&mut main).await;
    let resumed = unhelds(drain(&mut tap));
    assert_eq!(resumed.len(), 1);
    assert!(
        resumed[0].payload.get("unhold_reason").is_none(),
        "{}",
        resumed[0].payload
    );
}

/// The consult connection ending (the device gave up without a `talk` edge)
/// also ends the announced room.
#[tokio::test]
async fn consult_cleanup_clears_the_merge_resume_mark() {
    let (mut tap, gateway, mut main, mut consult) = held_main_call_and_consult().await;

    consult.note_local_three_way_merged();
    drain(&mut tap);
    assert!(mark_of(&gateway).is_some());

    consult.cleanup().await;
    assert!(mark_of(&gateway).is_none(), "the consult end clears the mark");

    resume_chairman(&mut main).await;
    let resumed = unhelds(drain(&mut tap));
    assert_eq!(resumed.len(), 1);
    assert!(
        resumed[0].payload.get("unhold_reason").is_none(),
        "{}",
        resumed[0].payload
    );
}

/// No retrieve within the device's resume budget: the mark expires on its
/// own and a much later retrieve stays plain.
#[tokio::test]
async fn merge_resume_mark_expires_without_a_resume() {
    let (mut tap, gateway, mut main, mut consult) = held_main_call_and_consult().await;

    consult.note_local_three_way_merged();
    drain(&mut tap);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(16)).await;

    resume_chairman(&mut main).await;
    let resumed = unhelds(drain(&mut tap));
    assert_eq!(resumed.len(), 1);
    assert!(
        resumed[0].payload.get("unhold_reason").is_none(),
        "{}",
        resumed[0].payload
    );
    assert!(
        mark_of(&gateway).is_none(),
        "the expired mark is dropped, not left behind"
    );
}

/// A main call that is a transfer successor keeps its retained-transfer
/// payload on the reasoned retrieve: the mark adds to the flat payload, it
/// does not bypass it.
#[tokio::test]
async fn stamped_unheld_keeps_the_retained_transfer_payload() {
    let (mut tap, _gateway, mut main, mut consult) = held_main_call_and_consult().await;
    main.retained_transfer = Some((
        LegId::from(CHAIRMAN),
        crate::rwi::proto::RetainedTransfer {
            root_session_id: MAIN.into(),
            direction: "inbound".into(),
            agent_id: "1001".into(),
            root: None,
        },
    ));

    consult.note_local_three_way_merged();
    drain(&mut tap);
    resume_chairman(&mut main).await;
    let resumed = unhelds(drain(&mut tap));
    assert_eq!(resumed.len(), 1);
    assert_eq!(resumed[0].payload["retained_transfer"]["agent_id"], "1001");
    assert_eq!(resumed[0].payload["unhold_reason"], "conference_merge");
}

/// A client-local merge is confirmed to the announcing device BEFORE the
/// relay to the consulted side completes: the device resumes its held main
/// leg on that response, and a far end that never answers the marker (an
/// external consult leg holds the marker bound) must not hold the resume.
#[tokio::test]
async fn merged_marker_is_confirmed_before_the_relay_completes() {
    use rsipstack::dialog::dialog::{Dialog, TransactionCommand, TransactionHandle};
    use rsipstack::dialog::invitation::InviteOption;
    use rsipstack::sip::{Header, Method, SipMessage, StatusCode};
    use rsipstack::transport::udp::UdpConnection;
    use tokio::net::UdpSocket;

    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        MAIN.into(),
        crate::rwi::proto::CallMeta {
            session_id: Some(MAIN.into()),
            agent_id: Some("1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        std::sync::Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(
        server.clone(),
        Dialplan::new(
            "merge-confirm".into(),
            create_test_request(Method::Invite, "customer", None, "example.test", None),
            DialDirection::Inbound,
        ),
    )
    .await;
    session.meta.consult_parent_session_id = Some(MAIN.into());
    session.routed_consultation_origin = Some(RoutedConsultationOrigin {
        agent_id: "1001".into(),
        root_session_id: MAIN.into(),
        connected: true,
    });
    session.update_leg_state(&LegId::from("caller"), LegState::Connected);
    // The consulted leg owns a confirmed dialog to a UDP peer that answered
    // the INVITE and never answers anything else: the relayed marker waits
    // for the relay bound.
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = peer.local_addr().unwrap();
    let endpoint = server.endpoint.inner.clone();
    for addr in endpoint.transport_layer.get_addrs() {
        endpoint.transport_layer.del_transport(&addr);
    }
    let transport = UdpConnection::create_connection("127.0.0.1:0".parse().unwrap(), None, None)
        .await
        .unwrap();
    let local_addr = transport.get_addr().addr.to_string();
    endpoint.transport_layer.add_transport(transport.into());
    let serving_endpoint = endpoint.clone();
    let _serving = tokio::spawn(async move { serving_endpoint.serve().await.unwrap(); });
    let target: rsipstack::sip::Uri = format!("sip:peer@{peer_addr}").parse().unwrap();
    let origin: rsipstack::sip::Uri = format!("sip:dispatcher@{local_addr}").parse().unwrap();
    let (dialog_tx, mut dialog_rx) = tokio::sync::mpsc::unbounded_channel();
    let dial = server.dialog_layer.do_invite(
        InviteOption {
            caller: origin.clone(),
            callee: target.clone(),
            contact: origin,
            ..Default::default()
        },
        dialog_tx,
    );
    let mut packet = [0u8; 8192];
    let answer = async {
        let (size, source) = peer.recv_from(&mut packet).await.unwrap();
        let SipMessage::Request(invite) = SipMessage::try_from(&packet[..size]).unwrap() else {
            panic!("expected an INVITE on the peer transport");
        };
        let mut response = endpoint.make_response(&invite, StatusCode::OK, None);
        response.headers.retain(|header| !matches!(header, Header::To(_)));
        response.headers.push(Header::To(format!("<{target}>;tag=peer").into()));
        response.headers.push(Header::Contact(format!("<{target}>").into()));
        peer.send_to(response.to_string().as_bytes(), source).await.unwrap();
    };
    let (accepted, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(dial, answer)
    })
    .await
    .expect("peer SIP dialog must establish");
    let (callee_dialog, _callee_response) = accepted.unwrap();
    while dialog_rx.try_recv().is_ok() {}
    session.callee_dialogs.insert(callee_dialog.id(), ());
    session.legs.insert(
        LegId::from("callee"),
        crate::call::domain::Leg::new(LegId::from("callee")),
    );
    session
        .legs
        .set_dialog(LegId::from("callee"), Dialog::Invite(callee_dialog));
    session.update_leg_state(&LegId::from("callee"), LegState::Connected);

    let dialog = session.caller_dialog.as_ref().unwrap().id();
    let mut update = create_test_request(Method::Update, "customer", None, "example.test", None);
    update.headers.push(Header::UserToUser(
        "consult-state=merged;conference-scope=local".into(),
    ));
    let (transaction, mut responses) = TransactionHandle::new();

    // Paused clock: the bound elapses the moment nothing is runnable, so the
    // reply's clock offset tells whether it went out before the relay waited.
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let reply = tokio::spawn(async move {
        responses.recv().await.map(|cmd| {
            let ok = matches!(
                cmd,
                TransactionCommand::Respond {
                    status: StatusCode::OK,
                    ..
                }
            );
            (ok, started.elapsed())
        })
    });
    let result = session
        .handle_dialog_state(DialogState::Updated(dialog, update, transaction))
        .await;
    assert!(result.is_ok(), "the marker UPDATE must succeed: {result:?}");
    let (ok, at) = reply.await.unwrap().expect("the device must get a response");
    assert!(ok, "the announcement is confirmed with 200");
    assert!(
        at < Duration::from_secs(1),
        "confirmed before the relay bound, took {at:?}"
    );
}
