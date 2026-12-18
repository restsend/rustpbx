//! The committed seat-transfer release: an agent-attributed transfer to a
//! successor application (satisfaction IVR / route point / next queue)
//! publishes the release object on the `call_transferred` callback and repeats
//! the IDENTICAL object on the transferor leg's own leg-scoped `call_hangup` —
//! consumers correlate the pair by `operation_id` and count the seat release
//! exactly once, in either callback order. The session-scoped teardown and
//! every other leg stay clean. The attended transfer (main call M, consult Q,
//! agent A) pairs its success callback with the replaced consult dialog the
//! same way; roles never swap with the REFER's initiating side.
use super::*;
use crate::call::domain::LegState;
use crate::proxy::proxy_call::sip_session::session;
use crate::proxy::tests::common::{create_test_request, create_test_server_with_rwi_gateway};

const ROOT: &str = "2f4c1a0b5d6e4f809a1b2c3d4e5f6a7b";

type Tap = tokio::sync::broadcast::Receiver<crate::rwi::EventCacheEntry>;

fn drain(events: &mut Tap) -> Vec<crate::rwi::RwiEvent> {
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|entry| entry.event)
        .collect()
}

fn agent_leg() -> crate::call::domain::Leg {
    let mut leg = crate::call::domain::Leg::new(LegId::from("callee"));
    leg.state = LegState::Connected;
    leg.agent_id = Some("1001".into());
    leg
}

/// A queue-served call: the customer on `caller`, serving agent 1001 on
/// `callee` (both connected, established).
async fn seat_session(session_id: &str) -> (SipSession, Tap) {
    let mut customer = crate::call::domain::Leg::new(LegId::from("caller"));
    customer.state = LegState::Connected;
    let (mut session, events) =
        teardown_session(session_id, vec![customer, agent_leg()], None).await;
    session.meta.root_session_id = Some(ROOT.into());
    session.meta.queue_name = Some("support".into());
    (session, events)
}

/// A UAC session on a SHARED server, keeping its registry handle: the attended
/// tests need real handles for the dialog→session pairing lookups.
async fn session_on(
    server: SipServerRef,
    session_id: &str,
    with_agent: bool,
) -> (SipSession, SipSessionHandle, Tap) {
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "agent-1",
        None,
        "rustpbx.com",
        None,
    );
    let context = CallContext {
        session_id: session_id.into(),
        dialplan: Arc::new(crate::call::Dialplan::new(
            session_id.into(),
            request,
            crate::call::DialDirection::Outbound,
        )),
        cookie: crate::call::TransactionCookie::default(),
        start_time: Instant::now(),
        original_caller: "sip:agent-1@rustpbx.com".into(),
        original_callee: "sip:13800000000@rustpbx.com".into(),
        max_forwards: 70,
        created_at: chrono::Utc::now().to_rfc3339(),
        metadata: None,
    };
    let (mut session, handle, _commands) =
        SipSession::new_uac(server, CancellationToken::new(), None, context, false);
    if with_agent {
        session.legs.insert(LegId::from("callee"), agent_leg());
    }
    let tap = gateway_tap_of(&session);
    (session, handle, tap)
}

/// The tap is created before any event flows: subscribe through the session's
/// own gateway reference.
fn gateway_tap_of(session: &SipSession) -> Tap {
    session
        .server
        .rwi_gateway
        .as_ref()
        .expect("fixture always carries a gateway")
        .read()
        .subscribe_events()
}

fn transfers(events: Vec<crate::rwi::RwiEvent>) -> Vec<serde_json::Value> {
    events
        .into_iter()
        .filter(|event| event.event_type == "call_transferred")
        .map(|event| event.payload)
        .collect()
}

/// E1: the transfer callback carries the release built from the transferor
/// leg's instance facts.
#[tokio::test]
async fn seat_release_rides_the_agent_transfer_callback() {
    let (session, mut events) = seat_session("seat-e1").await;
    let lifecycle = session
        .legs
        .get(&LegId::from("callee"))
        .unwrap()
        .lifecycle_id;
    session.emit_blind_transfer_app_event(&LegId::from("callee"), "toivr:39220", "route_point");

    let payload = transfers(drain(&mut events))
        .pop()
        .expect("transfer callback emitted");
    let release = payload
        .get("seat_transfer_release")
        .expect("agent-attributed app transfer carries the seat release");
    assert_eq!(release["root_session_id"], ROOT);
    assert_eq!(release["source_leg_id"], "callee");
    assert_eq!(release["source_leg_uid"], serde_json::json!(lifecycle));
    assert_eq!(release["source_agent_id"], "1001");
    assert_eq!(release["target_type"], "route_point");
    assert_eq!(release["target"], "toivr:39220");
    assert!(release["operation_id"].as_str().is_some_and(
        |id| uuid::Uuid::parse_str(id).is_ok(),
    ));
    assert!(
        release["committed_at"].as_str().is_some_and(
            |at| chrono::DateTime::parse_from_rfc3339(at).is_ok(),
        ),
        "committed_at is RFC 3339 with timezone: {release}",
    );
}

/// E2: the transferor leg's own BYE repeats the IDENTICAL object, keeping the
/// real hangup reason; the release is consumed exactly once.
#[tokio::test]
async fn transferors_bye_repeats_the_identical_release_exactly_once() {
    let (session, mut events) = seat_session("seat-e2").await;
    session.emit_blind_transfer_app_event(&LegId::from("callee"), "toivr:39220", "route_point");
    let released = transfers(drain(&mut events))
        .pop()
        .expect("transfer callback")
        .get("seat_transfer_release")
        .cloned()
        .expect("release on the callback");

    session.emit_rwi_leg_hangup(&LegId::from("callee"), Some("UasBye".into()));
    let hangups = drain_call_hangups(&mut events);
    assert_eq!(hangups.len(), 1, "one leg-scoped teardown: {hangups:?}");
    assert_eq!(hangups[0]["scope"], "leg");
    assert_eq!(hangups[0]["leg_id"], "callee");
    assert_eq!(hangups[0]["reason"], "UasBye", "real reason preserved");
    assert_eq!(hangups[0]["hangup_by"], "agent");
    assert_eq!(
        hangups[0].get("seat_transfer_release"),
        Some(&released),
        "E2 carries the same object as E1: {hangups:?}",
    );

    // Consumed once: any further leg teardown is plain.
    session.emit_rwi_leg_hangup(&LegId::from("caller"), Some("UacBye".into()));
    let hangups = drain_call_hangups(&mut events);
    assert_eq!(hangups.len(), 1);
    assert!(
        hangups[0].get("seat_transfer_release").is_none(),
        "the release is consumed by its own leg only: {hangups:?}",
    );
}

/// E3 + other legs: the session-scoped teardown and unrelated legs never
/// carry the release, and they do not consume it either.
#[tokio::test]
async fn release_spreads_to_no_session_event_or_other_leg() {
    let (session, mut events) = seat_session("seat-spread").await;
    session.emit_blind_transfer_app_event(&LegId::from("callee"), "queue:support", "queue");
    let released = transfers(drain(&mut events))
        .pop()
        .expect("transfer callback")
        .get("seat_transfer_release")
        .cloned()
        .expect("release on the callback");

    // Another leg's teardown: plain, and the stash survives.
    session.emit_rwi_leg_hangup(&LegId::from("caller"), Some("UacBye".into()));
    let hangups = drain_call_hangups(&mut events);
    assert!(hangups[0].get("seat_transfer_release").is_none());

    // The session-scoped teardown (scope=call): plain by contract.
    session.emit_typed_rwi_event(&crate::rwi::CallHangup {
        scope: crate::rwi::CallHangupScope::Call,
        leg_id: None,
        leg_role: None,
        call_id: session.context.session_id.clone(),
        reason: Some("caller".into()),
        hangup_by: Some("caller".into()),
        sip_status: None,
        duration_secs: Some(1),
    });
    let hangups = drain_call_hangups(&mut events);
    assert_eq!(hangups[0]["scope"], "call");
    assert!(
        hangups[0].get("seat_transfer_release").is_none(),
        "the whole-call hangup never carries a seat release: {hangups:?}",
    );

    // The transferor's own teardown still reports the release afterwards.
    session.emit_rwi_leg_hangup(&LegId::from("callee"), Some("UasBye".into()));
    let hangups = drain_call_hangups(&mut events);
    assert_eq!(hangups[0].get("seat_transfer_release"), Some(&released));
}

