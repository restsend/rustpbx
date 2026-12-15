//! Drain-time idle-connection eviction over a real WS transport.
//!
//! The harness mounts the production upgrade helper (`ws::sip_ws_upgrade`)
//! on a real axum listener, so the tests exercise the drain gate, the
//! per-connection tokens and the real `SipServerInner` drain registry.

use super::test_helpers::standard_test_users;
use super::test_ws_call_recovery::{connect_ws, receive, Ws};
use crate::config::{LocatorConfig, ProxyConfig};
use crate::proxy::registrar::RegistrarModule;
use crate::proxy::server::{SipServerBuilder, SipServerInner};
use crate::proxy::user::MemoryUserBackend;
use futures::{SinkExt, StreamExt};
use rsipstack::sip::prelude::HeadersExt;
use rsipstack::sip::SipMessage;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

type WsStream = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

/// Build a registrar-only SIP server plus a real axum WS listener mounted
/// on the PRODUCTION upgrade helper (drain gate + per-connection token +
/// the inner drain registry). Returns the inner, the WS port, the SIP port
/// and the server cancel token.
async fn harness(modules: &[&str]) -> (Arc<SipServerInner>, u16, u16, CancellationToken) {
    let port = portpicker::pick_unused_port().unwrap();
    let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_port = ws_listener.local_addr().unwrap().port();
    let registration_db = tempfile::tempdir().unwrap();
    let config = Arc::new(ProxyConfig {
        locator: LocatorConfig::Memory,
        addr: "127.0.0.1".into(),
        udp_port: Some(port),
        ws_port: None,
        modules: Some(modules.iter().map(|m| m.to_string()).collect()),
        ensure_user: Some(false),
        media_proxy: crate::config::MediaProxyMode::All,
        ..Default::default()
    });
    // Same builder shape as the call-flow harnesses: the call module needs
    // the data context (dialplan/user routing) and a CDR sender, or it
    // silently ignores INVITEs and the server falls back to 501.
    use sea_orm_migration::{MigrationTrait, SchemaManager};
    let shared_database = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    crate::models::cluster_session::Migration
        .up(&SchemaManager::new(&shared_database))
        .await
        .unwrap();
    let data_context = Arc::new(
        crate::proxy::data::ProxyDataContext::new(config.clone(), None, None)
            .await
            .unwrap(),
    );
    let (cdrs, sender) = super::cdr_capture::CdrCapture::new();
    std::mem::forget(cdrs);
    let users = MemoryUserBackend::new(None);
    for user in standard_test_users() {
        users.create_user(user).await.unwrap();
    }
    let cancel = CancellationToken::new();
    let mut builder = SipServerBuilder::new(config.clone())
        .with_database_connection(shared_database.clone())
        .with_data_context(data_context.clone())
        .with_user_backend(Box::new(users))
        .with_cancel_token(cancel.clone())
        .with_callrecord_sender(Some(sender));
    for &name in modules {
        builder = match name {
            "registrar" => builder.register_module("registrar", RegistrarModule::create),
            "call" => builder.register_module("call", crate::proxy::call::CallModule::create),
            other => panic!("unknown module in harness: {other}"),
        };
    }
    let server = Arc::new(builder.build().await.unwrap());
    let _ = registration_db.keep();
    let inner = server.get_inner();

    let ws_cancel = cancel.clone();
    let endpoint = inner.endpoint.inner.clone();
    let drain = inner.drain_conns.clone();
    let ws_router = axum::Router::new().route(
        "/",
        axum::routing::get(
            async move |client: crate::handler::middleware::clientaddr::ClientAddr,
                        upgrade: axum::extract::WebSocketUpgrade| {
                crate::proxy::ws::sip_ws_upgrade(
                    ws_cancel.clone(),
                    Some(drain.clone()),
                    endpoint.clone(),
                    client,
                    upgrade,
                )
                .await
            },
        ),
    );
    // SIP transaction serve loop.
    tokio::spawn({
        let cancel = cancel.clone();
        async move {
            let serve = server.serve();
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = serve => {}
            }
        }
    });
    // HTTP/WS accept loop (axum has no cancel hook; the runtime reaps it).
    tokio::spawn(async move {
        let _ = axum::serve(
            ws_listener,
            ws_router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    (inner, ws_port, port, cancel)
}

async fn send_register_cseq(ws: &mut Ws, sip_port: u16, call_id: &str, user: &str, cseq: u32) {
    let body = "";
    let frame = format!(
        "REGISTER sip:127.0.0.1:{sip_port} SIP/2.0\r\n\
         Via: SIP/2.0/WS 127.0.0.1:9999;branch=z9hG4bK-drain-{call_id}-{cseq}\r\n\
         From: <sip:{user}@127.0.0.1>;tag=drain-{call_id}\r\n\
         To: <sip:{user}@127.0.0.1>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: {cseq} REGISTER\r\n\
         Contact: <sip:{user}@127.0.0.1:9999;transport=ws>\r\n\
         Max-Forwards: 70\r\n\
         Expires: 60\r\n\
         Content-Length: {}\r\n\r\n",
        body.len()
    );
    ws.send(Message::Text(frame.into())).await.unwrap();
}

async fn send_register(ws: &mut Ws, sip_port: u16, call_id: &str, user: &str) {
    send_register_cseq(ws, sip_port, call_id, user, 1).await;
}

/// Register and wait for the server's answer, retrying while the serve
/// loop is still coming up (fresh harness races its first transaction).
async fn register_until_reply(
    ws: &mut Ws,
    sip_port: u16,
    call_id: &str,
    user: &str,
) -> SipMessage {
    for cseq in 1..=10u32 {
        send_register_cseq(ws, sip_port, call_id, user, cseq).await;
        if let Ok(reply) = tokio::time::timeout(Duration::from_millis(500), receive(ws)).await {
            return reply;
        }
    }
    panic!("server never answered a REGISTER on {call_id}");
}

/// Wait until `cond` is true, polling every 20ms up to `secs`.
async fn wait_until(cond: impl Fn() -> bool, secs: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while !cond() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition did not become true within {secs}s"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Whether the WS stream closes within `secs`: buffered frames are
/// drained (a connection that just served a request has a response in
/// flight), and an abrupt peer close surfaces as `ResetWithoutClosing
/// Handshake` / `None`.
async fn closed_within(ws: &mut Ws, secs: u64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        match tokio::time::timeout(left, ws.next()).await {
            Err(_) => return false,
            Ok(None) => return true,
            Ok(Some(Err(_))) => return true,
            Ok(Some(Ok(Message::Close(_)))) => return true,
            Ok(Some(Ok(_))) => continue,
        }
    }
}

async fn try_connect_ws(port: u16) -> Result<WsStream, tokio_tungstenite::tungstenite::Error> {
    let mut request = format!("ws://127.0.0.1:{port}/")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "sip".parse().unwrap());
    tokio_tungstenite::connect_async(request).await.map(|r| r.0)
}

async fn send_invite(ws: &mut Ws, sip_port: u16, call_id: &str, from: &str, to: &str) {
    let sdp = format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 20000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n"
    );
    let frame = format!(
        "INVITE sip:{to}@127.0.0.1:{sip_port} SIP/2.0\r\n\
         Via: SIP/2.0/WS 127.0.0.1:9999;branch=z9hG4bK-drain-{call_id}\r\n\
         From: <sip:{from}@127.0.0.1>;tag=drain-{call_id}\r\n\
         To: <sip:{to}@127.0.0.1>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Contact: <sip:{from}@127.0.0.1:9999;transport=ws>\r\n\
         Max-Forwards: 70\r\n\
         Content-Type: application/sdp\r\n\
         Content-Length: {}\r\n\r\n{sdp}",
        sdp.len()
    );
    ws.send(Message::Text(frame.into())).await.unwrap();
}

