//! Wire-level busy lamp field (RFC 4235).
//!
//! A raw UDP watcher SUBSCRIBEs with `Event: dialog`. The package is opt-in
//! (`[proxy] dialog_events`): while on, the SUBSCRIBE is accepted with
//! `Allow-Events` and an immediate full-state NOTIFY; while off it is
//! answered `489 Bad Event`. Live-call dialog documents are produced by the
//! session lifecycle (see dialog_event.rs and its module tests).

use anyhow::Result;
use rustpbx::config::MediaProxyMode;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;

use crate::common::e2e_test_server::E2eTestServer;

const TIMEOUT: Duration = Duration::from_secs(5);

fn subscribe_request(
    watcher: std::net::SocketAddr,
    realm: &str,
    target: &str,
    expires: u32,
    event: &str,
    branch: &str,
    cseq: u32,
) -> String {
    format!(
        "SUBSCRIBE sip:{target}@{realm} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {watcher};branch=z9hG4bK-{branch};rport\r\n\
         Max-Forwards: 70\r\n\
         From: <sip:watcher@{realm}>;tag=blf-{branch}\r\n\
         To: <sip:{target}@{realm}>\r\n\
         Call-ID: blf-{branch}@{watcher}\r\n\
         CSeq: {cseq} SUBSCRIBE\r\n\
         Contact: <sip:watcher@{watcher}>\r\n\
         Expires: {expires}\r\n\
         Event: {event}\r\n\
         Accept: application/dialog-info+xml\r\n\
         Content-Length: 0\r\n\r\n"
    )
}

fn ok_for(notify: &str) -> String {
    let via = header(notify, "Via").unwrap_or_default().to_string();
    let from = header(notify, "From").unwrap_or_default().to_string();
    let to = header(notify, "To").unwrap_or_default().to_string();
    let call_id = header(notify, "Call-ID").unwrap_or_default().to_string();
    let cseq = header(notify, "CSeq").unwrap_or_default().to_string();
    let to = if to.contains("tag=") {
        to
    } else {
        format!("{to};tag=blf-watch")
    };
    format!(
        "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\n\
         Call-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
    )
}

/// Read datagrams until a final response to the SUBSCRIBE arrives.
async fn read_response(socket: &UdpSocket) -> Result<String> {
    let mut buf = vec![0u8; 16 * 1024];
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            anyhow::bail!("timed out waiting for the SUBSCRIBE response");
        }
        let size = tokio::time::timeout(left, socket.recv(&mut buf)).await??;
        let text = String::from_utf8_lossy(&buf[..size]).to_string();
        if text.starts_with("SIP/2.0 ") {
            return Ok(text);
        }
    }
}

/// Read datagrams until a NOTIFY whose body satisfies `want` arrives. Every
/// NOTIFY on the way is acknowledged (stops retransmissions).
async fn read_notify_until(socket: &UdpSocket, want: impl Fn(&str) -> bool) -> Result<String> {
    let mut buf = vec![0u8; 16 * 1024];
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            anyhow::bail!("timed out waiting for the expected NOTIFY");
        }
        let size = tokio::time::timeout(left, socket.recv(&mut buf)).await??;
        let text = String::from_utf8_lossy(&buf[..size]).to_string();
        if text.starts_with("NOTIFY ") {
            socket.send(ok_for(&text).as_bytes()).await?;
            if want(body_of(&text)) {
                return Ok(text);
            }
        }
    }
}

fn header<'a>(message: &'a str, name: &str) -> Option<&'a str> {
    let lower = name.to_ascii_lowercase();
    message.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(&lower).then(|| value.trim())
    })
}

fn body_of(message: &str) -> &str {
    message
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or("")
}

async fn blf_server() -> Result<Arc<E2eTestServer>> {
    // The package is runtime-switchable: start the server with the flag off
    // (the default) and turn it on through the same knob a config reload uses.
    let server = Arc::new(E2eTestServer::start_with_presence(MediaProxyMode::All).await?);
    server
        .server_ref
        .presence_manager
        .dialog_events()
        .set_configured(true);
    Ok(server)
}