/// The customer hangs first: the teardown cascade reports the still-connected
/// agent leg (locally registered, not home-proxy routed) with the session's
/// real reason, wearing the same release; the whole-call event stays clean.
#[tokio::test]
async fn customer_first_hangup_cleanup_carries_the_release() {
    let (mut session, mut events) = seat_session("seat-cascade").await;
    session
        .legs
        .get_mut(&LegId::from("callee"))
        .unwrap()
        .remote_registered = false;
    session.emit_blind_transfer_app_event(&LegId::from("callee"), "toivr:39220", "route_point");
    let released = transfers(drain(&mut events))
        .pop()
        .expect("transfer callback")
        .get("seat_transfer_release")
        .cloned()
        .expect("release on the callback");

    session.cleanup().await;
    let hangups = drain_call_hangups(&mut events);
    let leg_event = hangups
        .iter()
        .find(|event| event["scope"] == "leg" && event["leg_id"] == "callee")
        .expect("cascade reports the established agent leg: {hangups:?}")
        .clone();
    assert_eq!(leg_event.get("seat_transfer_release"), Some(&released));
    let call_event = hangups
        .iter()
        .find(|event| event["scope"] == "call")
        .expect("session teardown present")
        .clone();
    assert!(call_event.get("seat_transfer_release").is_none());
}

/// An IVR / queue-initiated hand-off has no seat to release: no agent on the
/// transferor leg means a plain `call_transferred` and no stash.
#[tokio::test]
async fn non_agent_transferor_commits_no_release() {
    let (mut session, mut events) = seat_session("seat-nonagent").await;
    session.legs.get_mut(&LegId::from("callee")).unwrap().agent_id = None;
    session.emit_blind_transfer_app_event(&LegId::from("callee"), "toivr:39220", "route_point");

    let payload = transfers(drain(&mut events)).pop().expect("transfer emitted");
    assert!(
        payload.get("seat_transfer_release").is_none(),
        "no seat release without an agent: {payload:?}",
    );
    session.emit_rwi_leg_hangup(&LegId::from("callee"), Some("UasBye".into()));
    let hangups = drain_call_hangups(&mut events);
    assert!(hangups[0].get("seat_transfer_release").is_none());
}

/// A re-dialed leg in the same slot is a NEW instance (`lifecycle_id`): it
/// must not inherit the previous occupant's release.
#[tokio::test]
async fn re_dialed_leg_in_the_same_slot_inherits_no_release() {
    let (mut session, mut events) = seat_session("seat-redial").await;
    session.emit_blind_transfer_app_event(&LegId::from("callee"), "toivr:39220", "route_point");
    assert!(
        transfers(drain(&mut events))[0]
            .get("seat_transfer_release")
            .is_some()
    );

    let mut replacement = crate::call::domain::Leg::new(LegId::from("callee"));
    replacement.state = LegState::Connected;
    replacement.agent_id = Some("1002".into());
    let new_lifecycle = replacement.lifecycle_id;
    session.legs.insert(LegId::from("callee"), replacement);

    session.emit_rwi_leg_hangup(&LegId::from("callee"), Some("UasBye".into()));
    let hangups = drain_call_hangups(&mut events);
    assert!(
        hangups[0].get("seat_transfer_release").is_none(),
        "the rebuilt instance never wears a previous release: {hangups:?}",
    );
    // A fresh transfer for the new instance carries ITS identity.
    session.emit_blind_transfer_app_event(&LegId::from("callee"), "toivr:39220", "route_point");
    let payload = transfers(drain(&mut events)).pop().expect("transfer emitted");
    let release = payload.get("seat_transfer_release").expect("new commit");
    assert_eq!(release["source_leg_uid"], serde_json::json!(new_lifecycle));
    assert_eq!(release["source_agent_id"], "1002");
}

/// Cross-node API transfer: the dispatch node rides the committed release on
/// the cluster BYE that clears the agent leg; the leg-home child session
/// reports the SAME object on its hangup. Wrong root, wrong agent, or a
/// non-peer BYE keep the plain hangup (the real reason is never replaced by
/// a guess).
#[tokio::test]
async fn cluster_bye_carries_the_seat_release_to_the_leg_home_node() {
    use base64::Engine as _;
    use crate::call::{CallerPeerContext, DialDirection, TransactionCookie};
    use crate::proxy::tests::common::{create_transaction, create_test_request as req};
    use rsipstack::sip::{Header, Method};

    let release_for = |root: &str, agent: &str| crate::rwi::event::SeatTransferRelease {
        operation_id: uuid::Uuid::new_v4(),
        root_session_id: root.into(),
        source_leg_uid: uuid::Uuid::new_v4(),
        source_leg_id: "cluster-leg".into(),
        source_agent_id: agent.into(),
        target_type: "queue".into(),
        target: "queue:support".into(),
        committed_at: chrono::Utc::now(),
    };
    // The leg-home child session always adopts ROOT from the peer INVITE's
    // UUI (the peer seam accepts any custom root); only the RELEASE varies.
    for (peer, release_root, agent, expected) in [
        ("127.0.0.1", ROOT, "agent", true),
        ("127.0.0.1", "different-root", "agent", false),
        ("127.0.0.1", ROOT, "someone-else", false),
        ("192.0.2.10", ROOT, "agent", false),
    ] {
        let gateway = crate::rwi::gateway::RwiGateway::new();
        let mut events = gateway.subscribe_events();
        let (mut server, _) = create_test_server_with_rwi_gateway(
            Default::default(),
            Arc::new(parking_lot::RwLock::new(gateway)),
        )
        .await;
        Arc::get_mut(&mut server).unwrap().cluster_peer_ips = vec![peer.parse().unwrap()];
        let mut invite = req(Method::Invite, "agent", None, "example.test", None);
        invite.headers.push(Header::Other(
            crate::call::uui::UUI_HEADER_NAME.into(),
            crate::call::uui::build_uui_value(ROOT, None, None, None, Some("agent")),
        ));
        let (tx, _) = create_transaction(invite.clone()).await;
        let (states, mut rx) = mpsc::unbounded_channel();
        let dialog = server
            .dialog_layer
            .get_or_create_server_invite(&tx, states, None, None)
            .unwrap();
        let context = CallContext {
            session_id: "child".into(),
            dialplan: Arc::new(crate::call::Dialplan::new(
                "child".into(),
                invite,
                DialDirection::Inbound,
            )),
            cookie: TransactionCookie::default(),
            start_time: Instant::now(),
            original_caller: "sip:customer@example.test".into(),
            original_callee: "sip:agent@example.test".into(),
            max_forwards: 70,
            created_at: chrono::Utc::now().to_rfc3339(),
            metadata: None,
        };
        context
            .cookie
            .insert_extension(CallerPeerContext(format!("{peer}:5060")));
        let (mut session, _, _) = SipSession::new(
            server,
            CancellationToken::new(),
            None,
            context,
            dialog.clone(),
            false,
        );
        assert_eq!(session.meta.child_leg_role.as_deref(), Some("agent"));
        SipSession::set_pinned_agent_id(&session.extensions, "agent");
        let fact = release_for(release_root, agent);
        let body = serde_json::to_vec(&fact).unwrap();
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(body);
        let headers = vec![Header::Reason(rsipstack::sip::Reason::new(format!(
            "{};text=\"{encoded}\"",
            session::SEAT_RELEASE_REASON_PROTOCOL
        )))];
        let state = receive_transfer_bye_with_headers(dialog, &mut rx, headers).await;
        session.handle_dialog_state(state).await.unwrap();
        session.cleanup().await;
        let hangups = drain_call_hangups(&mut events);
        assert_eq!(hangups.len(), 1, "{peer} {release_root} {agent}");
        assert_eq!(hangups[0]["scope"], "leg");
        assert_eq!(hangups[0]["leg_role"], "agent");
        let carried = hangups[0].get("seat_transfer_release");
        assert_eq!(
            carried.is_some(),
            expected,
            "{peer} {release_root} {agent}: {hangups:?}",
        );
        if expected {
            assert_eq!(
                carried.unwrap()["operation_id"],
                serde_json::json!(fact.operation_id),
            );
            assert_eq!(carried.unwrap()["source_agent_id"], agent);
        }
    }
}