/// Eviction must close exactly the evicted connection's socket; the other
/// connection keeps being served. The sniffed Call-ID attribution (read
/// loop AND write loop) must protect a connection while its Call-ID counts
/// as live. Only INVITE-dialog frames are attributed, so each connection's
/// INVITE names it; the registrar-only harness answers the INVITE without
/// a call module.
#[tokio::test]
async fn eviction_closes_its_socket_and_leaves_the_other_served() {
    // Hold the drain-state lock even though this test never flips the
    // flag: the sibling test DOES flip it (process-global), and the flip
    // must not land inside this test's SIP flows.
    let _drain_lock = crate::shutdown::drain_state_lock();
    crate::shutdown::reset_for_tests();
    let (inner, ws_port, sip_port, cancel) = harness(&["registrar"]).await;
    let _guard = cancel.drop_guard();
    let mut a = connect_ws(ws_port, false).await;
    let mut b = connect_ws(ws_port, false).await;

    let pre_a = register_until_reply(&mut a, sip_port, "drain-reg-a", "alice").await;
    assert!(matches!(pre_a, SipMessage::Response(_)));
    let pre_b = register_until_reply(&mut b, sip_port, "drain-reg-b", "bob").await;
    assert!(matches!(pre_b, SipMessage::Response(_)));

    // Both handlers registered their close handles.
    wait_until(|| inner.drain_conns.tracked_conns() == 2, 5).await;
    // Dialog traffic is what gets attributed. A REGISTER refresh is not:
    // it never names a live dialog, and attributing it let keepalive
    // churn push silent live calls out of the bounded owner table
    // (review 2026-12-14 #3).
    send_invite(&mut a, sip_port, "drain-invite-a", "alice", "bob").await;
    send_invite(&mut b, sip_port, "drain-invite-b", "bob", "alice").await;
    wait_until(|| inner.drain_conns.owner_of("drain-invite-a").is_some(), 5).await;
    wait_until(|| inner.drain_conns.owner_of("drain-invite-b").is_some(), 5).await;
    assert_eq!(
        inner.drain_conns.owner_of("drain-reg-a"),
        None,
        "a REGISTER refresh must not be attributed"
    );
    let id_a = inner.drain_conns.owner_of("drain-invite-a").unwrap();
    let id_b = inner.drain_conns.owner_of("drain-invite-b").unwrap();

    // Attribution protects a connection while its Call-ID counts as live —
    // a synthetic live set here (the dialog layer drives the real one).
    let live: HashSet<String> = ["drain-invite-a".to_string()].into_iter().collect();
    assert!(
        !inner.drain_conns.evict_one(id_a, &live, false),
        "a connection carrying live work must not be evicted"
    );
    assert!(
        !closed_within(&mut a, 1).await,
        "a connection carrying live work must stay open"
    );

    // Without the live set, the same connection is idle and gets closed.
    assert!(
        inner.drain_conns.evict_one(id_a, &HashSet::new(), false),
        "an idle connection is evictable"
    );
    assert!(
        closed_within(&mut a, 5).await,
        "eviction must actually close the evicted socket"
    );

    // The other connection is untouched and still served.
    send_register(&mut b, sip_port, "drain-reg-b-2", "bob").await;
    let reply = tokio::time::timeout(Duration::from_secs(5), receive(&mut b))
        .await
        .expect("connection B must keep being served after A was evicted");
    let code = match reply {
        SipMessage::Response(resp) => u16::from(resp.status_code),
        other => panic!("expected a SIP response, got {other:?}"),
    };
    assert!(
        (200..=699).contains(&code),
        "a SIP answer (ok or challenge) must arrive, got {code}"
    );

    // And B becomes evictable once nothing keeps it busy.
    wait_until(|| inner.drain_conns.tracked_conns() == 1, 5).await;
    let id_b2 = inner.drain_conns.owner_of("drain-reg-b-2").unwrap_or(id_b);
    assert!(inner.drain_conns.evict_one(id_b2, &HashSet::new(), false));
    assert!(
        closed_within(&mut b, 5).await,
        "after its call ends, the connection is evicted too"
    );
}

