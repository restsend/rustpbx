//! Wire-level busy lamp field (RFC 4235).
//!
//! A raw UDP watcher SUBSCRIBEs with `Event: dialog` and receives
//! dialog-info NOTIFYs as the watched identity's call state changes. This is
//! the on-the-wire counterpart of the module-level tests: headers and body
//! are read off real datagrams, not off stored structures.

use anyhow::Result;
use rustpbx::config::MediaProxyMode;
use rustpbx::proxy::cluster_event::EventSource;
use rustpbx::proxy::presence::{PresenceState, PresenceStatus};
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

fn header<'a>(message: &'a str, name: &str) -> Option<&'a str> {
    message
        .split("\r\n\r\n")
        .next()?
        .split("\r\n")
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim())
        })
}

fn body_of(message: &str) -> &str {
    message.split("\r\n\r\n").nth(1).unwrap_or("")
}

/// Answer a NOTIFY with 200 OK so the server stops retransmitting it.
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

/// The dialog-info document version (not the XML declaration's).
fn version_of(body: &str) -> u32 {
    let document = body.split("<dialog-info").nth(1).unwrap_or("");
    document
        .split("version=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .and_then(|version| version.parse().ok())
        .unwrap_or(0)
}

fn dialog_id_of(body: &str) -> Option<&str> {
    let rest = body.split("<dialog id=\"").nth(1)?;
    rest.split('"').next()
}

async fn set_status(
    presence: &rustpbx::proxy::presence::PresenceManager,
    status: PresenceStatus,
) {
    presence
        .update_state(
            "1001",
            PresenceState {
                status,
                ..Default::default()
            },
            &EventSource::Local,
        )
        .await;
}

async fn set_status_for(
    identity: &str,
    presence: &rustpbx::proxy::presence::PresenceManager,
    status: PresenceStatus,
    home: std::net::SocketAddr,
) {
    presence
        .update_state(
            identity,
            PresenceState {
                status,
                ..Default::default()
            },
            &EventSource::Remote(home),
        )
        .await;
}

#[tokio::test]
async fn blf_watcher_receives_dialog_state_on_the_wire() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = Arc::new(E2eTestServer::start_with_presence(MediaProxyMode::All).await?);
    let presence = server.server_ref.presence_manager.clone();
    let realm = server.proxy_addr.ip().to_string();

    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let watcher = socket.local_addr()?;
    socket.connect(server.proxy_addr).await?;

    set_status(&presence, PresenceStatus::Idle).await;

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

    // The immediate NOTIFY is a full-state "no dialog" document.
    let first = read_notify_until(&socket, |_| true).await?;
    assert_eq!(header(&first, "Event"), Some("dialog"));
    assert!(
        header(&first, "Subscription-State").is_some_and(|v| v.starts_with("active;expires=")),
        "NOTIFY must carry an active Subscription-State"
    );
    assert_eq!(header(&first, "Content-Type"), Some("application/dialog-info+xml"));
    let first_body = body_of(&first);
    assert!(first_body.contains("state=\"full\""), "{first_body}");
    assert!(first_body.contains("entity=\"sip:1001@"), "{first_body}");
    assert!(first_body.contains("<dialog id=\"\"/>"), "{first_body}");
    let first_version = version_of(first_body);

    // Ringing: a progressing dialog.
    set_status(&presence, PresenceStatus::Ringing).await;
    let ringing = read_notify_until(&socket, |body| body.contains("progressing")).await?;
    let ringing_body = body_of(&ringing);
    assert!(
        ringing_body.contains("<state event=\"ringing\">progressing</state>"),
        "{ringing_body}"
    );
    let first_version_number = first_version;
    let ringing_version = version_of(ringing_body);
    assert!(
        ringing_version > first_version,
        "version must advance after a state change: {first_version_number} -> {ringing_version}\n--- first ---\n{first_body}\n--- ringing ---\n{ringing_body}"
    );
    let call_dialog = dialog_id_of(ringing_body).expect("ringing renders a dialog id");
    assert!(!call_dialog.is_empty());

    // Busy: the same call, now confirmed — same dialog id.
    set_status(&presence, PresenceStatus::Busy).await;
    let busy = read_notify_until(&socket, |body| body.contains("confirmed")).await?;
    assert_eq!(dialog_id_of(body_of(&busy)), Some(call_dialog));

    // The call ends: back to "no dialog".
    set_status(&presence, PresenceStatus::Idle).await;
    let idle = read_notify_until(&socket, |body| body.contains("<dialog id=\"\"/>")).await?;
    assert!(!body_of(&idle).contains("confirmed"), "{}", body_of(&idle));

    // A business break is not a call: the busy lamp stays dark.
    set_status(&presence, PresenceStatus::Away("lunch".into())).await;
    let away = read_notify_until(&socket, |body| body.contains("<dialog id=\"\"/>")).await?;
    assert!(!body_of(&away).contains("confirmed"), "{}", body_of(&away));
    assert!(
        version_of(body_of(&away)) > version_of(body_of(&idle)),
        "every NOTIFY advances the version"
    );

    server.stop();
    Ok(())
}

