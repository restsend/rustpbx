use super::*;
use crate::{
    call::TransactionCookie,
    config::ProxyConfig,
    proxy::{
        ProxyAction, ProxyModule,
        call::CallModule,
        locator::LocatorEvent,
        presence::PresenceModule,
        tests::common::{
            create_test_request, create_test_server, create_test_server_with_config,
            create_transaction,
        },
    },
};
use rsipstack::{
    sip::{Header, Method, Request, SipMessage, ToTypedHeader, Transport},
    transport::{SipAddr, udp::UdpConnection},
};
use std::{net::SocketAddr, sync::Arc};
use tokio::{net::UdpSocket, task::JoinHandle, time::timeout};
use tokio_util::sync::CancellationToken;

const FROM: &str = "\"Alice's desk\" <sip:caller@rustpbx.com>;tag=original-tag;x-device=desk";
const CONTENT_TYPE: &str = "application/octet-stream; name=message";

fn request(body: &[u8], content_type: &str) -> Request {
    let mut request = create_test_request(Method::Message, "alice", None, "rustpbx.com", None);
    request.headers.unique_push(Header::From(FROM.into()));
    request
        .headers
        .unique_push(Header::ContentType(content_type.into()));
    request.body = body.to_vec();
    request
}

async fn enabled(options: MessageStoreConfig) -> (SipServerRef, Arc<ProxyConfig>) {
    create_test_server_with_config(ProxyConfig {
        message_store: Some(MessageStoreConfig {
            enabled: true,
            ..options
        }),
        ..Default::default()
    })
    .await
}

async fn submit(server: &SipServerRef, config: &Arc<ProxyConfig>, request: Request) -> StatusCode {
    let (mut transaction, _) = create_transaction(request).await;
    let call = CallModule::new(config.clone(), server.clone());
    let action = call
        .on_transaction_begin(
            CancellationToken::new(),
            &mut transaction,
            TransactionCookie::default(),
        )
        .await
        .unwrap();
    assert!(matches!(action, ProxyAction::Abort));
    transaction.last_response.take().unwrap().status_code
}

fn recipient() -> Recipient {
    Recipient::from_uri(&request(&[], CONTENT_TYPE).uri).unwrap()
}

fn store(server: &SipServerRef) -> &MessageStore {
    server.message_store.as_ref().unwrap()
}

async fn pending(server: &SipServerRef) -> Vec<Model> {
    store(server).pending_for(&recipient()).await.unwrap()
}

