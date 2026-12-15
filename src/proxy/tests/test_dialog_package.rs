//! DIALOG event package (RFC 4235) — the absorbed upstream design.
//!
//! The `DialogEventManager` (dialog_event.rs) stores per-entity live dialogs
//! reported by call sessions; subscriptions own ordered full-state queues.
//! These tests cover the SUBSCRIBE handling in the presence module and the
//! manager semantics (diffing, termination, expiry, offline pruning, the
//! opt-in switch).

//! RFC 4235 dialog event package: SUBSCRIBE handling in the presence module.

use super::common::{
    create_test_request, create_test_server, create_test_server_with_config, create_transaction,
};
use crate::call::{Location, TransactionCookie};
use crate::config::ProxyConfig;
use crate::proxy::dialog_event::{DialogDirection, DialogInfoState, LegDialog};
use crate::proxy::locator::LocatorEvent;
use crate::proxy::presence::PresenceModule;
use rsipstack::sip::{StatusCode, Uri};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn subscribe_dialog(
    from_user: &str,
    to_user: &str,
    expires: Option<u32>,
    accept: Option<&str>,
) -> rsipstack::sip::Request {
    let realm = "rustpbx.com";
    let mut req = create_test_request(
        rsipstack::sip::Method::Subscribe,
        from_user,
        None,
        realm,
        expires,
    );
    let to = rsipstack::sip::typed::To {
        display_name: None,
        uri: Uri::try_from(format!("sip:{to_user}@{realm}")).unwrap(),
        params: vec![],
    };
    req.headers
        .retain(|h| !matches!(h, rsipstack::sip::Header::To(_)));
    req.headers.push(rsipstack::sip::Header::To(to.into()));
    req.headers.push(rsipstack::sip::Header::Event(
        rsipstack::sip::headers::Event::new("dialog"),
    ));
    if let Some(accept) = accept {
        req.headers
            .push(rsipstack::sip::Header::Accept(accept.into()));
    }
    req
}

/// A test server with `[proxy] dialog_events = true`.
async fn blf_server() -> (
    std::sync::Arc<crate::proxy::server::SipServerInner>,
    std::sync::Arc<ProxyConfig>,
) {
    create_test_server_with_config(ProxyConfig {
        dialog_events: true,
        ..Default::default()
    })
    .await
}

async fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pred()
}

fn header_value(response: &rsipstack::sip::Response, name: &str) -> Option<String> {
    response.headers.iter().find_map(|h| match (name, h) {
        ("Expires", rsipstack::sip::Header::Expires(e)) => Some(e.value().to_string()),
        ("Accept", rsipstack::sip::Header::Accept(a)) => Some(a.value().to_string()),
        _ => None,
    })
}

#[tokio::test]
async fn dialog_subscribe_is_accepted_and_tracked_separately_from_presence() {
    let (server, config) = blf_server().await;
    let manager = server.presence_manager.clone();
    let module = PresenceModule::create(server, config).unwrap();
    let (mut tx, _) = create_transaction(subscribe_dialog(
        "alice",
        "bob",
        Some(600),
        Some("application/dialog-info+xml"),
    ))
    .await;

    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx,
            TransactionCookie::default(),
        )
        .await
        .unwrap();

    let response = tx
        .last_response
        .as_ref()
        .expect("SUBSCRIBE must be answered");
    assert_eq!(response.status_code, StatusCode::OK);
    assert_eq!(header_value(response, "Expires").as_deref(), Some("600"));
    assert!(
        wait_until(Duration::from_secs(1), || manager
            .dialog_events()
            .subscribers_len()
            == 1)
        .await
    );
    assert_eq!(
        manager.subscriber_bindings_len(),
        0,
        "a dialog subscription is no presence subscription"
    );
}

#[tokio::test]
async fn dialog_subscribe_without_dialog_info_in_accept_is_rejected() {
    let (server, config) = blf_server().await;
    let manager = server.presence_manager.clone();
    let module = PresenceModule::create(server, config).unwrap();
    let (mut tx, _) = create_transaction(subscribe_dialog(
        "alice",
        "bob",
        Some(600),
        Some("application/pidf+xml"),
    ))
    .await;

    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx,
            TransactionCookie::default(),
        )
        .await
        .unwrap();

    let response = tx
        .last_response
        .as_ref()
        .expect("SUBSCRIBE must be answered");
    assert_eq!(response.status_code, StatusCode::NotAcceptable);
    assert_eq!(
        header_value(response, "Accept").as_deref(),
        Some("application/dialog-info+xml")
    );
    assert_eq!(manager.dialog_events().subscribers_len(), 0);
}

#[tokio::test]
async fn dialog_subscribe_expires_zero_ends_the_subscription() {
    let (server, config) = blf_server().await;
    let manager = server.presence_manager.clone();
    let module = PresenceModule::create(server, config).unwrap();

    let (mut tx, _) = create_transaction(subscribe_dialog("alice", "bob", Some(600), None)).await;
    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx,
            TransactionCookie::default(),
        )
        .await
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(1), || manager
            .dialog_events()
            .subscribers_len()
            == 1)
        .await
    );

    let (mut tx, _) = create_transaction(subscribe_dialog("alice", "bob", Some(0), None)).await;
    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx,
            TransactionCookie::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        tx.last_response.as_ref().map(|r| r.status_code.clone()),
        Some(StatusCode::OK)
    );
    assert!(
        wait_until(Duration::from_secs(1), || manager
            .dialog_events()
            .subscribers_len()
            == 0)
        .await,
        "Expires: 0 must end the dialog subscription"
    );
}

