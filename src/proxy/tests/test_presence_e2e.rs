//! E2E presence tests – real SIP server with presence module, PUBLISH handling
use super::common::{create_test_request, create_transaction};
use super::e2e_test_server::E2eTestServer;
use crate::call::TransactionCookie;
use crate::config::MediaProxyMode;
use crate::proxy::ProxyAction;
use crate::proxy::ProxyModule;
use crate::call::SipUser;
use crate::proxy::presence::{PresenceModule, PresenceState, PresenceStatus};
use anyhow::Result;
use std::time::Duration;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

/// Start an E2E presence server + return the PresenceModule for direct testing.
async fn setup_presence_e2e() -> Result<(E2eTestServer, Box<dyn ProxyModule>)> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = E2eTestServer::start_with_presence(MediaProxyMode::Auto).await?;
    let module = PresenceModule::create(
        server.server_ref.clone(),
        server.server_ref.proxy_config.load_full(),
    )?;
    Ok((server, module))
}

#[tokio::test]
async fn test_presence_e2e_away_with_detail() -> Result<()> {
    let (server, module) = setup_presence_e2e().await?;

    // Publish away:meeting PIDF from bob
    let mut publish = create_test_request(
        rsipstack::sip::Method::Publish,
        "bob",
        None,
        "127.0.0.1",
        None,
    );
    publish.body = r#"<?xml version="1.0" encoding="UTF-8"?><presence xmlns="urn:ietf:params:xml:ns:pidf" xmlns:rpid="urn:ietf:params:xml:ns:pidf:rpid"><tuple id="presence"><status><basic>open</basic></status><rpid:activities><rpid:away/></rpid:activities><note>away:meeting</note></tuple></presence>"#.as_bytes().to_vec();

    let (mut tx, _) = create_transaction(publish).await;
    let result = module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx,
            TransactionCookie::default(),
        )
        .await?;
    assert!(matches!(result, ProxyAction::Abort));

    sleep(Duration::from_millis(50)).await;

    let state = server.server_ref.presence_manager.get_state("bob");
    assert!(
        matches!(state.status, PresenceStatus::Away(ref d) if d == "meeting"),
        "expected Away(\"meeting\"), got {:?}",
        state.status
    );
    assert_eq!(state.note.as_deref(), Some("away:meeting"));

    let notify_body = crate::proxy::presence::build_pidf_body("bob", "127.0.0.1", &state);
    assert!(notify_body.contains("<note>away:meeting</note>"));
    assert!(notify_body.contains("<rpid:away/>"));
    assert!(!notify_body.contains("rpid:busy"));

    server.stop();
    Ok(())
}

#[tokio::test]
async fn test_presence_e2e_away_to_idle() -> Result<()> {
    let (server, module) = setup_presence_e2e().await?;

    // Publish away:lunch
    let mut away = create_test_request(
        rsipstack::sip::Method::Publish,
        "bob",
        None,
        "127.0.0.1",
        None,
    );
    away.body = r#"<?xml version="1.0" encoding="UTF-8"?><presence xmlns="urn:ietf:params:xml:ns:pidf" xmlns:rpid="urn:ietf:params:xml:ns:pidf:rpid"><tuple id="presence"><status><basic>open</basic></status><rpid:activities><rpid:away/></rpid:activities><note>away:lunch</note></tuple></presence>"#.as_bytes().to_vec();

    let (mut tx, _) = create_transaction(away).await;
    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx,
            TransactionCookie::default(),
        )
        .await?;
    sleep(Duration::from_millis(50)).await;

    assert!(matches!(
        server.server_ref.presence_manager.get_state("bob").status,
        PresenceStatus::Away(ref d) if d == "lunch"
    ));

    // Publish idle
    let mut idle = create_test_request(
        rsipstack::sip::Method::Publish,
        "bob",
        None,
        "127.0.0.1",
        None,
    );
    idle.body = r#"<?xml version="1.0" encoding="UTF-8"?><presence xmlns="urn:ietf:params:xml:ns:pidf"><tuple id="presence"><status><basic>open</basic></status><note>idle</note></tuple></presence>"#.as_bytes().to_vec();

    let (mut tx2, _) = create_transaction(idle).await;
    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx2,
            TransactionCookie::default(),
        )
        .await?;
    sleep(Duration::from_millis(50)).await;

    let state = server.server_ref.presence_manager.get_state("bob");
    assert_eq!(state.status, PresenceStatus::Idle);
    assert_eq!(state.note.as_deref(), Some("idle"));

    server.stop();
    Ok(())
}