// ---------------------------------------------------------------------------
// Attended transfer (scenario 2): the confirmed pairing of M, Q and A.
// ---------------------------------------------------------------------------

fn transferor_dialog() -> rsipstack::dialog::DialogId {
    rsipstack::dialog::DialogId {
        call_id: "transferor".into(),
        local_tag: "local".into(),
        remote_tag: "remote".into(),
    }
}

/// One server hosting the main call and the consult sessions, so the
/// dialog→session registry pairs are real handles.
async fn attended_fixture() -> (SipServerRef, SipSession, SipSessionHandle, Tap) {
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let tap = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        Default::default(),
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let (session, handle, _) = session_on(server.clone(), "main-call", true).await;
    (server, session, handle, tap)
}

/// The standard shape: the REFER arrives on the main call's dialog and the
/// Replaces names a consult of this main. Acceptance confirms the pairing
/// (M, Q, A); the completion publishes it.
#[tokio::test]
async fn attended_refer_success_pairs_main_with_the_replaced_consult() {
    let (server, mut session, _handle, mut tap) = attended_fixture().await;
    let (_, consult_handle, _) = session_on(server.clone(), "consult-session", false).await;
    // The confirmed parent-child link `initialize_agent_consultation` records.
    mark_consult_parent(&session, "consult-session", "main-call");
    server
        .active_call_registry
        .register_dialog("consult-dialog".into(), consult_handle);

    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    session
        .freeze_attended_pairing(&transferor_dialog(), "consult-dialog")
        .await
        .expect("the live consult dialog confirms the pairing");
    session
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("consult-dialog"), 200)
        .await;

    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("successful attended REFER publishes the transfer");
    let pairing = payload
        .get("attended_transfer")
        .expect("confirmed completion carries the pairing");
    assert_eq!(pairing["main_session_id"], "main-call");
    assert_eq!(pairing["consult_session_id"], "consult-session");
    assert_eq!(pairing["source_agent_id"], "1001");
    assert!(pairing["operation_id"].as_str().is_some_and(
        |id| uuid::Uuid::parse_str(id).is_ok(),
    ));
    assert_eq!(payload["transfer_target_type"], "sip");
}

/// A non-2xx REFER outcome publishes no transfer at all — and therefore no
/// pairing (the original failure handling is untouched).
#[tokio::test]
async fn attended_refer_failure_carries_no_pairing() {
    let (_server, mut session, _handle, mut tap) = attended_fixture().await;
    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    session
        .finish_attended_refer(
            &transferor_dialog(),
            "sip:1002@example.test?Replaces=consult-dialog",
            486,
        )
        .await;
    assert!(
        transfers(drain(&mut tap)).is_empty(),
        "a failed REFER emits no transfer callback",
    );
}

/// Several consult rounds: the pairing points at the dialog the REFER actually
/// replaced (Q2), never at an earlier canceled round (Q1).
#[tokio::test]
async fn attended_pairing_points_at_the_replaced_round_only() {
    let (server, mut session, _handle, mut tap) = attended_fixture().await;
    let (_, q1, _) = session_on(server.clone(), "consult-q1-canceled", false).await;
    let (_, q2, _) = session_on(server.clone(), "consult-q2", false).await;
    // Only the REPLACED round (q2) is a confirmed consult of this main for
    // this REFER; q1's link is irrelevant either way.
    mark_consult_parent(&session, "consult-q2", "main-call");
    server
        .active_call_registry
        .register_dialog("dialog-q1".into(), q1);
    server
        .active_call_registry
        .register_dialog("dialog-q2".into(), q2);

    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    session
        .freeze_attended_pairing(&transferor_dialog(), "dialog-q2")
        .await
        .expect("the replaced round confirms the pairing");
    session
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("dialog-q2"), 200)
        .await;

    let payload = transfers(drain(&mut tap)).pop().expect("transfer emitted");
    let pairing = payload.get("attended_transfer").expect("pairing present");
    assert_eq!(pairing["consult_session_id"], "consult-q2");
}

/// A consult-side REFER (arriving on the consult session) keeps the roles
/// stable: main stays the replaced dialog's owner, consult stays Q.
#[tokio::test]
async fn consult_side_refer_keeps_roles_stable() {
    let (_server, mut consult, mut tap) = consult_side_fixture(Some("main-call")).await;
    consult
        .freeze_attended_pairing(&transferor_dialog(), "main-dialog")
        .await
        .expect("the live main dialog confirms the pairing");
    consult
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("main-dialog"), 200)
        .await;

    let payload = transfers(drain(&mut tap)).pop().expect("transfer emitted");
    let pairing = payload.get("attended_transfer").expect("pairing present");
    assert_eq!(pairing["main_session_id"], "main-call", "roles never swap");
    assert_eq!(pairing["consult_session_id"], "consult-session");
}

/// No Replaces, no pairing: the completion of a REFER that replaced nothing
/// keeps the plain `call_transferred`.
#[tokio::test]
async fn transfer_without_replaces_keeps_the_plain_callback() {
    let (_server, mut session, _handle, mut tap) = attended_fixture().await;
    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    session
        .finish_attended_refer(&transferor_dialog(), "sip:1002@example.test", 200)
        .await;
    let published = transfers(drain(&mut tap));
    assert_eq!(published.len(), 1, "exactly one plain transfer callback");
    assert!(
        published[0].get("attended_transfer").is_none(),
        "no Replaces — no pairing"
    );
}

/// Vendor review 2026-12-17 (P1) and 2026-12-18 2.4.1: a main-side attended
/// REFER whose Replaces names a dialog no node can resolve must NOT invent a
/// consult session id — not from the Call-ID's shape, not a generated one.
/// Parametrized over the Call-ID shapes the removed fallback told apart: a
/// hostname Call-ID (normalization fails) and a 32-hex Call-ID that really
/// normalizes (asserted first — the earlier 31-char sample never reached
/// that path), each with session-id inheritance enabled and disabled. The
/// confirmed success is published exactly once as a plain `call_transferred`
/// with its target / type / source intact.
#[tokio::test]
async fn review_unregistered_replaces_from_main_does_not_invent_a_consult_id() {
    use crate::call::session_id;
    // Process-wide settings: serialized under the crate-wide lock, and only
    // the inheritance switch is touched — everything else is put back the
    // way this test found it (other cases rely on the ambient mode).
    let _settings = session_id::settings_test_lock();
    let ambient = session_id::settings();
    let hex_call_id = "00aa11bb22cc33dd44ee55ff66778899";
    assert_eq!(
        session_id::normalize(hex_call_id).as_deref(),
        Some(hex_call_id),
        "the hex sample normalizes"
    );
    assert_eq!(
        session_id::normalize("0aa11bb22cc33dd44ee55ff66778899"),
        None,
        "the earlier 31-char sample does not normalize"
    );
    assert!(session_id::normalize("remote-consult@example.test").is_none());
    for inherit_callid in [true, false] {
        session_id::init_settings(
            ambient.length,
            ambient.header_mode,
            inherit_callid,
            ambient.source_header.clone(),
        );
        for replaces_call_id in ["remote-consult@example.test", hex_call_id] {
            let (server, mut session, _handle, mut tap) = attended_fixture().await;
            assert!(
                server
                    .active_call_registry
                    .get_handle_by_dialog(replaces_call_id)
                    .is_none(),
                "the replaced dialog must not be resolvable on this node"
            );
            session
                .pending_dynamic_dialogs
                .insert(transferor_dialog(), LegId::from("callee"));
            assert!(
                session
                    .freeze_attended_pairing(&transferor_dialog(), replaces_call_id)
                    .await
                    .is_none(),
                "inherit={inherit_callid} {replaces_call_id}: nothing confirms a pairing"
            );
            session
                .finish_attended_refer(&transferor_dialog(), &replaces_uri(replaces_call_id), 200)
                .await;
            let published = transfers(drain(&mut tap));
            assert_eq!(published.len(), 1, "exactly one transfer callback");
            let payload = &published[0];
            assert!(
                payload.get("attended_transfer").is_none(),
                "inherit={inherit_callid} {replaces_call_id}: no trusted mapping, but the callback advertised a consult session: {:?}",
                payload["attended_transfer"]
            );
            assert_eq!(payload["transfer_target"], "sip:1002@example.test");
            assert_eq!(payload["transfer_target_type"], "sip");
            assert_eq!(
                payload["transfer_source"]["agent_id"], "1001",
                "the plain transfer keeps its source"
            );
        }
    }
    session_id::init_settings(
        ambient.length,
        ambient.header_mode,
        ambient.inherit_callid,
        ambient.source_header,
    );
}