/// A draining node refuses NEW WS upgrades but keeps serving established
/// connections — REGISTER passes the drain matrix (that is what keeps the
/// restsend-family client from recycling a socket that carries a call).
///
/// The draining window here is process-global: while it is open, parallel
/// tests' out-of-dialog requests (incl. INVITEs) are rejected 503. Keep
/// the window tight (both drain-phase assertions run concurrently) — a
/// rare full-suite failure with a 503/500 on an out-of-dialog request
/// should first be checked against this test's window timestamps.
#[tokio::test]
async fn draining_node_refuses_new_upgrades_and_keeps_serving_established() {
    // One acquisition covers the whole body (parking_lot::Mutex is not
    // reentrant): the process-global draining flip must stay serialized
    // against the sibling test's SIP flows.
    let _drain_lock = crate::shutdown::drain_state_lock();
    crate::shutdown::reset_for_tests();
    let (inner, ws_port, sip_port, cancel) = harness(&["registrar"]).await;
    let _server_guard = cancel.drop_guard();
    let mut established = connect_ws(ws_port, false).await;
    let pre = register_until_reply(&mut established, sip_port, "drain-pre-reg", "alice").await;
    assert!(matches!(pre, SipMessage::Response(_)));

    crate::shutdown::initiate();

    // Drain-phase assertions run CONCURRENTLY to keep the global window
    // tight: (a) new upgrades refused with 503, (b) the established
    // connection keeps being served (REGISTER passes the matrix).
    let refused = tokio::time::timeout(Duration::from_secs(5), try_connect_ws(ws_port));
    let served = tokio::time::timeout(Duration::from_secs(5), async {
        send_register(&mut established, sip_port, "drain-mid-reg", "alice").await;
        receive(&mut established).await
    });
    let (refused, mid) = tokio::join!(refused, served);
    match refused.expect("connect attempt must resolve quickly") {
        Ok(_) => panic!("a draining node must refuse new WS upgrades"),
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), 503, "drain refusal must be a 503");
        }
        Err(other) => panic!("expected an HTTP 503 refusal, got {other:?}"),
    }
    let mid = mid.expect("established connection must keep being served while draining");
    assert!(matches!(mid, SipMessage::Response(_)));
    assert_eq!(inner.drain_conns.tracked_conns(), 1);

    crate::shutdown::reset_for_tests();
}

