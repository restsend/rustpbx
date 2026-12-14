//! DIALOG event package (RFC 4235 — the busy-lamp-field package).
//!
//! The dialog package is a projection of the watched identity's call-bound
//! presence state: ringing and busy are dialogs, everything else is "no
//! dialog". These tests pin the projection, the opaque dialog-id lifecycle,
//! the subscription-store rules and the module-level SUBSCRIBE dispatch
//! (a `Event: dialog` SUBSCRIBE lands in the dialog store, never in the
//! presence or MWI stores).

use super::common::{create_test_request, create_test_server, create_transaction};
use crate::call::TransactionCookie;
use crate::proxy::presence::{
    build_dialog_info_body, DialogSubscriber, PresenceManager, PresenceModule, PresenceStatus,
};
use rsipstack::dialog::DialogId;
use rsipstack::sip::{StatusCode, Uri};
use rsipstack::transaction::key::TransactionRole;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn dialog_id(call_id: &str) -> DialogId {
    DialogId {
        call_id: call_id.into(),
        local_tag: format!("l-{call_id}"),
        remote_tag: format!("r-{call_id}"),
    }
}

fn watcher(user: &str, host: &str) -> Uri {
    Uri::try_from(format!("sip:{user}@{host}")).unwrap()
}

fn dialog_sub(aor: Uri, call_id: &str, ttl_secs: u64) -> DialogSubscriber {
    DialogSubscriber {
        aor: aor.clone(),
        dialog_id: dialog_id(call_id),
        entity_uri: format!("sip:watched@{}", aor.host()),
        expires: Instant::now() + Duration::from_secs(ttl_secs),
    }
}

fn subscribe_to(
    from_user: &str,
    to_user: &str,
    realm: &str,
    expires: Option<u32>,
    event: &str,
) -> rsipstack::sip::Request {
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
        rsipstack::sip::headers::Event::new(event),
    ));
    req
}

// ─────────────────────────────────────────────────────────────────────────────
// Projection
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn dialog_info_projects_call_activity_only() {
    let ringing = build_dialog_info_body(
        "sip:1001@pbx",
        &PresenceStatus::Ringing,
        1,
        Some("1001-1"),
    );
    assert!(ringing.contains("version=\"1\" state=\"full\""));
    assert!(ringing.contains("entity=\"sip:1001@pbx\""));
    assert!(ringing.contains("<state event=\"ringing\">progressing</state>"));

    let busy = build_dialog_info_body("sip:1001@pbx", &PresenceStatus::Busy, 2, Some("1001-1"));
    assert!(busy.contains("<state>confirmed</state>"));

    // Idle, breaks, DND, wrap-up and offline are "no dialog" — a business
    // break never lights a busy lamp (that information is the presence
    // package's).
    for status in [
        PresenceStatus::Idle,
        PresenceStatus::Dnd,
        PresenceStatus::Wrapup,
        PresenceStatus::Offline,
        PresenceStatus::Away("lunch".into()),
    ] {
        let body = build_dialog_info_body("sip:1001@pbx", &status, 3, None);
        assert!(body.contains("<dialog id=\"\"/>"), "{status}");
        assert!(!body.contains("confirmed"), "{status}");
        assert!(!body.contains("progressing"), "{status}");
    }

    // A call-bound status without a dialog id still renders a well-formed
    // "no dialog" document rather than an invalid one.
    let orphan = build_dialog_info_body("sip:1001@pbx", &PresenceStatus::Busy, 4, None);
    assert!(orphan.contains("<dialog id=\"\"/>"));
}

#[test]
fn dialog_info_escapes_attribute_values() {
    let body = build_dialog_info_body("sip:a&b@pbx", &PresenceStatus::Idle, 1, None);
    assert!(body.contains("entity=\"sip:a&amp;b@pbx\""));
    let body = build_dialog_info_body(
        "sip:1001@pbx",
        &PresenceStatus::Busy,
        1,
        Some("x\"><inject"),
    );
    assert!(body.contains("id=\"x&quot;&gt;&lt;inject\""));
    assert!(!body.contains("<inject"));
}

// ─────────────────────────────────────────────────────────────────────────────
// Opaque dialog id
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn dialog_id_is_stable_within_a_call_and_new_for_the_next_one() {
    let manager = PresenceManager::new(None);
    assert_eq!(manager.dialog_id_for("1001", true).as_deref(), Some("1001-1"));
    // Ringing -> busy stays inside the same call.
    assert_eq!(manager.dialog_id_for("1001", true).as_deref(), Some("1001-1"));
    // The call ends.
    assert_eq!(manager.dialog_id_for("1001", false), None);
    assert_eq!(manager.dialog_id_for("1001", false), None);
    // The next call never reuses the previous call's dialog id.
    assert_eq!(manager.dialog_id_for("1001", true).as_deref(), Some("1001-2"));
    // Identities are independent.
    assert_eq!(manager.dialog_id_for("1002", true).as_deref(), Some("1002-1"));
}