/// Emission-path coverage for the marked-consult side: the replaced main
/// dialog lives elsewhere and no shared row names it (unresolvable) — the
/// plain callback is kept and no pairing object is synthesized.
#[tokio::test]
async fn review_consult_side_unresolvable_main_keeps_plain_callback() {
    let (_server, mut consult, mut tap) = consult_side_fixture(Some("main-call")).await;
    assert!(
        consult
            .freeze_attended_pairing(&transferor_dialog(), "peer-main-dialog")
            .await
            .is_none()
    );
    consult
        .finish_attended_refer(
            &transferor_dialog(),
            &replaces_uri("peer-main-dialog"),
            200,
        )
        .await;
    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("the transfer itself is still published");
    assert!(
        payload.get("attended_transfer").is_none(),
        "an unresolvable main is never synthesized into the pairing: {:?}",
        payload["attended_transfer"]
    );
}

fn replaces_uri(dialog: &str) -> String {
    format!(
        "sip:1002@example.test?Replaces={}",
        urlencoding::encode(&format!("{dialog};to-tag=ct;from-tag=cf"))
    )
}

/// Record the confirmed parent-child link `initialize_agent_consultation`
/// leaves in the RWI meta of a marked consult session.
fn mark_consult_parent(session: &SipSession, session_id: &str, parent: &str) {
    let gw = session.server.rwi_gateway.as_ref().expect("fixture gateway");
    // The read guard must be dropped before the write: parking_lot is not
    // reentrant, and a guard alive across `write()` self-deadlocks.
    let meta = {
        let guard = gw.read();
        guard.meta_store.get_sync(session_id)
    };
    if let Some(mut meta) = meta {
        meta.consult_parent_session_id = Some(parent.to_string());
        gw.write().meta_store.insert(session_id.to_string(), meta);
    }
}

/// Give a session a logical root that differs from its physical id (a child
/// session: the RWI meta `session_id` is the logical root).
fn mark_logical_root(session: &SipSession, session_id: &str, logical_root: &str) {
    let gw = session.server.rwi_gateway.as_ref().expect("fixture gateway");
    let meta = {
        let guard = gw.read();
        guard.meta_store.get_sync(session_id)
    };
    if let Some(mut meta) = meta {
        meta.session_id = Some(logical_root.to_string());
        gw.write().meta_store.insert(session_id.to_string(), meta);
    }
}

/// A consult-side fixture: the REFER arrives on the consult session, which
/// records `parent` as its consult parent (`None` = an unmarked consult);
/// the main call `main-call` owns `main-dialog`.
async fn consult_side_fixture(parent: Option<&str>) -> (SipServerRef, SipSession, Tap) {
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let tap = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        Default::default(),
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let (mut consult, _handle, _) = session_on(server.clone(), "consult-session", true).await;
    let (_, main_handle, _) = session_on(server.clone(), "main-call", false).await;
    server
        .active_call_registry
        .register_dialog("main-dialog".into(), main_handle);
    consult.meta.consult_parent_session_id = parent.map(str::to_string);
    consult
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    (server, consult, tap)
}

/// A test server whose shared session registry is `registry`. The default
/// fixture registry is the no-op one — a single-node deployment, where
/// every shared lookup is a miss.
async fn server_with_registry(
    registry: crate::call::runtime::SessionRegistryRef,
) -> (SipServerRef, Tap) {
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let tap = gateway.subscribe_events();
    let (mut server, _) = create_test_server_with_rwi_gateway(
        Default::default(),
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    Arc::get_mut(&mut server)
        .expect("the fixture owns the server uniquely")
        .session_registry = registry;
    (server, tap)
}

fn peer_registry() -> crate::call::runtime::SessionRegistryRef {
    crate::call::runtime::MemorySessionRegistry::new(
        "node-a",
        Duration::from_secs(3600),
        Duration::from_secs(7200),
    )
}

/// A main-call session on `server`, ready to accept a REFER from its agent.
async fn transferor_on(server: SipServerRef) -> SipSession {
    let (mut session, _handle, _tap) = session_on(server, "main-call", true).await;
    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    session
}

/// Vendor review 2026-12-18 2.1 (main side): the relayed window. The
/// replaced consult dialog is retired between acceptance and the final
/// NOTIFY — the pairing confirmed at acceptance is what the completion
/// publishes, with the SAME ids.
#[tokio::test]
async fn review_frozen_pairing_survives_replaced_dialog_teardown() {
    let (server, mut session, _handle, mut tap) = attended_fixture().await;
    let (_, consult_handle, _) = session_on(server.clone(), "consult-session", false).await;
    mark_consult_parent(&session, "consult-session", "main-call");
    server
        .active_call_registry
        .register_dialog("consult-dialog".into(), consult_handle);
    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    session
        .freeze_attended_pairing(&transferor_dialog(), "consult-dialog")
        .await
        .expect("the live dialog confirms a pairing");

    // The relayed window: the replaced dialog is replaced and its registry
    // identity is retired BEFORE the final NOTIFY (the completion) runs.
    server
        .active_call_registry
        .unregister_dialog_identity(&rsipstack::dialog::DialogId {
            call_id: "consult-dialog".into(),
            local_tag: "ct".into(),
            remote_tag: "cf".into(),
        });
    server.active_call_registry.unregister_call_id("consult-dialog");
    assert!(
        server
            .active_call_registry
            .get_handle_by_dialog("consult-dialog")
            .is_none(),
        "the replaced dialog is gone"
    );
    session
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("consult-dialog"), 200)
        .await;

    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("the confirmed transfer is still published");
    let pairing = payload
        .get("attended_transfer")
        .expect("the pairing confirmed at acceptance is published");
    assert_eq!(pairing["main_session_id"], "main-call");
    assert_eq!(pairing["consult_session_id"], "consult-session");
    assert_eq!(pairing["source_agent_id"], "1001");
}

/// Vendor review 2026-12-18 2.1 (consult side): a REFER arriving on the
/// consult session confirms the SAME roles — the marked parent is the main,
/// the consulting session itself is Q — so the window is closed on this
/// side too.
#[tokio::test]
async fn review_consult_side_freeze_names_the_marked_parent_and_itself() {
    let (server, mut consult, mut tap) = consult_side_fixture(Some("main-call")).await;
    let frozen = consult
        .freeze_attended_pairing(&transferor_dialog(), "main-dialog")
        .await
        .expect("a consult-side REFER confirms the pairing while the main dialog is alive");
    assert_eq!(frozen.main_session_id, "main-call");
    assert_eq!(
        frozen.consult_session_id, "consult-session",
        "Q is the consulting session itself"
    );
    assert_eq!(frozen.source_agent_id, "1001");

    // The relayed window: the main dialog is retired before the final NOTIFY.
    server
        .active_call_registry
        .unregister_dialog_identity(&rsipstack::dialog::DialogId {
            call_id: "main-dialog".into(),
            local_tag: "ct".into(),
            remote_tag: "cf".into(),
        });
    server.active_call_registry.unregister_call_id("main-dialog");
    consult
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("main-dialog"), 200)
        .await;
    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("the confirmed transfer is still published");
    let pairing = payload
        .get("attended_transfer")
        .expect("the confirmed consult-side pairing is published");
    assert_eq!(pairing["main_session_id"], "main-call", "roles never swap");
    assert_eq!(pairing["consult_session_id"], "consult-session");
}