/// A watcher subscribed on a node that is NOT the watched identity's home
/// node is served from the remotely sourced state update: the cluster event
/// hub applies a peer's presence broadcast through this very manager entry,
/// and both event packages re-project from it. (The hub's HTTP transport has
/// its own delivery tests; this pins what the receiving node does with it.)
#[tokio::test]
async fn watchers_are_served_from_a_remotely_sourced_state_update() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = Arc::new(E2eTestServer::start_with_presence(MediaProxyMode::All).await?);
    let presence = server.server_ref.presence_manager.clone();
    let realm = server.proxy_addr.ip().to_string();
    // The identity's home node, as the cluster event hub reports it.
    let home: std::net::SocketAddr = "10.9.8.7:5060".parse()?;

    // A busy-lamp watcher and a presence watcher, both on this node.
    let blf = UdpSocket::bind("127.0.0.1:0").await?;
    let blf_addr = blf.local_addr()?;
    blf.connect(server.proxy_addr).await?;
    let pidf = UdpSocket::bind("127.0.0.1:0").await?;
    let pidf_addr = pidf.local_addr()?;
    pidf.connect(server.proxy_addr).await?;

    blf.send(
        subscribe_request(blf_addr, &realm, "1003", 3600, "dialog", "r1s2t3", 1).as_bytes(),
    )
    .await?;
    assert!(read_response(&blf).await?.starts_with("SIP/2.0 200"));
    read_notify_until(&blf, |body| body.contains("<dialog id=\"\"/>")).await?;

    pidf
        .send(
            subscribe_request(pidf_addr, &realm, "1003", 3600, "presence", "r4s5t6", 1).as_bytes(),
        )
        .await?;
    assert!(read_response(&pidf).await?.starts_with("SIP/2.0 200"));

    // The notify loop sends to watchers one after another and waits for each
    // response, so the presence watcher is acknowledged from the background —
    // a socket nobody reads would stall the loop for its whole timeout.
    let pidf_bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let drain_log = pidf_bodies.clone();
    let drainer = tokio::spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        while let Ok(size) = pidf.recv(&mut buf).await {
            let text = String::from_utf8_lossy(&buf[..size]).to_string();
            if text.starts_with("NOTIFY ") {
                let _ = pidf.send(ok_for(&text).as_bytes()).await;
                drain_log
                    .lock()
                    .unwrap()
                    .push(body_of(&text).to_string());
            }
        }
    });

    // The home node reports the identity ringing: the busy-lamp watcher
    // sees a progressing dialog. (One update at a time: the notify loop sends
    // the state current at processing time, so two back-to-back updates would
    // legitimately coalesce into the latest one.)
    set_status_for("1003", &presence, PresenceStatus::Ringing, home).await;
    let ringing = read_notify_until(&blf, |body| body.contains("progressing")).await?;
    assert_eq!(header(&ringing, "Event"), Some("dialog"));

    // The presence package is re-projected from the same remotely sourced
    // update, on the wire.
    crate::common::wait::wait_until(TIMEOUT, || {
        let seen = pidf_bodies.clone();
        async move {
            seen.lock()
                .unwrap()
                .iter()
                .any(|body| body.contains("<presence"))
        }
    })
    .await
    .expect("presence watcher saw no NOTIFY");

    // The call ends on the home node: back to "no dialog".
    set_status_for("1003", &presence, PresenceStatus::Idle, home).await;
    let idle = read_notify_until(&blf, |body| body.contains("<dialog id=\"\"/>")).await?;
    assert!(
        version_of(body_of(&idle)) > version_of(body_of(&ringing)),
        "every NOTIFY advances the version"
    );

    drainer.abort();
    server.stop();
    Ok(())
}

#[tokio::test]
async fn blf_unsubscribe_ends_the_subscription() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = Arc::new(E2eTestServer::start_with_presence(MediaProxyMode::All).await?);
    let presence = server.server_ref.presence_manager.clone();
    let realm = server.proxy_addr.ip().to_string();

    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let watcher = socket.local_addr()?;
    socket.connect(server.proxy_addr).await?;

    set_status(&presence, PresenceStatus::Idle).await;
    socket
        .send(
            subscribe_request(watcher, &realm, "1002", 3600, "dialog", "d4e5f6", 1).as_bytes(),
        )
        .await?;
    let response = read_response(&socket).await?;
    assert!(response.starts_with("SIP/2.0 200"), "{response}");
    read_notify_until(&socket, |_| true).await?;
    assert_eq!(presence.get_dialog_subscribers("1002").len(), 1);

    // In-dialog SUBSCRIBE with Expires: 0 (same Call-ID and From tag).
    let call_id = format!("blf-d4e5f6@{watcher}");
    let unsubscribe = format!(
        "SUBSCRIBE sip:1002@{realm} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {watcher};branch=z9hG4bK-d4e5f7;rport\r\n\
         Max-Forwards: 70\r\n\
         From: <sip:watcher@{realm}>;tag=blf-d4e5f6\r\n\
         To: <sip:1002@{realm}>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 2 SUBSCRIBE\r\n\
         Contact: <sip:watcher@{watcher}>\r\n\
         Expires: 0\r\n\
         Event: dialog\r\n\
         Content-Length: 0\r\n\r\n"
    );
    socket.send(unsubscribe.as_bytes()).await?;
    let response = read_response(&socket).await?;
    assert!(response.starts_with("SIP/2.0 200"), "{response}");

    // A later state change reaches no dialog watcher.
    set_status(&presence, PresenceStatus::Ringing).await;
    let mut buf = vec![0u8; 16 * 1024];
    let stray = tokio::time::timeout(Duration::from_millis(600), socket.recv(&mut buf)).await;
    assert!(
        stray.is_err(),
        "an unsubscribed watcher must not be notified any more: {:?}",
        stray.map(|r| String::from_utf8_lossy(&buf[..r.unwrap_or(0)]).to_string())
    );
    assert!(presence.get_dialog_subscribers("1002").is_empty());

    server.stop();
    Ok(())
}