#[tokio::test]
async fn test_presence_e2e_busy() -> Result<()> {
    let (server, module) = setup_presence_e2e().await?;

    let mut publish = create_test_request(
        rsipstack::sip::Method::Publish,
        "bob",
        None,
        "127.0.0.1",
        None,
    );
    publish.body = r#"<?xml version="1.0" encoding="UTF-8"?><presence xmlns="urn:ietf:params:xml:ns:pidf" xmlns:rpid="urn:ietf:params:xml:ns:pidf:rpid"><tuple id="presence"><status><basic>open</basic></status><rpid:activities><rpid:busy/></rpid:activities></tuple></presence>"#.as_bytes().to_vec();

    let (mut tx, _) = create_transaction(publish).await;
    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx,
            TransactionCookie::default(),
        )
        .await?;
    sleep(Duration::from_millis(50)).await;

    let state = server.server_ref.presence_manager.get_state("bob");
    assert_eq!(state.status, PresenceStatus::Busy);

    let notify_body = crate::proxy::presence::build_pidf_body("bob", "127.0.0.1", &state);
    assert!(notify_body.contains("<rpid:busy/>"));
    assert!(!notify_body.contains("rpid:away"));

    server.stop();
    Ok(())
}

/// Desk phones announce DND in the PIDF note, mostly next to `<rpid:busy/>`.
#[tokio::test]
async fn test_presence_e2e_dnd_note() -> Result<()> {
    let (server, module) = setup_presence_e2e().await?;

    for (user, note) in [("bob", "Do Not Disturb"), ("carol", "DND")] {
        let mut publish = create_test_request(
            rsipstack::sip::Method::Publish,
            user,
            None,
            "127.0.0.1",
            None,
        );
        publish.body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><presence xmlns="urn:ietf:params:xml:ns:pidf" xmlns:rpid="urn:ietf:params:xml:ns:pidf:rpid"><tuple id="presence"><status><basic>open</basic></status><rpid:activities><rpid:busy/></rpid:activities><note>{note}</note></tuple></presence>"#
        )
        .into_bytes();
        let (mut tx, _) = create_transaction(publish).await;
        module
            .on_transaction_begin(
                CancellationToken::new(),
                &mut tx,
                TransactionCookie::default(),
            )
            .await?;
        sleep(Duration::from_millis(50)).await;
        assert_eq!(
            server.server_ref.presence_manager.get_state(user).status,
            PresenceStatus::Dnd,
            "note {note:?}"
        );
    }

    // A word merely containing "dnd" is no DND announcement.
    let mut publish = create_test_request(
        rsipstack::sip::Method::Publish,
        "dave",
        None,
        "127.0.0.1",
        None,
    );
    publish.body = r#"<?xml version="1.0" encoding="UTF-8"?><presence xmlns="urn:ietf:params:xml:ns:pidf"><tuple id="presence"><status><basic>open</basic></status><note>odndx</note></tuple></presence>"#.as_bytes().to_vec();
    let (mut tx, _) = create_transaction(publish).await;
    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx,
            TransactionCookie::default(),
        )
        .await?;
    sleep(Duration::from_millis(50)).await;
    assert_eq!(
        server.server_ref.presence_manager.get_state("dave").status,
        PresenceStatus::Idle
    );

    server.stop();
    Ok(())
}

