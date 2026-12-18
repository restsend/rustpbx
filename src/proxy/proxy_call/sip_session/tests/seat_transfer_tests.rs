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
/// Replaces names the consult dialog. The pairing names M and Q with the
/// departing agent.
#[tokio::test]
async fn attended_refer_success_pairs_main_with_the_replaced_consult() {
    let (server, mut session, _handle, mut tap) = attended_fixture().await;
    let (_, consult_handle, _) = session_on(server.clone(), "consult-session", false).await;
    server
        .active_call_registry
        .register_dialog("consult-dialog".into(), consult_handle);

    session
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    session
        .finish_attended_refer(
            &transferor_dialog(),
            "sip:1002@example.test?Replaces=consult-dialog%3Bto-tag%3Dct%3Bfrom-tag%3Dcf",
            200,
        )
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
        .finish_attended_refer(
            &transferor_dialog(),
            "sip:1002@example.test?Replaces=dialog-q2",
            200,
        )
        .await;

    let payload = transfers(drain(&mut tap)).pop().expect("transfer emitted");
    let pairing = payload.get("attended_transfer").expect("pairing present");
    assert_eq!(pairing["consult_session_id"], "consult-q2");
}

/// A consult-side REFER (arriving on the consult session) keeps the roles
/// stable: main stays the replaced dialog's owner, consult stays Q.
#[tokio::test]
async fn consult_side_refer_keeps_roles_stable() {
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let mut tap = gateway.subscribe_events();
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
    consult.meta.consult_parent_session_id = Some("main-call".into());

    consult
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    consult
        .finish_attended_refer(
            &transferor_dialog(),
            "sip:1002@example.test?Replaces=main-dialog",
            200,
        )
        .await;

    let payload = transfers(drain(&mut tap)).pop().expect("transfer emitted");
    let pairing = payload.get("attended_transfer").expect("pairing present");
    assert_eq!(pairing["main_session_id"], "main-call", "roles never swap");
    assert_eq!(pairing["consult_session_id"], "consult-session");
}

/// No pairing without a Replaces (plain SIP blind transfer shapes) and no
/// pairing when the consult-side REFER's replaced dialog is unresolvable:
/// the plain `call_transferred` is kept, never a synthesized success.
#[tokio::test]
async fn unpairable_transfers_keep_the_plain_callback() {
    let (server, mut session, _handle, _tap) = attended_fixture().await;
    let source = session.transfer_source_snapshot(&LegId::from("callee")).await;
    assert!(
        session
            .build_attended_transfer("sip:1002@example.test", &source)
            .is_none(),
        "no Replaces — no pairing",
    );
    // Consult-side REFER whose replaced dialog lives elsewhere: unresolvable.
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let _tap = gateway.subscribe_events();
    let (server2, _) = create_test_server_with_rwi_gateway(
        Default::default(),
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let (mut consult, _, _) = session_on(server2, "consult-session", true).await;
    consult.meta.consult_parent_session_id = Some("main-call".into());
    let source = consult.transfer_source_snapshot(&LegId::from("callee")).await;
    assert!(
        consult
            .build_attended_transfer("sip:1002@example.test?Replaces=peer-dialog", &source)
            .is_none(),
        "an unresolvable pairing is never synthesized",
    );
}

/// Vendor review 2026-12-17 (P1): a main-side attended REFER whose Replaces
/// names a dialog this node cannot resolve (a cross-node consult, or one
/// already cleaned up) must NOT invent a consult session id — not from the
/// Call-ID's shape, not a generated one. The confirmed success is still
/// published as a plain `call_transferred` without `attended_transfer`.
/// Parametrized over the acceptance matrix's Call-ID shapes: a hostname
/// Call-ID (normalization fails → a generated id before the fix) and a hex
/// Call-ID (normalizes → a format-derived id before the fix; with session-id
/// inheritance disabled it is a generated id — same defect, same assertion).
#[tokio::test]
async fn review_unregistered_replaces_from_main_does_not_invent_a_consult_id() {
    for replaces_call_id in [
        "remote-consult@example.test",
        "0aa11bb22cc33dd44ee55ff66778899",
    ] {
        let (server, mut session, _handle, mut tap) = attended_fixture().await;
        assert!(
            server
                .active_call_registry
                .get_handle_by_dialog(replaces_call_id)
                .is_none(),
            "the replaced dialog must not be resolvable on this node",
        );
        session
            .pending_dynamic_dialogs
            .insert(transferor_dialog(), LegId::from("callee"));
        let replaces = format!(
            "{};to-tag=ct;from-tag=cf",
            replaces_call_id
        );
        let refer_to = format!(
            "sip:1002@example.test?Replaces={}",
            urlencoding::encode(&replaces)
        );
        session
            .finish_attended_refer(&transferor_dialog(), &refer_to, 200)
            .await;
        let payload = transfers(drain(&mut tap))
            .pop()
            .expect("the confirmed transfer is still published");
        assert!(
            payload.get("attended_transfer").is_none(),
            "no trusted mapping, but the callback advertised a consult session: {:?}",
            payload["attended_transfer"]
        );
    }
}

/// Emission-path coverage for the marked-consult side: the replaced main
/// dialog lives elsewhere (unresolvable) — the plain callback is kept and
/// no pairing object is synthesized.
#[tokio::test]
async fn review_consult_side_unresolvable_main_keeps_plain_callback() {
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let mut tap = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        Default::default(),
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let (mut consult, _handle, _) = session_on(server, "consult-session", true).await;
    consult.meta.consult_parent_session_id = Some("main-call".into());
    consult
        .pending_dynamic_dialogs
        .insert(transferor_dialog(), LegId::from("callee"));
    consult
        .finish_attended_refer(
            &transferor_dialog(),
            "sip:1002@example.test?Replaces=peer-main-dialog",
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