/// Vendor review 2026-12-18 2.1: the confirmed value belongs to ONE REFER.
/// Every acceptance starts clean, so a later REFER that confirms nothing
/// never publishes the earlier round's pairing.
#[tokio::test]
async fn review_stale_confirmation_from_an_earlier_refer_is_never_published() {
    let (server, mut session, _handle, mut tap) = attended_fixture().await;
    let (_, q1, _) = session_on(server.clone(), "consult-q1", false).await;
    server
        .active_call_registry
        .register_dialog("dialog-q1".into(), q1);
    mark_consult_parent(&session, "consult-q1", "main-call");
    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));

    // Round 1 confirms Q1, then the transfer fails.
    session
        .freeze_attended_pairing(&transferor_dialog(), "dialog-q1")
        .await
        .expect("the first round confirms Q1");
    session
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("dialog-q1"), 486)
        .await;
    assert!(
        transfers(drain(&mut tap)).is_empty(),
        "a failed REFER publishes nothing"
    );

    // Round 2 names round 1's dialog again, and nothing confirms it any more
    // (the consult is gone): the completion must not fall back to the value
    // round 1 left behind. The failed round never consumed it, and the
    // completion's own replaced-dialog check matches the dialog — only the
    // acceptance-time clean slate can tell these apart.
    server.active_call_registry.unregister_call_id("dialog-q1");
    assert!(
        server
            .active_call_registry
            .get_handle_by_dialog("dialog-q1")
            .is_none()
    );
    assert!(
        session
            .freeze_attended_pairing(&transferor_dialog(), "dialog-q1")
            .await
            .is_none()
    );
    session
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("dialog-q1"), 200)
        .await;
    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("the confirmed transfer is still published");
    assert!(
        payload.get("attended_transfer").is_none(),
        "a value that can no longer be confirmed is never published: {:?}",
        payload["attended_transfer"]
    );

    // Round 3 replaces a dialog this node cannot resolve: nothing is
    // confirmed, and the completion must not fall back to an earlier round.
    assert!(
        session
            .freeze_attended_pairing(&transferor_dialog(), "dialog-q2-remote")
            .await
            .is_none()
    );
    session
        .finish_attended_refer(
            &transferor_dialog(),
            &replaces_uri("dialog-q2-remote"),
            200,
        )
        .await;
    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("the confirmed transfer is still published");
    assert!(
        payload.get("attended_transfer").is_none(),
        "the earlier round must not be published as this transfer's pairing: {:?}",
        payload["attended_transfer"]
    );
}

/// The completion consumes a confirmed value only when it names the dialog
/// THIS REFER replaced — a completion that ran without an acceptance of its
/// own never inherits a value confirmed for another dialog.
#[tokio::test]
async fn review_completion_consumes_only_its_own_replaced_dialog() {
    let (server, mut session, _handle, mut tap) = attended_fixture().await;
    let (_, q1, _) = session_on(server.clone(), "consult-q1", false).await;
    server
        .active_call_registry
        .register_dialog("dialog-q1".into(), q1);
    mark_consult_parent(&session, "consult-q1", "main-call");
    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    session
        .freeze_attended_pairing(&transferor_dialog(), "dialog-q1")
        .await
        .expect("Q1 is confirmed");

    session
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("dialog-q9"), 200)
        .await;
    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("the transfer itself is still published");
    assert!(
        payload.get("attended_transfer").is_none(),
        "a value confirmed for another replaced dialog is never published: {:?}",
        payload["attended_transfer"]
    );
}

/// Vendor review 2026-12-18 2.1: the REAL acceptance path stores the
/// pairing. The REFER below is refused right after acceptance (its Replaces
/// names no dialog this node has in its dialog layer), which leaves the
/// stored value observable — the capture is pinned where production runs
/// it, not only through direct calls.
#[tokio::test]
async fn review_refer_acceptance_stores_the_pairing() {
    use crate::proxy::proxy_call::sip_session::refer::FrozenAttendedPairing;
    let (server, mut session, _handle, _tap) = attended_fixture().await;
    let (_, consult_handle, _) = session_on(server.clone(), "consult-session", false).await;
    mark_consult_parent(&session, "consult-session", "main-call");
    server
        .active_call_registry
        .register_dialog("consult-dialog".into(), consult_handle);
    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    assert!(
        session
            .extensions
            .read()
            .get::<FrozenAttendedPairing>()
            .is_none()
    );

    session
        .handle_refer_replaces(
            &transferor_dialog(),
            "consult-dialog;to-tag=ct;from-tag=cf",
            &replaces_uri("consult-dialog"),
            None,
        )
        .await
        .unwrap();

    let stored = session
        .extensions
        .read()
        .get::<FrozenAttendedPairing>()
        .cloned()
        .expect("acceptance captures the pairing before any later check");
    assert_eq!(stored.main_session_id, "main-call");
    assert_eq!(stored.consult_session_id, "consult-session");
    assert_eq!(stored.replaced_dialog, "consult-dialog");
}

/// Vendor review 2026-12-18 2.2 (consult-side repro): the consult session
/// records ANOTHER main as its parent while the Replaces names the dialog of
/// a different main — the recorded parent and the replaced dialog disagree,
/// so the plain callback is kept and no pairing is published.
#[tokio::test]
async fn review_consult_side_conflicting_parent_keeps_the_plain_callback() {
    let (_server, mut consult, mut tap) = consult_side_fixture(Some("other-main")).await;
    assert!(
        consult
            .freeze_attended_pairing(&transferor_dialog(), "main-dialog")
            .await
            .is_none(),
        "a replaced main that is not the recorded parent is a conflict"
    );
    consult
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("main-dialog"), 200)
        .await;
    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("the transfer itself is still published");
    assert!(
        payload.get("attended_transfer").is_none(),
        "a conflicting pairing is never published: {:?}",
        payload["attended_transfer"]
    );
}

/// Vendor review 2026-12-18 2.2 (main-side conflict): the replaced dialog
/// belongs to a consult of ANOTHER main.
#[tokio::test]
async fn review_main_side_conflicting_parent_freezes_nothing() {
    let (server, mut session, _handle, mut tap) = attended_fixture().await;
    let (_, other_handle, _) = session_on(server.clone(), "other-consult-session", false).await;
    server
        .active_call_registry
        .register_dialog("other-consult-dialog".into(), other_handle);
    mark_consult_parent(&session, "other-consult-session", "some-other-main");
    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    assert!(
        session
            .freeze_attended_pairing(&transferor_dialog(), "other-consult-dialog")
            .await
            .is_none(),
        "a dialog parented by another main is a conflict"
    );
    session
        .finish_attended_refer(
            &transferor_dialog(),
            &replaces_uri("other-consult-dialog"),
            200,
        )
        .await;
    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("the transfer itself is still published");
    assert!(
        payload.get("attended_transfer").is_none(),
        "a conflicting pairing is never published: {:?}",
        payload["attended_transfer"]
    );
}

/// Vendor review 2026-12-18 2.3: an UNMARKED consult-side REFER (the consult
/// INVITE carried no `leg=consult` intent) cannot prove its roles — the
/// replaced dialog belongs to an ordinary call with no consult parent — so
/// the plain callback is kept and a swapped M/Q pairing is never published.
#[tokio::test]
async fn review_unmarked_consult_side_refer_publishes_no_pairing() {
    let (_server, mut consult, mut tap) = consult_side_fixture(None).await;
    assert!(
        consult
            .freeze_attended_pairing(&transferor_dialog(), "main-dialog")
            .await
            .is_none(),
        "without a recorded parent the roles cannot be proven"
    );
    consult
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("main-dialog"), 200)
        .await;
    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("the transfer itself is still published");
    assert!(
        payload.get("attended_transfer").is_none(),
        "unprovable roles publish no pairing (never a swapped one): {:?}",
        payload["attended_transfer"]
    );
}