/// RFC 4479/4480 `<dm:person><rpid:activities><rpid:other>dnd</rpid:other>`
/// (as sent by Linphone 6.x) sets DND, and RFC 3903 §4.1 `200 OK` carries
/// `SIP-ETag` + `Expires` (echoing `SIP-If-Match` on modify).
#[tokio::test]
async fn test_presence_e2e_rpid_person_dnd_and_etag() -> Result<()> {
    use rsipstack::sip::HeadersExt;
    let (server, module) = setup_presence_e2e().await?;

    let mut publish = create_test_request(
        rsipstack::sip::Method::Publish,
        "alice",
        None,
        "127.0.0.1",
        None,
    );
    publish
        .headers
        .push(rsipstack::sip::Header::Expires(120.into()));
    publish.body = r#"<?xml version="1.0" encoding="UTF-8"?><presence xmlns="urn:ietf:params:xml:ns:pidf" xmlns:dm="urn:ietf:params:xml:ns:pidf:data-model" xmlns:rpid="urn:ietf:params:xml:ns:pidf:rpid" entity="sip:alice@127.0.0.1"><tuple id="t1"><status><basic>open</basic></status></tuple><dm:person id="p1"><rpid:activities><rpid:other>dnd</rpid:other></rpid:activities></dm:person></presence>"#
        .as_bytes()
        .to_vec();
    let (mut tx, _) = create_transaction(publish).await;
    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx,
            TransactionCookie::default(),
        )
        .await?;
    let resp = tx
        .last_response
        .as_ref()
        .expect("200 OK response must be sent");
    assert_eq!(resp.status_code, rsipstack::sip::StatusCode::OK);
    let etag = resp
        .headers
        .iter()
        .find_map(|h| match h {
            rsipstack::sip::Header::Other(name, value)
                if name.eq_ignore_ascii_case("SIP-ETag") =>
            {
                Some(value.clone())
            }
            _ => None,
        })
        .expect("200 OK to PUBLISH must include SIP-ETag");
    assert!(!etag.is_empty());
    assert_eq!(
        resp.expires_header()
            .and_then(|h| h.value().parse::<u32>().ok()),
        Some(120)
    );
    assert_eq!(
        server.server_ref.presence_manager.get_state("alice").status,
        PresenceStatus::Dnd
    );

    // Follow-up PUBLISH with SIP-If-Match echoes the same SIP-ETag.
    let mut refresh = create_test_request(
        rsipstack::sip::Method::Publish,
        "alice",
        None,
        "127.0.0.1",
        None,
    );
    refresh
        .headers
        .push(rsipstack::sip::Header::Expires(120.into()));
    refresh.headers.push(rsipstack::sip::Header::Other(
        "SIP-If-Match".into(),
        etag.clone(),
    ));
    refresh.body = r#"<?xml version="1.0" encoding="UTF-8"?><presence xmlns="urn:ietf:params:xml:ns:pidf"><tuple id="t1"><status><basic>open</basic></status></tuple></presence>"#
        .as_bytes()
        .to_vec();
    let (mut tx2, _) = create_transaction(refresh).await;
    module
        .on_transaction_begin(
            CancellationToken::new(),
            &mut tx2,
            TransactionCookie::default(),
        )
        .await?;
    let resp2 = tx2
        .last_response
        .as_ref()
        .expect("200 OK response must be sent");
    let echoed = resp2.headers.iter().find_map(|h| match h {
        rsipstack::sip::Header::Other(name, value) if name.eq_ignore_ascii_case("SIP-ETag") => {
            Some(value.clone())
        }
        _ => None,
    });
    assert_eq!(echoed.as_deref(), Some(etag.as_str()));
    assert_eq!(
        server.server_ref.presence_manager.get_state("alice").status,
        PresenceStatus::Idle
    );

    server.stop();
    Ok(())
}

// --- PUBLISH committed-result receipt (core protocol path) ---