#[test]
fn dialog_versions_advance_per_identity() {
    let manager = PresenceManager::new(None);
    assert_eq!(manager.next_dialog_version("1001"), 1);
    assert_eq!(manager.next_dialog_version("1001"), 2);
    assert_eq!(manager.next_dialog_version("1002"), 1);
}

// ─────────────────────────────────────────────────────────────────────────────
// Subscription store
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn store_same_watcher_replaces_and_returns_the_old_dialog() {
    let manager = PresenceManager::new(None);
    let aor = watcher("1001", "pbx.local");

    let replaced_first = manager.add_dialog_subscriber("2001", dialog_sub(aor.clone(), "old", 3600));
    assert!(replaced_first.is_empty());

    let replaced = manager.add_dialog_subscriber("2001", dialog_sub(aor, "new", 3600));
    assert_eq!(replaced.len(), 1);
    assert_eq!(replaced[0].call_id, "old");
    let subs = manager.get_dialog_subscribers("2001");
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].dialog_id.call_id, "new");
}

#[tokio::test]
async fn store_removes_by_dialog_and_by_watcher_and_sweeps_expired() {
    let manager = PresenceManager::new(None);
    manager.add_dialog_subscriber("2001", dialog_sub(watcher("1001", "pbx.local"), "c1", 3600));
    manager.add_dialog_subscriber("2001", dialog_sub(watcher("1002", "pbx.local"), "c2", 3600));
    manager.add_dialog_subscriber("2002", dialog_sub(watcher("1003", "pbx.local"), "c3", 3600));
    assert_eq!(manager.get_dialog_subscribers("2001").len(), 2);

    assert!(manager.remove_dialog_subscriber_by_dialog(&dialog_id("c2")));
    assert!(!manager.remove_dialog_subscriber_by_dialog(&dialog_id("c2")));
    assert_eq!(manager.get_dialog_subscribers("2001").len(), 1);

    let removed = manager.remove_dialog_subscribers_for_watcher("1003");
    assert_eq!(removed.len(), 1);
    assert!(manager.get_dialog_subscribers("2002").is_empty());

    manager.add_dialog_subscriber("2003", dialog_sub(watcher("1004", "pbx.local"), "c4", 0));
    manager.cleanup_expired_dialog();
    assert!(manager.get_dialog_subscribers("2003").is_empty());
}

// ─────────────────────────────────────────────────────────────────────────────
// Module dispatch
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn module_dialog_subscribe_is_stored_in_the_dialog_store() {
    let (server, config) = create_test_server().await;
    let manager = server.presence_manager.clone();
    let module = PresenceModule::create(server, config).unwrap();
    let (mut tx, _) =
        create_transaction(subscribe_to("alice", "bob", "rustpbx.com", Some(3600), "dialog")).await;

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
        .expect("initial SUBSCRIBE must send a response");
    assert_eq!(response.status_code, StatusCode::OK);
    let echoed = response
        .headers
        .iter()
        .find_map(|h| match h {
            rsipstack::sip::Header::Expires(e) => Some(e.value().to_string()),
            _ => None,
        })
        .expect("SUBSCRIBE 200 OK must carry an Expires header");
    assert_eq!(echoed, "3600");

    let response_dialog = DialogId::try_from((response, TransactionRole::Server)).unwrap();
    let subscription = manager.get_dialog_subscribers("bob");
    assert_eq!(subscription.len(), 1);
    assert_eq!(response_dialog, subscription[0].dialog_id);
    assert_eq!(subscription[0].entity_uri, "sip:bob@rustpbx.com");

    // A dialog subscription never leaks into the presence or MWI stores.
    assert!(manager.get_subscribers("bob").is_empty());
    assert!(manager.get_mwi_subscribers("bob").is_empty());
}

#[tokio::test]
async fn module_dialog_unsubscribe_removes_the_binding() {
    let (server, config) = create_test_server().await;
    let manager = server.presence_manager.clone();
    let module = PresenceModule::create(server, config).unwrap();
    manager.add_dialog_subscriber(
        "bob",
        dialog_sub(watcher("alice", "rustpbx.com"), "existing", 3600),
    );

    let (mut tx, _) =
        create_transaction(subscribe_to("alice", "bob", "rustpbx.com", Some(0), "dialog")).await;
    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx,
            TransactionCookie::default(),
        )
        .await
        .unwrap();

    assert_eq!(
        tx.last_response.as_ref().expect("unsubscribe must be answered").status_code,
        StatusCode::OK
    );
    assert!(manager.get_dialog_subscribers("bob").is_empty());
}

#[tokio::test]
async fn module_other_event_packages_do_not_touch_the_dialog_store() {
    let (server, config) = create_test_server().await;
    let manager = server.presence_manager.clone();
    let module = PresenceModule::create(server, config).unwrap();
    let (mut tx, _) = create_transaction(subscribe_to(
        "alice",
        "bob",
        "rustpbx.com",
        Some(3600),
        "presence",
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

    assert_eq!(manager.get_subscribers("bob").len(), 1);
    assert!(manager.get_dialog_subscribers("bob").is_empty());
}