#[tokio::test]
async fn offline_watcher_loses_its_dialog_subscriptions() {
    let (server, config) = blf_server().await;
    let manager = server.presence_manager.clone();
    let mut module = PresenceModule::create(server.clone(), config).unwrap();
    module.on_start().await.unwrap();

    let (mut tx, _) = create_transaction(subscribe_dialog("alice", "bob", Some(600), None)).await;
    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx,
            TransactionCookie::default(),
        )
        .await
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(1), || manager
            .dialog_events()
            .subscribers_len()
            == 1)
        .await
    );

    let alice = Uri::try_from("sip:alice@rustpbx.com").unwrap();
    server
        .locator_events
        .as_ref()
        .expect("locator_events")
        .send(LocatorEvent::Offline(
            vec![Location {
                aor: alice.clone(),
                registered_aor: Some(alice),
                ..Default::default()
            }],
            crate::proxy::locator::LocatorOfflineReason::TransportClosed,
        ))
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(2), || manager
            .dialog_events()
            .subscribers_len()
            == 0)
        .await,
        "an offline watcher's dialog subscriptions must be pruned"
    );
}

#[tokio::test]
async fn call_dialogs_reported_by_sessions_are_visible_per_entity() {
    let (server, _config) = blf_server().await;
    let events = server.presence_manager.dialog_events().clone();
    // What PresenceModule::create does when the module is loaded.
    events.set_configured(true);
    events.set_module_active(true);

    let caller = LegDialog {
        id: "leg-a".into(),
        entity: "alice".into(),
        direction: DialogDirection::Initiator,
        state: DialogInfoState::Proceeding,
        call_id: Some("call-1".into()),
        local_tag: Some("alice-tag".into()),
        remote_tag: Some("pbx-tag".into()),
        local_uri: Some("sip:alice@rustpbx.com".into()),
        remote_uri: Some("sip:bob@rustpbx.com".into()),
        held: false,
    };
    let callee = LegDialog {
        id: "leg-b".into(),
        entity: "bob".into(),
        direction: DialogDirection::Recipient,
        state: DialogInfoState::Early,
        call_id: Some("call-2".into()),
        local_tag: None,
        remote_tag: None,
        local_uri: Some("sip:bob@rustpbx.com".into()),
        remote_uri: Some("sip:alice@rustpbx.com".into()),
        held: false,
    };
    events.update_session("session-1", vec![caller, callee]);

    let bob = events.dialogs_of("bob");
    assert_eq!(bob.len(), 1);
    assert_eq!(bob[0].dialog.state, DialogInfoState::Early);
    assert_eq!(events.dialogs_of("alice").len(), 1);

    events.end_session("session-1");
    assert!(events.dialogs_of("bob").is_empty());
    assert!(events.dialogs_of("alice").is_empty());
}

#[tokio::test]
async fn dialog_subscribe_is_rejected_with_489_while_the_package_is_off() {
    // `dialog_events` defaults to false.
    let (server, config) = create_test_server().await;
    let manager = server.presence_manager.clone();
    let module = PresenceModule::create(server, config).unwrap();
    assert!(!manager.dialog_events().is_enabled());
    let (mut tx, _) = create_transaction(subscribe_dialog(
        "alice",
        "bob",
        Some(600),
        Some("application/dialog-info+xml"),
    ))
    .await;

    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx,
            TransactionCookie::default(),
        )
        .await
        .unwrap();

    let response = tx
        .last_response
        .as_ref()
        .expect("SUBSCRIBE must be answered");
    assert_eq!(response.status_code, StatusCode::BadEvent);
    let allow_events = response.headers.iter().find_map(|h| match h {
        rsipstack::sip::Header::Other(name, value) if name.eq_ignore_ascii_case("Allow-Events") => {
            Some(value.clone())
        }
        _ => None,
    });
    assert_eq!(allow_events.as_deref(), Some("presence, message-summary"));
    assert_eq!(manager.dialog_events().subscribers_len(), 0);

    // Sessions report nothing while the package is off.
    manager.dialog_events().update_session(
        "session-1",
        vec![LegDialog {
            id: "leg-a".into(),
            entity: "alice".into(),
            direction: DialogDirection::Initiator,
            state: DialogInfoState::Confirmed,
            call_id: None,
            local_tag: None,
            remote_tag: None,
            local_uri: None,
            remote_uri: None,
            held: false,
        }],
    );
    assert_eq!(manager.dialog_events().tracked_sessions_len(), 0);
}

#[tokio::test]
async fn presence_module_without_dialog_events_leaves_the_package_off_and_stop_switches_it_off() {
    let (server, config) = blf_server().await;
    let manager = server.presence_manager.clone();
    assert!(
        !manager.dialog_events().is_enabled(),
        "configured but the presence module is not loaded yet"
    );
    let module = PresenceModule::create(server, config).unwrap();
    assert!(manager.dialog_events().is_enabled());
    module.on_stop().await.unwrap();
    assert!(!manager.dialog_events().is_enabled());
}