/// Records which hook method ran for each publication.
#[derive(Default)]
struct ReceiptProbeHook {
    confirmed: std::sync::atomic::AtomicBool,
    plain_published: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl crate::proxy::presence::PresencePublishHook for ReceiptProbeHook {
    async fn on_publish(
        &self,
        _identity: &str,
        _state: &PresenceState,
        _body: &[u8],
        _source: Option<&rsipstack::transport::SipAddr>,
    ) -> bool {
        self.plain_published
            .store(true, std::sync::atomic::Ordering::SeqCst);
        true
    }

    async fn confirm_publish(
        &self,
        _identity: &str,
        _state: &PresenceState,
        _body: &[u8],
        _source: Option<&rsipstack::transport::SipAddr>,
    ) -> crate::proxy::presence::PresencePublishConfirmation {
        self.confirmed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        crate::proxy::presence::PresencePublishConfirmation {
            response: Some(br#"{"outcome":"committed"}"#.to_vec()),
            consumed: true,
            renew_lease: false,
        }
    }
}

fn publish_request(headers: Vec<rsipstack::sip::Header>) -> rsipstack::sip::Request {
    let mut publish = create_test_request(
        rsipstack::sip::Method::Publish,
        "bob",
        None,
        "127.0.0.1",
        None,
    );
    publish.body = br#"<?xml version="1.0" encoding="UTF-8"?><presence xmlns="urn:ietf:params:xml:ns:pidf"><tuple id="presence"><status><basic>open</basic></status></tuple></presence>"#.to_vec();
    publish.headers.extend(headers);
    publish
}

#[tokio::test]
async fn test_publish_opt_in_runs_confirm_and_skips_mirror() -> Result<()> {
    let (server, module) = setup_presence_e2e().await?;
    let probe = std::sync::Arc::new(ReceiptProbeHook::default());
    server
        .server_ref
        .presence_manager
        .add_publish_hook(probe.clone());

    // Opt-in via the standard Accept negotiation (RFC 3842 MWI pattern) and
    // an authenticated identity: the receipt path must own the publication.
    let publish = publish_request(vec![rsipstack::sip::Header::Accept(
        rsipstack::sip::headers::Accept::new(
            "application/pidf+xml, application/vnd.restsend.presence-result+json",
        ),
    )]);
    let cookie = TransactionCookie::default();
    cookie.set_user(SipUser {
        username: "bob".into(),
        ..Default::default()
    });
    let (mut tx, _) = create_transaction(publish).await;
    let result = module
        .on_transaction_begin(CancellationToken::new(), &mut tx, cookie)
        .await?;
    assert!(matches!(result, ProxyAction::Abort));

    sleep(Duration::from_millis(50)).await;
    assert!(
        probe.confirmed.load(std::sync::atomic::Ordering::SeqCst),
        "opted-in publish must run confirm_publish"
    );
    assert!(
        !probe.plain_published.load(std::sync::atomic::Ordering::SeqCst),
        "the receipt path must not double-run on_publish"
    );
    // consumed=true: the publication is an addon command, never mirrored.
    let state = server.server_ref.presence_manager.get_state("bob");
    assert!(
        matches!(state.status, PresenceStatus::Offline),
        "consumed publication must not mutate the mirror, got {:?}",
        state.status
    );

    server.stop();
    Ok(())
}

#[tokio::test]
async fn test_publish_without_opt_in_keeps_plain_path() -> Result<()> {
    let (server, module) = setup_presence_e2e().await?;
    let probe = std::sync::Arc::new(ReceiptProbeHook::default());
    server
        .server_ref
        .presence_manager
        .add_publish_hook(probe.clone());

    // Authenticated but no Accept opt-in: historical on_publish path.
    let publish = publish_request(vec![]);
    let cookie = TransactionCookie::default();
    cookie.set_user(SipUser {
        username: "bob".into(),
        ..Default::default()
    });
    let (mut tx, _) = create_transaction(publish).await;
    let result = module
        .on_transaction_begin(CancellationToken::new(), &mut tx, cookie)
        .await?;
    assert!(matches!(result, ProxyAction::Abort));

    sleep(Duration::from_millis(50)).await;
    assert!(
        probe.plain_published.load(std::sync::atomic::Ordering::SeqCst),
        "non-opted-in publish must run on_publish"
    );
    assert!(
        !probe.confirmed.load(std::sync::atomic::Ordering::SeqCst),
        "no opt-in means no receipt"
    );

    server.stop();
    Ok(())
}