/// WRITE-time attribution: when the server dispatches an INVITE to a WSS
/// agent, the agent's connection must already be busy the moment the
/// ringing frame lands on it — before the agent sends anything back. The
/// agent's first response would attribute the Call-ID anyway; asserting
/// AT frame arrival is what pins the write-loop sniff (removing it leaves
/// the whole ring-until-first-response window unprotected).
#[tokio::test]
async fn dispatch_invite_marks_the_agents_connection_busy_on_write() {
    // Hold the drain-state lock: the sibling upgrade test flips the
    // process-global draining flag, and an INVITE landing in that window
    // is rejected 503 (correct drain behavior — fatal for THIS test's
    // dispatch flow).
    let _drain_lock = crate::shutdown::drain_state_lock();
    crate::shutdown::reset_for_tests();
    let (inner, ws_port, sip_port, cancel) = harness(&["registrar", "call"]).await;
    let _guard = cancel.drop_guard();
    let mut alice = connect_ws(ws_port, false).await;
    let mut bob = connect_ws(ws_port, false).await;

    let pre_a = register_until_reply(&mut alice, sip_port, "drain-call-a", "alice").await;
    assert!(matches!(pre_a, SipMessage::Response(_)));
    let pre_b = register_until_reply(&mut bob, sip_port, "drain-call-b", "bob").await;
    assert!(matches!(pre_b, SipMessage::Response(_)));
    // Only INVITE-dialog frames are attributed, so a REGISTER no longer
    // names bob's connection. Name alice's instead with an INVITE of her
    // own to a user that is not registered (answered locally, never
    // dispatched to bob); bob's is the other tracked connection.
    send_invite(&mut alice, sip_port, "drain-marker", "alice", "nobody").await;
    wait_until(|| inner.drain_conns.owner_of("drain-marker").is_some(), 5).await;
    let alice_conn = inner.drain_conns.owner_of("drain-marker").unwrap();
    let bob_conn = inner
        .drain_conns
        .evict_candidates(&HashSet::new(), 10)
        .into_iter()
        .find(|conn| *conn != alice_conn)
        .expect("bob's connection is the other tracked one");

    // Alice places the call; the server dispatches to bob over HIS socket.
    send_invite(&mut alice, sip_port, "drain-invite", "alice", "bob").await;
    let frame = tokio::time::timeout(Duration::from_secs(5), receive(&mut bob))
        .await
        .expect("the INVITE must be dispatched to bob's WS connection");
    let invite_call_id = match frame {
        SipMessage::Request(req) => {
            assert_eq!(req.method, rsipstack::sip::Method::Invite);
            req.call_id_header()
                .expect("INVITE carries a Call-ID")
                .value()
                .to_string()
        }
        other => panic!("expected the INVITE request, got {other:?}"),
    };

    // Bob has sent NOTHING but REGISTERs since he connected (none of them
    // attributed): only the write loop can have attributed the dispatched
    // INVITE.
    assert_ne!(invite_call_id, "drain-call-b");
    assert_ne!(invite_call_id, "drain-marker");
    assert_eq!(
        inner.drain_conns.owner_of(&invite_call_id),
        Some(bob_conn),
        "the dispatched INVITE must mark bob's connection busy at write time"
    );

    // Payoff: the ringing leg's connection is not evictable.
    let live: HashSet<String> = [invite_call_id].into_iter().collect();
    assert!(
        !inner.drain_conns.evict_one(bob_conn, &live, false),
        "a connection with a ringing dispatched leg must not be evicted"
    );
}

