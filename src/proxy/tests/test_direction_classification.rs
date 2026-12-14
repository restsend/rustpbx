//! Call direction classification.
//!
//! An authenticated caller is a user of this server by construction, so the
//! direction is settled by the user backend instead of by the realm string
//! the request carries. That string differs between the auth paths (backend
//! record, digest challenge realm, From host of a registration-trusted
//! INVITE), and a record realm the server does not list used to turn
//! internal agent-dialed calls into inbound ones — the CDR and webhook
//! direction flipped and the seat attribution was lost. Unauthenticated
//! (guest) callers are still classified by realm.

use super::common::{create_test_request, create_transaction};
use crate::call::{cookie::AuthenticatedSipUser, DialDirection, SipUser, TransactionCookie};
use crate::config::ProxyConfig;
use crate::proxy::call::CallModule;
use crate::proxy::server::{SipServerBuilder, SipServerInner};
use crate::proxy::user::MemoryUserBackend;
use std::sync::Arc;

/// A user-record realm the server does not list: `realms` stays unset, so
/// only loopback addresses are same-realm.
const UNLISTED_REALM: &str = "pbx.internal.example";
const LOCAL_REALM: &str = "127.0.0.1";

fn user(username: &str, realm: &str) -> SipUser {
    SipUser {
        username: username.to_string(),
        enabled: true,
        realm: Some(realm.to_string()),
        voicemail_disabled: true,
        ..Default::default()
    }
}

async fn server_with_users(users: Vec<SipUser>) -> (Arc<SipServerInner>, Arc<ProxyConfig>) {
    let config = Arc::new(ProxyConfig {
        addr: "127.0.0.1".to_string(),
        // The builder binds a UDP transport; keep each test server on its own
        // free port (nothing is ever sent — classification is synchronous).
        udp_port: Some(portpicker::pick_unused_port().unwrap_or(0)),
        modules: Some(vec!["call".to_string()]),
        ensure_user: Some(false),
        ..Default::default()
    });
    let server = SipServerBuilder::new(config.clone())
        .with_user_backend(Box::new(MemoryUserBackend::new(Some(users))))
        .register_module("call", |inner, config| {
            Ok(Box::new(CallModule::new(config, inner)))
        })
        .build()
        .await
        .expect("test server");
    // The callee is registered: an offline same-realm callee fails the plan
    // before the direction can be observed.
    server.inner.locator.register("bob", Some(LOCAL_REALM), crate::call::Location {
        aor: "sip:bob@phone.invalid".parse().unwrap(),
        registered_aor: Some(format!("sip:bob@{LOCAL_REALM}").parse().unwrap()),
        destination: Some(rsipstack::transport::SipAddr {
            r#type: Some(rsipstack::sip::Transport::Udp),
            addr: rsipstack::sip::HostWithPort {
                host: "127.0.0.1".parse().unwrap(),
                port: Some(40000.into()),
            },
        }),
        expires: 3600,
        ..Default::default()
    })
    .await
    .expect("callee registration");
    (server.inner.clone(), config)
}

/// Classify an INVITE from `caller@caller_realm` to `bob@LOCAL_REALM`.
async fn classify(
    server: &Arc<SipServerInner>,
    config: &Arc<ProxyConfig>,
    caller: &str,
    caller_realm: &str,
    authenticated: bool,
) -> DialDirection {
    let module = CallModule::new(config.clone(), server.clone());
    let mut request = create_test_request(
        rsipstack::sip::Method::Invite,
        caller,
        None,
        LOCAL_REALM,
        None,
    );
    request.uri = format!("sip:bob@{LOCAL_REALM}").parse().unwrap();
    // Pin both identities: the transaction identity derives its realm from
    // the From host (plus a port when one is present).
    request
        .headers
        .retain(|h| !matches!(h, rsipstack::sip::Header::To(_)));
    request.headers.retain(|h| !matches!(h, rsipstack::sip::Header::From(_)));
    request.headers.push(
        rsipstack::sip::typed::From {
            display_name: None,
            uri: format!("sip:{caller}@{caller_realm}").parse().unwrap(),
            params: vec![rsipstack::sip::Param::Tag(format!("tag-{caller}").into())],
        }
        .into(),
    );
    request.headers.push(
        rsipstack::sip::typed::To {
            display_name: None,
            uri: format!("sip:bob@{LOCAL_REALM}").parse().unwrap(),
            params: vec![],
        }
        .into(),
    );
    let (mut tx, _endpoint) = create_transaction(request).await;
    let caller = SipUser::try_from(&tx).expect("caller identity");
    assert_eq!(caller.realm.as_deref(), Some(caller_realm));

    let cookie = TransactionCookie::default();
    cookie.set_user(caller.clone());
    if authenticated {
        cookie.insert_extension(AuthenticatedSipUser);
    }
    module
        .build_dialplan(&mut tx, cookie, &caller)
        .await
        .expect("the dialplan must be built")
        .direction
}

#[tokio::test]
async fn the_fixture_realm_is_really_unlisted() {
    let (server, _config) = server_with_users(vec![user("bob", LOCAL_REALM)]).await;
    assert!(server.is_same_realm(LOCAL_REALM).await);
    assert!(!server.is_same_realm(UNLISTED_REALM).await);
}

#[tokio::test]
async fn authenticated_caller_with_an_unlisted_record_realm_is_internal() {
    let (server, config) = server_with_users(vec![
        user("alice", UNLISTED_REALM),
        user("bob", LOCAL_REALM),
    ])
    .await;
    assert_eq!(
        classify(&server, &config, "alice", UNLISTED_REALM, true).await,
        DialDirection::Internal
    );
}

#[tokio::test]
async fn guest_with_an_unlisted_realm_is_still_classified_by_realm() {
    let (server, config) = server_with_users(vec![
        user("alice", UNLISTED_REALM),
        user("bob", LOCAL_REALM),
    ])
    .await;
    assert_eq!(
        classify(&server, &config, "alice", UNLISTED_REALM, false).await,
        DialDirection::Inbound
    );
}

#[tokio::test]
async fn authenticated_marker_without_a_backend_record_stays_external() {
    // Only the callee exists: the caller's username is unknown to the backend.
    let (server, config) = server_with_users(vec![user("bob", LOCAL_REALM)]).await;
    assert_eq!(
        classify(&server, &config, "mallory", UNLISTED_REALM, true).await,
        DialDirection::Inbound
    );
}

#[tokio::test]
async fn a_disabled_record_does_not_make_the_caller_local() {
    let mut disabled = user("alice", UNLISTED_REALM);
    disabled.enabled = false;
    let (server, config) =
        server_with_users(vec![disabled, user("bob", LOCAL_REALM)]).await;
    assert_eq!(
        classify(&server, &config, "alice", UNLISTED_REALM, true).await,
        DialDirection::Inbound
    );
}

#[tokio::test]
async fn same_realm_caller_needs_neither_auth_nor_a_record() {
    let (server, config) = server_with_users(vec![user("bob", LOCAL_REALM)]).await;
    assert_eq!(
        classify(&server, &config, "alice", LOCAL_REALM, false).await,
        DialDirection::Internal
    );
}