/// While the package is on: the SUBSCRIBE is accepted, advertises the served
/// packages, and the immediate full-state NOTIFY describes an idle line.
#[tokio::test]
async fn dialog_subscribe_is_accepted_and_advertises_the_packages() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = blf_server().await?;
    let realm = server.proxy_addr.ip().to_string();

    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let watcher = socket.local_addr()?;
    socket.connect(server.proxy_addr).await?;

    socket
        .send(
            subscribe_request(watcher, &realm, "1001", 3600, "dialog", "a1b2c3", 1).as_bytes(),
        )
        .await?;

    let response = read_response(&socket).await?;
    assert!(
        response.starts_with("SIP/2.0 200"),
        "SUBSCRIBE must be accepted, got: {response}"
    );
    assert_eq!(header(&response, "Expires"), Some("3600"));
    assert_eq!(
        header(&response, "Allow-Events"),
        Some("presence, dialog, message-summary")
    );

    let first = read_notify_until(&socket, |_| true).await?;
    assert_eq!(header(&first, "Event"), Some("dialog"));
    assert!(
        header(&first, "Subscription-State").is_some_and(|v| v.starts_with("active;expires=")),
        "NOTIFY must carry an active Subscription-State"
    );
    assert_eq!(
        header(&first, "Content-Type"),
        Some("application/dialog-info+xml")
    );
    assert!(header(&first, "Allow-Events").is_some(), "NOTIFY advertises Allow-Events");
    let body = body_of(&first);
    assert!(body.contains("state=\"full\""), "{body}");
    assert!(body.contains("entity=\"sip:1001@"), "{body}");
    // No live call: the document carries no dialog entries — lamps are dark.
    assert!(!body.contains("<dialog id="), "{body}");

    server.stop();
    Ok(())
}

/// While the package is off (the default), `Event: dialog` is refused with
/// `489 Bad Event` and the response still advertises the served packages.
#[tokio::test]
async fn dialog_subscribe_is_refused_while_the_package_is_off() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = Arc::new(E2eTestServer::start_with_presence(MediaProxyMode::All).await?);
    let realm = server.proxy_addr.ip().to_string();

    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let watcher = socket.local_addr()?;
    socket.connect(server.proxy_addr).await?;

    socket
        .send(
            subscribe_request(watcher, &realm, "1001", 3600, "dialog", "b2c3d4", 1).as_bytes(),
        )
        .await?;

    let response = read_response(&socket).await?;
    assert!(
        response.starts_with("SIP/2.0 489"),
        "an off package must be refused, got: {response}"
    );
    assert_eq!(
        header(&response, "Allow-Events"),
        Some("presence, message-summary"),
        "the 489 advertises what IS served"
    );

    server.stop();
    Ok(())
}

/// A SUBSCRIBE whose `Accept` excludes the dialog-info body type is answered
/// `406 Not Acceptable` with the expected MIME type (RFC 6665 §3.1.3).
#[tokio::test]
async fn dialog_subscribe_without_a_compatible_accept_is_not_acceptable() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = blf_server().await?;
    let realm = server.proxy_addr.ip().to_string();

    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let watcher = socket.local_addr()?;
    socket.connect(server.proxy_addr).await?;

    socket
        .send(
            subscribe_request(watcher, &realm, "1001", 3600, "dialog", "c3d4e5", 1)
                .replace(
                    "Accept: application/dialog-info+xml",
                    "Accept: application/pidf+xml",
                )
                .as_bytes(),
        )
        .await?;

    let response = read_response(&socket).await?;
    assert!(
        response.starts_with("SIP/2.0 406"),
        "an incompatible Accept must be refused, got: {response}"
    );
    assert_eq!(
        header(&response, "Accept"),
        Some("application/dialog-info+xml")
    );

    server.stop();
    Ok(())
}