// ── Loop-level ports of main's tests/rolling_handover anchors (the
// upstream regression tests for this feature, re-driven against the 0.5.1
// implementation): the queue gate and the call-id-attribution
// keep-and-evict, exercised through the REAL eviction loop. ─────────────

/// A server INVITE transaction + real dialog-layer dialog with an
/// RFC 7118 domain Contact — exactly what a WSS UA puts in Contact
/// (JsSIP: `seucvg5hr4h2.invalid;transport=WS`), the shape that broke
/// main's contact-matching busy set.
fn domain_contact_invite_dialog(
    inner: &SipServerInner,
    call_id: &str,
) -> anyhow::Result<()> {
    use rsipstack::dialog::dialog_layer::DialogLayer;
    use rsipstack::sip::headers::typed::CSeq;
    use rsipstack::sip::headers::{CallId, Contact, Via};
    use rsipstack::sip::typed::{From, To};
    use rsipstack::sip::uri::Param;
    use rsipstack::sip::Method;
    use rsipstack::transaction::key::{TransactionKey, TransactionRole};
    use rsipstack::transaction::transaction::Transaction;

    let via = Via::new("SIP/2.0/WS seucvg5hr4h2.invalid:80;branch=z9hG4bK-domain-test");
    let from = From {
        display_name: None,
        uri: "sip:wssbot2@127.0.0.1;transport=WS".parse().unwrap(),
        params: vec![Param::Tag(rsipstack::sip::param::Tag::new("ua-tag"))],
    };
    let to = To {
        display_name: None,
        uri: "sip:52001@pbx.test.example-inc.com".parse().unwrap(),
        params: vec![],
    };
    let request = rsipstack::sip::Request {
        method: Method::Invite,
        uri: "sip:52001@pbx.test.example-inc.com".parse().unwrap(),
        version: rsipstack::sip::Version::V2,
        headers: vec![
            from.into(),
            to.into(),
            via.into(),
            CallId::new(call_id).into(),
            CSeq { seq: 1u32, method: Method::Invite }.into(),
            Contact::new("sip:agent@seucvg5hr4h2.invalid;transport=WS").into(),
        ]
        .into(),
        body: vec![],
    };
    let key = TransactionKey::from_request(&request, TransactionRole::Server)?;
    let tx = Transaction::new_server(
        key,
        request,
        inner.endpoint.inner.clone(),
        None,
    );
    let (state_sender, _states) = tokio::sync::mpsc::unbounded_channel();
    let domain_contact = "sip:agent@seucvg5hr4h2.invalid;transport=WS".parse().unwrap();
    inner
        .dialog_layer
        .get_or_create_server_invite(&tx, state_sender, None, Some(domain_contact))?;
    Ok(())
}