/// The main-side counterpart of 2.3: a replaced dialog this node resolves
/// but that is no recorded consult of ANY main (a third-party handset's
/// unmarked consult) is not a basis for a pairing either.
#[tokio::test]
async fn review_unmarked_replaced_dialog_publishes_no_pairing() {
    let (server, mut session, _handle, mut tap) = attended_fixture().await;
    let (_, consult_handle, _) = session_on(server.clone(), "consult-session", false).await;
    server
        .active_call_registry
        .register_dialog("consult-dialog".into(), consult_handle);
    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    assert!(
        session
            .freeze_attended_pairing(&transferor_dialog(), "consult-dialog")
            .await
            .is_none(),
        "an unmarked replaced dialog proves nothing"
    );
    session
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("consult-dialog"), 200)
        .await;
    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("the transfer itself is still published");
    assert!(
        payload.get("attended_transfer").is_none(),
        "no pairing without the recorded link: {:?}",
        payload["attended_transfer"]
    );
}

/// Vendor review 2026-12-18 2.2 (logical-root alignment): when the main is a
/// child session whose logical root differs from its physical id, both
/// sides name the LOGICAL root as the main — the value the consult side
/// recorded as its parent.
#[tokio::test]
async fn review_pairing_main_is_the_logical_root_on_both_sides() {
    // Main-side REFER arriving on the child session.
    let (server, mut session, _handle, mut tap) = attended_fixture().await;
    let (_, consult_handle, _) = session_on(server.clone(), "consult-session", false).await;
    mark_logical_root(&session, "main-call", "logical-root");
    mark_consult_parent(&session, "consult-session", "logical-root");
    server
        .active_call_registry
        .register_dialog("consult-dialog".into(), consult_handle);
    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    session
        .freeze_attended_pairing(&transferor_dialog(), "consult-dialog")
        .await
        .expect("a consult of this main's logical root is a confirmed pairing");
    session
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("consult-dialog"), 200)
        .await;
    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("the confirmed transfer is published");
    let pairing = payload
        .get("attended_transfer")
        .expect("the child session's consult pairs with its logical root");
    assert_eq!(
        pairing["main_session_id"], "logical-root",
        "main-side names the logical root, not the physical id"
    );
    assert_eq!(pairing["consult_session_id"], "consult-session");

    // Consult-side REFER: the replaced main dialog belongs to the child.
    let (_server, mut consult, mut tap) = consult_side_fixture(Some("logical-root")).await;
    mark_logical_root(&consult, "main-call", "logical-root");
    consult
        .freeze_attended_pairing(&transferor_dialog(), "main-dialog")
        .await
        .expect("the consult side confirms the same logical root");
    consult
        .finish_attended_refer(&transferor_dialog(), &replaces_uri("main-dialog"), 200)
        .await;
    let payload = transfers(drain(&mut tap))
        .pop()
        .expect("the confirmed transfer is published");
    let pairing = payload
        .get("attended_transfer")
        .expect("the consult side resolves the same logical root");
    assert_eq!(
        pairing["main_session_id"], "logical-root",
        "consult-side names the logical root"
    );
    assert_eq!(pairing["consult_session_id"], "consult-session");
}

/// Cross-node, main side (acceptance item 5): the consult is homed on a peer
/// node. The consult link its node published — keyed off the dialog, naming
/// the consult session and the main it consults on — is all this node needs
/// to confirm the pairing with ONE read. The dialog here has no plain alias
/// (its Call-ID is its session's id): the link is what makes the pairing
/// possible, not the dialog's shape.
#[tokio::test]
async fn review_cross_node_consult_alias_confirms_the_pairing() {
    use crate::call::runtime::{SessionInfo, SessionRegistry};
    let registry = peer_registry();
    registry
        .register(
            &SessionInfo::dialog_alias(
                SessionInfo::consult_link_key("remote-consult-dialog"),
                "remote-consult-session",
                "node-b",
            )
            .with_consult_parent("main-call"),
        )
        .await
        .unwrap();
    assert!(
        registry
            .lookup_checked("remote-consult-dialog")
            .await
            .unwrap()
            .is_none(),
        "the dialog has no plain alias in the shared registry"
    );
    let (server, _tap) = server_with_registry(registry).await;
    let mut session = transferor_on(server.clone()).await;
    let mut tap = gateway_tap_of(&session);
    assert!(
        server
            .active_call_registry
            .get_handle_by_dialog("remote-consult-dialog")
            .is_none(),
        "the consult dialog is not homed here"
    );

    let frozen = session
        .freeze_attended_pairing(&transferor_dialog(), "remote-consult-dialog")
        .await
        .expect("the shared alias confirms the cross-node pairing");
    assert_eq!(frozen.main_session_id, "main-call");
    assert_eq!(frozen.consult_session_id, "remote-consult-session");
    session
        .finish_attended_refer(
            &transferor_dialog(),
            &replaces_uri("remote-consult-dialog"),
            200,
        )
        .await;
    let pairing = transfers(drain(&mut tap))
        .pop()
        .expect("the confirmed transfer is published")
        .get("attended_transfer")
        .cloned()
        .expect("the cross-node pairing rides the callback");
    assert_eq!(pairing["main_session_id"], "main-call");
    assert_eq!(pairing["consult_session_id"], "remote-consult-session");
    assert_eq!(pairing["source_agent_id"], "1001");
}

/// Cross-node, consult side (acceptance item 5): the REFER arrives on the
/// consult session and the replaced dialog belongs to the main on a peer
/// node. The shared alias names the main's session id, which must equal the
/// parent the consult recorded.
#[tokio::test]
async fn review_cross_node_main_alias_confirms_the_consult_side_pairing() {
    use crate::call::runtime::{SessionInfo, SessionRegistry};
    let registry = peer_registry();
    registry
        .register(&SessionInfo::dialog_alias(
            "remote-main-dialog",
            "remote-main-session",
            "node-a",
        ))
        .await
        .unwrap();
    let (server, _tap) = server_with_registry(registry).await;
    let (mut consult, _handle, _tap) = session_on(server.clone(), "consult-session", true).await;
    consult
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));

    consult.meta.consult_parent_session_id = Some("remote-main-session".into());
    let frozen = consult
        .freeze_attended_pairing(&transferor_dialog(), "remote-main-dialog")
        .await
        .expect("the shared alias confirms the cross-node consult-side pairing");
    assert_eq!(frozen.main_session_id, "remote-main-session");
    assert_eq!(frozen.consult_session_id, "consult-session");

    // The recorded parent decides: a consult of ANOTHER main does not pair
    // with this dialog's main.
    consult.meta.consult_parent_session_id = Some("some-other-main".into());
    assert!(
        consult
            .freeze_attended_pairing(&transferor_dialog(), "remote-main-dialog")
            .await
            .is_none(),
        "a conflicting recorded parent is a conflict across nodes too"
    );
}

/// Cross-node answer matrix (main side): every shared-registry outcome other
/// than a link carrying THIS main as the consult parent confirms nothing —
/// another main's consult, a dialog that resolves but publishes no link (an
/// unmarked consult, or an older peer), no row, and a registry outage.
#[tokio::test]
async fn review_cross_node_lookup_without_a_matching_parent_confirms_nothing() {
    use crate::call::runtime::{SessionInfo, SessionRegistry};
    for (label, row) in [
        (
            "parented by another main",
            Some(
                SessionInfo::dialog_alias(
                    SessionInfo::consult_link_key("remote-dialog"),
                    "remote-consult",
                    "node-b",
                )
                .with_consult_parent("some-other-main"),
            ),
        ),
        (
            "a resolvable dialog with no consult link",
            Some(SessionInfo::dialog_alias(
                "remote-dialog",
                "remote-consult",
                "node-b",
            )),
        ),
        ("no row at all", None),
    ] {
        let registry = peer_registry();
        if let Some(row) = row {
            registry.register(&row).await.unwrap();
        }
        let (server, _tap) = server_with_registry(registry).await;
        let mut session = transferor_on(server).await;
        assert!(
            session
                .freeze_attended_pairing(&transferor_dialog(), "remote-dialog")
                .await
                .is_none(),
            "{label}"
        );
    }
    let (server, _tap) = server_with_registry(Arc::new(FailingRegistry {
        stalled: false,
    }))
    .await;
    let mut session = transferor_on(server).await;
    assert!(
        session
            .freeze_attended_pairing(&transferor_dialog(), "remote-dialog")
            .await
            .is_none(),
        "a registry outage confirms nothing (never a guess)"
    );
}