/// A SUBSCRIBE inside a dialog: `To` carries the tag the server answered
/// with (or one it never handed out). No `Accept`: the package default.
fn refresh_request(
    watcher: std::net::SocketAddr,
    realm: &str,
    target: &str,
    event: &str,
    branch: &str,
    to_tag: &str,
    cseq: u32,
) -> String {
    format!(
        "SUBSCRIBE sip:{target}@{realm} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {watcher};branch=z9hG4bK-{branch}-{cseq};rport\r\n\
         Max-Forwards: 70\r\n\
         From: <sip:watcher@{realm}>;tag=blf-{branch}\r\n\
         To: <sip:{target}@{realm}>;tag={to_tag}\r\n\
         Call-ID: blf-{branch}@{watcher}\r\n\
         CSeq: {cseq} SUBSCRIBE\r\n\
         Contact: <sip:watcher@{watcher}>\r\n\
         Expires: 600\r\n\
         Event: {event}\r\n\
         Content-Length: 0\r\n\r\n"
    )
}

/// A refresh for a subscription the server does not know (it restarted
/// since) is answered `481`, so the phone subscribes anew at once
/// (RFC 6665 §4.1.2.2); a `500` would leave its lamps dark until expiry.
#[tokio::test]
async fn refresh_of_an_unknown_subscription_is_answered_481() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = blf_server().await?;
    let realm = server.proxy_addr.ip().to_string();

    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let watcher = socket.local_addr()?;
    socket.connect(server.proxy_addr).await?;

    for (event, branch) in [
        ("dialog", "gone-dlg"),
        ("presence", "gone-pres"),
        ("message-summary", "gone-mwi"),
    ] {
        socket
            .send(
                refresh_request(watcher, &realm, "1001", event, branch, "never-issued", 2)
                    .as_bytes(),
            )
            .await?;
        let response = read_response(&socket).await?;
        assert!(
            response.starts_with("SIP/2.0 481"),
            "{event}: an unknown subscription must be answered 481, got: {response}"
        );
        assert_eq!(header(&response, "CSeq"), Some("2 SUBSCRIBE"));
    }

    server.stop();
    Ok(())
}

/// The refresh of a known subscription is still accepted in its dialog.
#[tokio::test]
async fn refresh_of_a_known_subscription_is_accepted() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = blf_server().await?;
    let realm = server.proxy_addr.ip().to_string();

    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let watcher = socket.local_addr()?;
    socket.connect(server.proxy_addr).await?;

    socket
        .send(
            subscribe_request(watcher, &realm, "1001", 3600, "dialog", "known1", 1).as_bytes(),
        )
        .await?;
    let response = read_response(&socket).await?;
    assert!(response.starts_with("SIP/2.0 200"), "{response}");
    let to_tag = header(&response, "To")
        .and_then(|to| to.split(";tag=").nth(1))
        .map(|tag| tag.split(';').next().unwrap_or(tag).to_string())
        .expect("the 200 OK carries the dialog's To tag");
    read_notify_until(&socket, |_| true).await?;

    socket
        .send(refresh_request(watcher, &realm, "1001", "dialog", "known1", &to_tag, 2).as_bytes())
        .await?;
    let refresh = loop {
        let message = read_response_or_notify(&socket).await?;
        if message.starts_with("SIP/2.0 ") {
            break message;
        }
    };
    assert!(
        refresh.starts_with("SIP/2.0 200"),
        "a known subscription's refresh must be accepted, got: {refresh}"
    );
    assert_eq!(header(&refresh, "Expires"), Some("600"));

    server.stop();
    Ok(())
}

/// The next SIP message, acknowledging a NOTIFY on the way.
async fn read_response_or_notify(socket: &UdpSocket) -> Result<String> {
    let mut buf = vec![0u8; 16 * 1024];
    let size = tokio::time::timeout(TIMEOUT, socket.recv(&mut buf)).await??;
    let text = String::from_utf8_lossy(&buf[..size]).to_string();
    if text.starts_with("NOTIFY ") {
        socket.send(ok_for(&text).as_bytes()).await?;
    }
    Ok(text)
}