#[tokio::test]
async fn disabled_preserves_legacy_ok_for_unregistered_user() {
    let (server, config) = create_test_server().await;
    assert_eq!(
        submit(&server, &config, request(b"hello", CONTENT_TYPE)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn enqueues_offline_message_with_original_headers_and_body() {
    let (server, config) = enabled(MessageStoreConfig::default()).await;
    let body = b"hello\0\xff";
    let original = request(body, CONTENT_TYPE);
    assert_eq!(
        submit(&server, &config, original.clone()).await,
        StatusCode::Accepted
    );
    let rows = pending(&server).await;
    let [row] = rows.as_slice() else {
        panic!("expected one stored MESSAGE")
    };
    assert_eq!(row.to_user, "alice");
    assert_eq!(row.to_domain, "rustpbx.com");
    assert_eq!(row.to_uri, original.uri.to_string());
    assert_eq!(row.from_uri, FROM);
    assert_eq!(row.content_type.as_deref(), Some(CONTENT_TYPE));
    assert_eq!(row.body, body);
    assert_eq!(row.instance_id, crate::utils::instance_id());
    assert_eq!(row.expires_at - row.received_at, 2_592_000_000);
    assert_eq!(row.attempts, 0);
    assert!(row.last_attempt_at.is_none());
}

#[tokio::test]
async fn oversized_offline_message_returns_413() {
    let (server, config) = enabled(MessageStoreConfig {
        max_body_bytes: 3,
        ..Default::default()
    })
    .await;
    assert_eq!(
        submit(&server, &config, request(b"four", CONTENT_TYPE)).await,
        StatusCode::RequestEntityTooLarge
    );
    assert_eq!(store(&server).count_for(&recipient()).await.unwrap(), 0);
}

#[tokio::test]
async fn cap_evicts_the_oldest_and_keeps_the_newest() {
    let (server, config) = enabled(MessageStoreConfig {
        max_messages_per_user: 2,
        ..Default::default()
    })
    .await;
    for body in [b"one".as_slice(), b"two", b"three"] {
        assert_eq!(
            submit(&server, &config, request(body, CONTENT_TYPE)).await,
            StatusCode::Accepted
        );
    }
    let rows = pending(&server).await;
    assert_eq!(
        rows.iter()
            .map(|row| row.body.as_slice())
            .collect::<Vec<_>>(),
        [b"two".as_slice(), b"three"]
    );
    assert_eq!(store(&server).count_for(&recipient()).await.unwrap(), 2);
}

#[tokio::test]
async fn control_and_nonlocal_messages_never_enter_the_queue() {
    let (server, config) = enabled(MessageStoreConfig::default()).await;
    for content_type in [
        crate::call::sip::ADMIN_CMD_RELAY_CT,
        crate::call::sip::CALL_LEG_EVENT_CT,
    ] {
        assert_eq!(
            submit(&server, &config, request(b"control", content_type)).await,
            StatusCode::Forbidden
        );
    }
    let variant = format!(
        "{}; charset=utf-8",
        crate::call::sip::CALL_LEG_EVENT_CT.to_ascii_uppercase()
    );
    assert_eq!(
        submit(&server, &config, request(b"control", &variant)).await,
        StatusCode::OK
    );
    for target in [
        "sip:alice@external.example",
        "sip:unknown@rustpbx.com",
        "sip:bob@rustpbx.com",
    ] {
        let mut original = request(b"hello", CONTENT_TYPE);
        original.uri = target.parse().unwrap();
        assert_eq!(submit(&server, &config, original).await, StatusCode::OK);
    }
    assert_eq!(Entity::find().count(&store(&server).db).await.unwrap(), 0);
}

async fn listen(server: &SipServerRef) -> JoinHandle<()> {
    for addr in server.endpoint.inner.transport_layer.get_addrs() {
        server.endpoint.inner.transport_layer.del_transport(&addr);
    }
    let udp = UdpConnection::create_connection("127.0.0.1:0".parse().unwrap(), None, None)
        .await
        .unwrap();
    server
        .endpoint
        .inner
        .transport_layer
        .add_transport(udp.into());
    let server = server.clone();
    tokio::spawn(async move { server.endpoint.serve().await })
}

async fn register(server: &SipServerRef, phone: &UdpSocket) -> Location {
    let location = Location {
        aor: "sip:device@192.0.2.1:5090;ob".parse().unwrap(),
        registered_aor: Some(request(&[], CONTENT_TYPE).uri),
        destination: Some(SipAddr {
            r#type: Some(Transport::Udp),
            addr: phone.local_addr().unwrap().into(),
        }),
        expires: 3600,
        last_modified: Some(Instant::now()),
        path: Some(vec!["sip:edge.example.test;lr".parse().unwrap()]),
        ..Default::default()
    };
    server
        .locator
        .register("alice", Some("rustpbx.com"), location.clone())
        .await
        .unwrap();
    location
}

async fn start_presence(server: &SipServerRef, config: &Arc<ProxyConfig>) -> Box<dyn ProxyModule> {
    let mut presence = PresenceModule::create(server.clone(), config.clone()).unwrap();
    presence.on_start().await.unwrap();
    presence
}

fn event(server: &SipServerRef, event: LocatorEvent) {
    server.locator_events.as_ref().unwrap().send(event).unwrap();
}

async fn receive(phone: &UdpSocket) -> (Request, SocketAddr) {
    let mut buffer = [0; 4096];
    let (len, addr) = timeout(Duration::from_secs(3), phone.recv_from(&mut buffer))
        .await
        .expect("phone did not receive MESSAGE")
        .unwrap();
    let SipMessage::Request(request) = SipMessage::try_from(&buffer[..len]).unwrap() else {
        panic!("expected SIP request");
    };
    assert_eq!(request.method, Method::Message);
    assert_eq!(
        request.cseq_header().unwrap().typed().unwrap().method,
        Method::Message
    );
    (request, addr)
}

async fn reply(
    server: &SipServerRef,
    phone: &UdpSocket,
    mut request: Request,
    addr: SocketAddr,
    status: StatusCode,
) {
    let to = request
        .to_header()
        .unwrap()
        .clone()
        .with_tag("phone-tag".into());
    request.headers.unique_push(Header::To(to));
    let response = server.endpoint.inner.make_response(&request, status, None);
    phone
        .send_to(response.to_string().as_bytes(), addr)
        .await
        .unwrap();
}

async fn wait_until_idle(server: &SipServerRef) {
    timeout(Duration::from_secs(3), async {
        while store(server).draining.contains_key(&recipient()) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("drain did not finish");
}

#[tokio::test]
async fn registered_drains_to_current_contact_with_original_message_and_pacing() {
    let delay = Duration::from_millis(35);
    let pace = Duration::from_millis(25);
    let (server, config) = enabled(MessageStoreConfig {
        delivery_delay_ms: delay.as_millis() as u64,
        delivery_pace_ms: pace.as_millis() as u64,
        ..Default::default()
    })
    .await;
    let first = request(b"first\0\xff", CONTENT_TYPE);
    for original in [first.clone(), request(b"second", CONTENT_TYPE)] {
        assert_eq!(
            submit(&server, &config, original).await,
            StatusCode::Accepted
        );
    }
    let endpoint = listen(&server).await;
    let presence = start_presence(&server, &config).await;
    let phone = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut registered = register(&server, &phone).await;
    // The event snapshot differs from the current contact in the locator.
    registered.aor = "sip:previous@192.0.2.9".parse().unwrap();
    let started = Instant::now();
    event(&server, LocatorEvent::Registered(registered));

    let (message, addr) = receive(&phone).await;
    assert!(started.elapsed() >= delay);
    assert_eq!(message.uri.to_string(), "sip:device@192.0.2.1:5090;ob");
    assert!(
        message
            .headers
            .iter()
            .any(|h| h.name() == "Route" && h.value().contains("edge.example.test"))
    );
    assert_eq!(message.from_header().unwrap().value(), FROM);
    assert_eq!(message.to_header().unwrap().uri().unwrap(), first.uri);
    assert!(
        message
            .headers
            .iter()
            .any(|h| h.name() == "Content-Type" && h.value() == CONTENT_TYPE)
    );
    assert_eq!(message.body, first.body);
    let first_call_id = message.call_id_header().unwrap().value().to_owned();
    assert_ne!(first_call_id, first.call_id_header().unwrap().value());
    assert_ne!(
        message.via_header().unwrap().value(),
        first.via_header().unwrap().value()
    );
    let first_response = Instant::now();
    reply(&server, &phone, message, addr, StatusCode::OK).await;

    let (message, addr) = receive(&phone).await;
    assert!(first_response.elapsed() >= pace);
    assert_eq!(message.body, b"second");
    assert_ne!(message.call_id_header().unwrap().value(), first_call_id);
    reply(&server, &phone, message, addr, StatusCode::Accepted).await;
    wait_until_idle(&server).await;
    assert_eq!(store(&server).count_for(&recipient()).await.unwrap(), 0);
    presence.on_stop().await.unwrap();
    endpoint.abort();
}

#[tokio::test]
async fn failed_drain_keeps_message_and_registration_events_retry() {
    let (server, config) = enabled(MessageStoreConfig {
        delivery_delay_ms: 5,
        delivery_pace_ms: 0,
        ..Default::default()
    })
    .await;
    assert_eq!(
        submit(&server, &config, request(b"retry me", CONTENT_TYPE)).await,
        StatusCode::Accepted
    );
    let endpoint = listen(&server).await;
    let presence = start_presence(&server, &config).await;
    let phone = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let registered = register(&server, &phone).await;

    event(&server, LocatorEvent::Registered(registered.clone()));
    let (message, addr) = receive(&phone).await;
    reply(
        &server,
        &phone,
        message,
        addr,
        StatusCode::TemporarilyUnavailable,
    )
    .await;
    wait_until_idle(&server).await;
    let rows = pending(&server).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].attempts, 1);
    assert!(rows[0].last_attempt_at.unwrap() >= rows[0].received_at);

    event(&server, LocatorEvent::Refreshed(registered.clone()));
    let (message, addr) = receive(&phone).await;
    assert_eq!(message.body, b"retry me");
    reply(
        &server,
        &phone,
        message,
        addr,
        StatusCode::TemporarilyUnavailable,
    )
    .await;
    wait_until_idle(&server).await;
    assert_eq!(pending(&server).await[0].attempts, 2);

    event(&server, LocatorEvent::Registered(registered));
    let (message, addr) = receive(&phone).await;
    assert_eq!(message.body, b"retry me");
    reply(&server, &phone, message, addr, StatusCode::OK).await;
    wait_until_idle(&server).await;
    assert_eq!(store(&server).count_for(&recipient()).await.unwrap(), 0);
    presence.on_stop().await.unwrap();
    endpoint.abort();
}

async fn expire(server: &SipServerRef, id: i64) {
    Entity::update_many()
        .col_expr(Column::ExpiresAt, Expr::value(0i64))
        .filter(Column::Id.eq(id))
        .exec(&store(server).db)
        .await
        .unwrap();
}

#[tokio::test]
async fn expired_messages_are_purged_on_enqueue_and_drain() {
    let (server, config) = enabled(MessageStoreConfig {
        delivery_delay_ms: 5,
        ..Default::default()
    })
    .await;
    assert_eq!(
        submit(&server, &config, request(b"first", CONTENT_TYPE)).await,
        StatusCode::Accepted
    );
    let id = pending(&server).await[0].id;
    expire(&server, id).await;
    assert_eq!(
        submit(&server, &config, request(b"second", CONTENT_TYPE)).await,
        StatusCode::Accepted
    );
    assert!(
        Entity::find_by_id(id)
            .one(&store(&server).db)
            .await
            .unwrap()
            .is_none()
    );
    expire(&server, pending(&server).await[0].id).await;

    let endpoint = listen(&server).await;
    let presence = start_presence(&server, &config).await;
    let phone = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    event(
        &server,
        LocatorEvent::Registered(register(&server, &phone).await),
    );
    assert!(
        timeout(Duration::from_millis(75), phone.recv_from(&mut [0; 4096]))
            .await
            .is_err()
    );
    assert_eq!(store(&server).count_for(&recipient()).await.unwrap(), 0);
    presence.on_stop().await.unwrap();
    endpoint.abort();
}

#[tokio::test]
async fn live_messages_bypass_size_cap_and_peer_rejections_are_not_queued() {
    let (server, config) = enabled(MessageStoreConfig {
        max_body_bytes: 1,
        ..Default::default()
    })
    .await;
    let endpoint = listen(&server).await;
    let phone = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    register(&server, &phone).await;
    for status in [
        StatusCode::OK,
        StatusCode::ServiceUnavailable,
        StatusCode::RequestTimeout,
    ] {
        let check_phone = async {
            let (message, addr) = receive(&phone).await;
            assert_eq!(message.body, b"over the store cap");
            reply(&server, &phone, message, addr, status.clone()).await;
        };
        let (result, ()) = tokio::join!(
            submit(
                &server,
                &config,
                request(b"over the store cap", CONTENT_TYPE)
            ),
            check_phone,
        );
        assert_eq!(result, status);
    }
    assert_eq!(store(&server).count_for(&recipient()).await.unwrap(), 0);
    endpoint.abort();
}

#[tokio::test]
async fn stale_stream_registration_is_queued() {
    let (server, config) = enabled(MessageStoreConfig::default()).await;
    let phone = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut location = register(&server, &phone).await;
    location.destination.as_mut().unwrap().r#type = Some(Transport::Ws);
    server
        .locator
        .register("alice", Some("rustpbx.com"), location)
        .await
        .unwrap();
    assert_eq!(
        submit(&server, &config, request(b"offline", CONTENT_TYPE)).await,
        StatusCode::Accepted
    );
    assert_eq!(store(&server).count_for(&recipient()).await.unwrap(), 1);
}

#[tokio::test]
async fn live_delivery_timeout_falls_back_to_storage() {
    let (server, config) = enabled(MessageStoreConfig::default()).await;
    let endpoint = listen(&server).await;
    let phone = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    register(&server, &phone).await;
    let (result, (message, _)) = tokio::join!(
        submit(&server, &config, request(b"timed out", CONTENT_TYPE)),
        receive(&phone),
    );
    assert_eq!(message.body, b"timed out");
    assert_eq!(result, StatusCode::Accepted);
    assert_eq!(pending(&server).await[0].body, b"timed out");
    endpoint.abort();
}