/// Cross-node answer matrix, the slow answer: a shared-registry read that
/// never returns is abandoned at the budget — the REFER is not held hostage
/// by a stalled database, and the outcome stays fail-closed.
#[tokio::test(start_paused = true)]
async fn review_stalled_shared_lookup_gives_up_at_the_budget() {
    let (server, _tap) = server_with_registry(Arc::new(FailingRegistry { stalled: true })).await;
    let mut session = transferor_on(server).await;
    let started = tokio::time::Instant::now();
    assert!(
        session
            .freeze_attended_pairing(&transferor_dialog(), "remote-dialog")
            .await
            .is_none()
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed >= SipSession::SHARED_REGISTRY_LOOKUP_BUDGET
            && elapsed < SipSession::SHARED_REGISTRY_LOOKUP_BUDGET + Duration::from_secs(1),
        "abandoned at the budget, not before and not much later: {elapsed:?}"
    );
}

/// A shared registry that cannot help: `Err` on every checked lookup
/// (`stalled = false`, a database outage) or an answer that never comes
/// (`stalled = true`).
struct FailingRegistry {
    stalled: bool,
}

#[async_trait::async_trait]
impl crate::call::runtime::SessionRegistry for FailingRegistry {
    async fn register(
        &self,
        _info: &crate::call::runtime::SessionInfo,
    ) -> Result<(), crate::call::runtime::RegistryError> {
        Ok(())
    }

    async fn unregister(
        &self,
        _info: &crate::call::runtime::SessionInfo,
    ) -> Result<(), crate::call::runtime::RegistryError> {
        Ok(())
    }

    async fn heartbeat_node(
        &self,
        _node_id: &str,
        _live_call_ids: &[String],
    ) -> Result<(), crate::call::runtime::RegistryError> {
        Ok(())
    }

    async fn lookup_owner(&self, _call_id: &str) -> Option<String> {
        None
    }

    async fn lookup(&self, _call_id: &str) -> Option<crate::call::runtime::SessionInfo> {
        None
    }

    async fn lookup_checked(
        &self,
        _call_id: &str,
    ) -> Result<Option<crate::call::runtime::SessionInfo>, crate::call::runtime::RegistryError> {
        if self.stalled {
            std::future::pending::<()>().await;
        }
        Err(crate::call::runtime::RegistryError::Unavailable(
            "registry down".into(),
        ))
    }
}

/// A handset-dialed, marked consult landing on this node: agent 1001 dialed
/// an external number declaring the `leg=consult` intent.
async fn marked_consult_session(server: SipServerRef, session_id: &str) -> SipSession {
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "1001",
        None,
        "example.test",
        None,
    );
    let cookie = crate::call::TransactionCookie::default();
    cookie.set_user(crate::call::SipUser {
        username: "1001".into(),
        ..Default::default()
    });
    cookie.insert_extension(crate::call::cookie::AuthenticatedSipUser);
    let context = CallContext {
        session_id: session_id.into(),
        dialplan: Arc::new(crate::call::Dialplan::new(
            session_id.into(),
            request,
            crate::call::DialDirection::Outbound,
        )),
        cookie,
        start_time: Instant::now(),
        original_caller: "sip:1001@example.test".into(),
        original_callee: "sip:13800000000@example.test".into(),
        max_forwards: 70,
        created_at: chrono::Utc::now().to_rfc3339(),
        metadata: None,
    };
    let (mut session, _handle, _commands) =
        SipSession::new_uac(server, CancellationToken::new(), None, context, false);
    session.meta.dial_leg_role = Some("consult".into());
    session
}