/// A real subscription dialog (the long-lived presence / line-state
/// SUBSCRIBE shape — Event: dialog, Expires: 600).
fn subscription_dialog(inner: &SipServerInner, call_id: &str) -> anyhow::Result<()> {
    use rsipstack::dialog::dialog_layer::DialogLayer;
    use rsipstack::sip::headers::typed::CSeq;
    use rsipstack::sip::headers::{CallId, Contact, Event, Via};
    use rsipstack::sip::typed::{From, To};
    use rsipstack::sip::uri::Param;
    use rsipstack::sip::Method;
    use rsipstack::transaction::key::{TransactionKey, TransactionRole};
    use rsipstack::transaction::transaction::Transaction;

    let request = rsipstack::sip::Request {
        method: Method::Subscribe,
        uri: "sip:52001@pbx.test.example-inc.com".parse().unwrap(),
        version: rsipstack::sip::Version::V2,
        headers: vec![
            Via::new("SIP/2.0/WS seucvg5hr4h2.invalid:80;branch=z9hG4bK-sub-test").into(),
            From {
                display_name: None,
                uri: "sip:wssbot2@127.0.0.1;transport=WS".parse().unwrap(),
                params: vec![Param::Tag(rsipstack::sip::param::Tag::new("ua-tag"))],
            }
            .into(),
            To {
                display_name: None,
                uri: "sip:52001@pbx.test.example-inc.com".parse().unwrap(),
                params: vec![],
            }
            .into(),
            CallId::new(call_id).into(),
            CSeq { seq: 1u32, method: Method::Subscribe }.into(),
            Contact::new("sip:agent@seucvg5hr4h2.invalid;transport=WS").into(),
            Event::new("dialog").into(),
            rsipstack::sip::headers::Expires::new("600").into(),
        ]
        .into(),
        body: vec![],
    };
    let key = TransactionKey::from_request(&request, TransactionRole::Server)?;
    let tx = Transaction::new_server(key, request, inner.endpoint.inner.clone(), None);
    let (state_sender, _states) = tokio::sync::mpsc::unbounded_channel();
    inner
        .dialog_layer
        .get_or_create_server_subscription(&tx, state_sender, None, None)?;
    Ok(())
}

/// PORT of main `eviction_loop_gates_on_queue_waiters`: while callers wait
/// in a queue, the eviction loop must keep every agent connection alive;
/// once the queue drains, the next rounds evict them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eviction_loop_gates_on_queue_waiters() {
    use crate::proxy::active_call_registry::ActiveCallContextMeta;

    let _drain_lock = crate::shutdown::drain_state_lock();
    crate::shutdown::reset_for_tests();
    let (inner, _ws_port, _sip_port, cancel) = harness(&["registrar"]).await;
    let loop_token = cancel.child_token();
    let _guard = cancel.drop_guard();

    // Two agent connections — the registered tokens are exactly what ws.rs
    // registers; eviction = the token being cancelled.
    let tok1 = CancellationToken::new();
    let tok2 = CancellationToken::new();
    inner.drain_conns.register(tok1.clone());
    inner.drain_conns.register(tok2.clone());

    // A queued caller: context_meta with a queue_id — the same marker the
    // queue app stamps (core queues AND cc skill-group queues).
    inner.active_call_registry.set_context_meta(
        "q-call-gate".to_string(),
        ActiveCallContextMeta {
            queue_id: Some("support".into()),
            ..Default::default()
        },
    );

    crate::shutdown::start_idle_eviction(inner.clone(), loop_token);

    // Gate held: rounds fire while the queue has waiters — no evictions.
    tokio::time::sleep(Duration::from_millis(5500)).await;
    assert!(
        !tok1.is_cancelled() && !tok2.is_cancelled(),
        "queue waiters must keep agent connections alive"
    );

    // Queue drained: the registry removes the context (same as the queue
    // app's teardown) and the next rounds evict both.
    inner.active_call_registry.remove("q-call-gate");
    tokio::time::sleep(Duration::from_millis(6500)).await;
    assert!(
        tok1.is_cancelled() && tok2.is_cancelled(),
        "agents must be evicted once the queue drained"
    );
}