/// Cross-node marking (acceptance item 5, the producing side): a MARKED
/// consult whose main call is homed on a peer node is still a consultation —
/// the cluster-shared presence names the main, and the shared registry
/// confirms it is live. The consult then publishes its parent with its
/// dialog alias, which is what the accepting node reads. The standing rule
/// holds for everything else: a parent no node owns any more, or an unmarked
/// dial, is no consultation.
#[tokio::test]
async fn review_marked_consult_of_a_peer_homed_main_records_and_publishes_its_parent() {
    use crate::call::app::agent_registry::{AgentRegistry, MemoryRegistry, PresenceState};
    use crate::call::runtime::{SessionInfo, SessionRegistry};
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let (mut server, _) = create_test_server_with_rwi_gateway(
        Default::default(),
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let agents = Arc::new(MemoryRegistry::new());
    for (agent_id, name, uri) in [
        ("agent-a", "A", "sip:1001@example.test"),
        ("agent-b", "B", "sip:1002@rustpbx.com"),
    ] {
        agents
            .register(agent_id.into(), name.into(), uri.into(), vec![], 2)
            .await
            .unwrap();
    }
    let registry = peer_registry();
    {
        let inner = Arc::get_mut(&mut server).expect("the fixture owns the server uniquely");
        inner.agent_registry = Some(agents.clone());
        inner.session_registry = registry.clone();
    }
    let remote_main = SessionInfo::new("remote-main", "node-a");
    registry.register(&remote_main).await.unwrap();
    agents
        .update_presence(
            "agent-a",
            PresenceState::Busy {
                call_id: Some("remote-main".into()),
            },
        )
        .await
        .unwrap();

    let mut consult = marked_consult_session(server.clone(), "consult-on-peer-main").await;
    consult.initialize_agent_consultation().await;
    assert_eq!(
        consult.meta.consult_parent_session_id.as_deref(),
        Some("remote-main"),
        "a peer-homed main is still the consult's parent"
    );

    // The same consult publishes its link next to the dialog's plain alias:
    // the alias stays what it always was, the link carries the parent.
    let parent = consult.meta.consult_parent_session_id.clone();
    consult.register_dialog_owner("agent-dialog", parent.clone()).await;
    let plain = registry
        .lookup_checked("agent-dialog")
        .await
        .unwrap()
        .expect("the dialog alias is published");
    assert_eq!(plain.consult_parent(), None, "the plain alias carries no parent");
    let link_key = crate::call::runtime::SessionInfo::consult_link_key("agent-dialog");
    let link = registry
        .lookup_checked(&link_key)
        .await
        .unwrap()
        .expect("the consult link is published");
    assert_eq!(link.canonical_session_id(), "consult-on-peer-main");
    assert_eq!(link.consult_parent(), Some("remote-main"));

    // A dialog whose Call-ID IS the session's id has no plain alias — and
    // still carries its link.
    consult
        .register_dialog_owner("consult-on-peer-main", parent)
        .await;
    assert!(
        registry
            .lookup_checked("consult-on-peer-main")
            .await
            .unwrap()
            .is_none(),
        "no plain alias for the session's own id"
    );
    let link = registry
        .lookup_checked(&SessionInfo::consult_link_key("consult-on-peer-main"))
        .await
        .unwrap()
        .expect("the link is keyed off the dialog, alias or not");
    assert_eq!(link.consult_parent(), Some("remote-main"));

    // A dialog Call-ID too long for the key column publishes no link rather
    // than a failed write.
    let long_dialog = "d".repeat(crate::call::runtime::SessionInfo::CALL_ID_MAX_LEN);
    consult
        .register_dialog_owner(&long_dialog, Some("remote-main".into()))
        .await;
    assert!(
        registry.lookup_checked(&long_dialog).await.unwrap().is_some(),
        "the plain alias fits the column exactly"
    );
    assert!(
        registry
            .lookup_checked(&SessionInfo::consult_link_key(&long_dialog))
            .await
            .unwrap()
            .is_none(),
        "no link when the prefixed key would not fit"
    );

    // A parent no node owns any more is no consultation.
    registry.unregister(&remote_main).await.unwrap();
    let mut orphan = marked_consult_session(server.clone(), "consult-after-main-ended").await;
    orphan.initialize_agent_consultation().await;
    assert_eq!(
        orphan.meta.consult_parent_session_id, None,
        "a main that ended is not a consultation"
    );

    // An unmarked dial keeps the standing rule even while the parent is live
    // elsewhere. It dials another AGENT, so the only thing holding it back
    // is the missing `leg=consult` intent — not the "unmarked dials must
    // target an agent" rule, which an agent target satisfies.
    registry.register(&remote_main).await.unwrap();
    let mut unmarked = marked_consult_session(server.clone(), "unmarked-dial").await;
    unmarked.meta.dial_leg_role = None;
    unmarked.context.original_callee = "sip:1002@rustpbx.com".into();
    unmarked.initialize_agent_consultation().await;
    assert_eq!(
        unmarked.meta.consult_parent_session_id, None,
        "an unmarked dial is no consultation, whoever it dials"
    );
    assert!(
        unmarked.meta.root_session_id.is_none(),
        "and it borrows no consultation root: the standing rule leaves it untouched"
    );
}

/// The producing side on a single-node deployment (the no-op registry): the
/// standing rule is unchanged — a parent without a local handle is no
/// consultation, marked or not.
#[tokio::test]
async fn review_marked_consult_without_a_local_main_stays_unmarked_on_a_single_node() {
    use crate::call::app::agent_registry::{AgentRegistry, MemoryRegistry, PresenceState};
    let (mut server, _) = create_test_server_with_rwi_gateway(
        Default::default(),
        Arc::new(parking_lot::RwLock::new(crate::rwi::gateway::RwiGateway::new())),
    )
    .await;
    let agents = Arc::new(MemoryRegistry::new());
    agents
        .register(
            "agent-a".into(),
            "A".into(),
            "sip:1001@example.test".into(),
            vec![],
            2,
        )
        .await
        .unwrap();
    Arc::get_mut(&mut server)
        .expect("the fixture owns the server uniquely")
        .agent_registry = Some(agents.clone());
    agents
        .update_presence(
            "agent-a",
            PresenceState::Busy {
                call_id: Some("main-not-here".into()),
            },
        )
        .await
        .unwrap();
    let mut consult = marked_consult_session(server, "consult-without-main").await;
    consult.initialize_agent_consultation().await;
    assert_eq!(consult.meta.consult_parent_session_id, None);
}

/// The consuming side against the DATABASE-backed registry — the cluster's
/// production backend — not only the memory one: the same one-read
/// confirmation holds for a row a peer node wrote.
#[tokio::test(flavor = "multi_thread")]
async fn review_cross_node_consult_alias_confirms_the_pairing_on_the_db_registry() {
    use crate::call::runtime::{DbSessionRegistry, SessionInfo, SessionRegistry};
    let temp_db = tempfile::NamedTempFile::new().expect("temp db file");
    let db = crate::models::create_db(
        &format!("sqlite://{}", temp_db.path().display()),
        None,
    )
    .await
    .expect("test database");
    let registry: crate::call::runtime::SessionRegistryRef = DbSessionRegistry::new(
        db,
        Duration::from_secs(3600),
        Duration::from_secs(7200),
    );
    registry
        .register(
            &SessionInfo::dialog_alias(
                SessionInfo::consult_link_key("remote-consult-dialog"),
                "remote-consult-session",
                "node-b",
            )
            .with_consult_parent("main-call"),
        )
        .await
        .unwrap();
    let (server, _tap) = server_with_registry(registry).await;
    let mut session = transferor_on(server.clone()).await;
    let mut tap = gateway_tap_of(&session);

    let frozen = session
        .freeze_attended_pairing(&transferor_dialog(), "remote-consult-dialog")
        .await
        .expect("the shared database row confirms the cross-node pairing");
    assert_eq!(frozen.main_session_id, "main-call");
    assert_eq!(frozen.consult_session_id, "remote-consult-session");
    session
        .finish_attended_refer(
            &transferor_dialog(),
            &replaces_uri("remote-consult-dialog"),
            200,
        )
        .await;
    let pairing = transfers(drain(&mut tap))
        .pop()
        .expect("the confirmed transfer is published")
        .get("attended_transfer")
        .cloned()
        .expect("the cross-node pairing rides the callback");
    assert_eq!(pairing["main_session_id"], "main-call");
    assert_eq!(pairing["consult_session_id"], "remote-consult-session");
}

fn consultation_origins(events: Vec<crate::rwi::RwiEvent>) -> Vec<serde_json::Value> {
    events
        .into_iter()
        .filter(|event| event.event_type == "call_consultation_origin")
        .map(|event| event.payload)
        .collect()
}

fn caller_agent_leg() -> crate::call::domain::Leg {
    let mut leg = crate::call::domain::Leg::new(LegId::from("caller"));
    leg.state = LegState::Connected;
    leg.agent_id = Some("alice".into());
    leg
}

/// The consult side on the relayed path: the Replaces takeover ends the
/// consultation with a local hangup outside any transfer room — and that is
/// where the consult reports its release BY the transfer (reason `refer`,
/// `hangup_by=transfer`), exactly once. Nothing else may trigger it: a
/// session that is not a verified external consultation, an ordinary hangup,
/// or a consultation inside a transfer room (the room reports that one
/// itself when the transferor's leg detaches).
#[tokio::test]
async fn review_consult_ended_by_the_replaces_takeover_reports_its_release() {
    use crate::call::domain::HangupCommand;
    use crate::callrecord::CallRecordHangupReason;
    use crate::proxy::proxy_call::session_hooks::VerifiedConsultationParent;
    let takeover = || {
        HangupCommand::local(
            "replaced_by_replaces",
            Some(CallRecordHangupReason::BySystem),
            Some(200),
        )
    };

    // The relayed takeover: the consultation ends outside any room.
    let (_server, mut consult, mut tap) = consult_side_fixture(Some("main-call")).await;
    let caller = LegId::from("caller");
    consult.legs.insert(caller.clone(), caller_agent_leg());
    consult.extensions.write().insert(VerifiedConsultationParent {
        binding_session_id: "main-call".into(),
        root_session_id: "main-call".into(),
    });
    consult.handle_hangup(&takeover()).await;
    let released = consultation_origins(drain(&mut tap));
    assert_eq!(released.len(), 1, "the consult reports its release exactly once");
    let event = &released[0];
    assert_eq!(event["consultation_stage"], "released");
    assert_eq!(event["consult_parent_session_id"], "main-call");
    assert_eq!(event["consult_session_id"], "consult-session");
    assert_eq!(event["agent_id"], "alice");
    assert_eq!(event["reason"], "refer");
    assert_eq!(event["hangup_by"], "transfer");

    // Not a verified external consultation: nothing to report.
    let (_server, mut consult, mut tap) = consult_side_fixture(Some("main-call")).await;
    consult.legs.insert(caller.clone(), caller_agent_leg());
    consult.handle_hangup(&takeover()).await;
    assert!(
        consultation_origins(drain(&mut tap)).is_empty(),
        "no consultation link — no release report"
    );

    // An ordinary hangup of a consultation is no transfer.
    let (_server, mut consult, mut tap) = consult_side_fixture(Some("main-call")).await;
    consult.legs.insert(caller.clone(), caller_agent_leg());
    consult.extensions.write().insert(VerifiedConsultationParent {
        binding_session_id: "main-call".into(),
        root_session_id: "main-call".into(),
    });
    consult
        .handle_hangup(&HangupCommand::local("rwitest", None, None))
        .await;
    assert!(
        consultation_origins(drain(&mut tap)).is_empty(),
        "an ordinary hangup is no release by transfer"
    );

    // Inside a transfer room the room reports the release itself.
    let (_server, mut consult, mut tap) = consult_side_fixture(Some("main-call")).await;
    consult.legs.insert(caller.clone(), caller_agent_leg());
    consult.extensions.write().insert(VerifiedConsultationParent {
        binding_session_id: "main-call".into(),
        root_session_id: "main-call".into(),
    });
    consult.conference = Some(ConferenceAttachment {
        leg_id: LegId::from("callee"),
        conference_id: "transfer-room".into(),
        pre_transfer_state: Some(LegState::Connected),
    });
    consult.handle_hangup(&takeover()).await;
    assert!(
        consultation_origins(drain(&mut tap)).is_empty(),
        "the room reports it when the transferor's leg detaches — never twice"
    );
}