/// PORT of main `eviction_uses_callid_owner_attribution_keep_and_evict`
/// (the final form after the domain-Contact and callid-owner fixes): a
/// REAL dialog-layer dialog with a domain Contact rides connection 1
/// (attributed by frame sniffing); connection 2 is idle. The loop must
/// KEEP 1 and EVICT 2 — neither skipping the whole round (which pinned
/// idle agents: field 2026-12-10 lc2enl4en) nor evicting the caller
/// (xwork 2026-12-09).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eviction_loop_uses_callid_attribution_keep_and_evict() {
    let _drain_lock = crate::shutdown::drain_state_lock();
    crate::shutdown::reset_for_tests();
    let (inner, _ws_port, _sip_port, cancel) = harness(&["registrar"]).await;
    let loop_token = cancel.child_token();
    let _guard = cancel.drop_guard();

    // A live dialog whose Contact host is a DOMAIN.
    domain_contact_invite_dialog(&inner, "domaincontacttest")
        .expect("build the domain-contact dialog");

    // a1 carries the live dialog (ws.rs sniffs its wire Call-ID into the
    // owners table); a2 is idle.
    let tok1 = CancellationToken::new();
    let id1 = inner.drain_conns.register(tok1.clone());
    inner.drain_conns.note_call("domaincontacttest", id1);
    let tok2 = CancellationToken::new();
    inner.drain_conns.register(tok2.clone());

    crate::shutdown::start_idle_eviction(inner.clone(), loop_token);

    // Several rounds: the dialog-carrying connection is KEPT (the
    // attribution says it owns a live dialog even though its Contact is a
    // domain), the idle one is EVICTED.
    tokio::time::sleep(Duration::from_millis(6500)).await;
    assert!(
        !tok1.is_cancelled(),
        "a connection carrying a live dialog must NOT be evicted"
    );
    assert!(
        tok2.is_cancelled(),
        "an idle connection must be evicted so the agent re-homes"
    );
}

/// A SUBSCRIBE-only connection must NOT be pinned: the drain predicate
/// waits on INVITE dialogs only, so a long-lived presence / line-state
/// subscription does not protect its connection — the client re-subscribes
/// wherever it reconnects. (main's busy set counted every dialog type,
/// which pinned subscribed agents to the draining node for the whole
/// process lifetime.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eviction_loop_evicts_a_connection_with_only_a_subscription_dialog() {
    let _drain_lock = crate::shutdown::drain_state_lock();
    crate::shutdown::reset_for_tests();
    let (inner, _ws_port, _sip_port, cancel) = harness(&["registrar"]).await;
    let loop_token = cancel.child_token();
    let _guard = cancel.drop_guard();

    subscription_dialog(&inner, "sub-dialog-test")
        .expect("build the subscription dialog");
    let tok1 = CancellationToken::new();
    let id1 = inner.drain_conns.register(tok1.clone());
    inner.drain_conns.note_call("sub-dialog-test", id1);

    // The live set the loop consumes must NOT contain the subscription.
    let live = crate::proxy::drain::live_invite_call_ids(&inner.dialog_layer);
    assert!(
        !live.contains(&"sub-dialog-test".to_string()),
        "non-INVITE dialogs must not enter the live set, got {live:?}"
    );

    crate::shutdown::start_idle_eviction(inner.clone(), loop_token);
    tokio::time::sleep(Duration::from_millis(6500)).await;
    assert!(
        tok1.is_cancelled(),
        "a subscription-only connection must be evicted — non-INVITE dialogs do not pin it"
    );
}
