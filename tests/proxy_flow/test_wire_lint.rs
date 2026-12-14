//! Wire lint: the PBX must not put X-* custom headers on the SIP wire for
//! plain flows (AGENTS.md §五 red line). Coverage = the PBX's outbound
//! surfaces captured by TestUa: the callee's incoming INVITE, the caller's
//! 1xx and 200 OK, and both REGISTER 200 OKs. See
//! `docs/x-header-inventory.md` for the full inventory; gaps (BYE / ACK /
//! re-INVITE / REFER) are documented there too.
//!
//! The allow-list below is intentionally EMPTY: a plain P2P call must carry
//! zero X-* headers in either direction. Extend it only with a removal plan
//! recorded in the inventory doc.

use anyhow::Result;
use rustpbx::config::MediaProxyMode;
use std::sync::Arc;
use std::time::Duration;

use crate::common::e2e_test_server::E2eTestServer;use crate::common::rtp_utils::RtpReceiver;
use crate::common::test_helpers::make_sdp;
use crate::common::test_ua::TestUaEvent;

/// Headers the PBX is still allowed to put on the wire for the flows this
/// suite exercises. Empty by design — shrink-to-zero is the C-series goal.
const ALLOWED_X_HEADERS: &[&str] = &[];

fn x_offenders(headers: &[(String, String)]) -> Vec<String> {
    headers
        .iter()
        .map(|(name, _)| name.clone())
        .filter(|name| {
            name.to_ascii_lowercase().starts_with("x-")
                && !ALLOWED_X_HEADERS
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(name))
        })
        .collect()
}

#[tokio::test]
async fn wire_lint_basic_call_carries_no_custom_headers() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::All).await?);
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = Arc::new(server.create_ua("bob").await?);

    // REGISTER 200 surface (the phone-auth token injector's X-Agent-Token
    // lives here when wired; the plain test server has no injector). Awaiting
    // the 200 OKs also settles both registrations before the call.
    alice.register().await?;
    bob.register().await?;

    let caller_receiver = RtpReceiver::bind(0).await?;
    let callee_receiver = RtpReceiver::bind(0).await?;
    let caller_sdp = make_sdp(caller_receiver.port()?);
    let callee_sdp = make_sdp(callee_receiver.port()?);

    let caller = tokio::spawn({
        let a = alice.clone();
        let sdp = caller_sdp.clone();
        async move { a.make_call("bob", Some(sdp)).await }
    });

    let bob_dialog = crate::common::wait::wait_for_value(Duration::from_secs(10), || {
        let bob = bob.clone();
        let sdp = callee_sdp.clone();
        async move {
            let events = bob.process_dialog_events().await.ok()?;
            for event in events {
                if let TestUaEvent::IncomingCall(id, _) = event {
                    bob.answer_call(&id, Some(sdp)).await.ok()?;
                    return Some(id);
                }
            }
            None
        }
    })
    .await
    .expect("Bob should receive the call");

    let alice_id = match tokio::time::timeout(Duration::from_secs(5), caller).await {
        Ok(Ok(Ok(id))) => Some(id),
        _ => None,
    };
    let alice_id = alice_id.expect("Call should be established");

    // The PBX's outbound surfaces this suite captures. Every one of them
    // must be X-*-free for a plain call.
    let mut offenders = Vec::new();
    offenders.extend(x_offenders(&alice.register_response_headers().await));
    offenders.extend(x_offenders(&bob.register_response_headers().await));
    offenders.extend(x_offenders(&bob.incoming_invite_all_headers(&bob_dialog).await));
    offenders.extend(x_offenders(&alice.provisional_all_headers().await));
    offenders.extend(x_offenders(&alice.answer_all_headers(&alice_id).await));

    alice.hangup(&alice_id).await.ok();
    server.stop();

    assert!(
        offenders.is_empty(),
        "PBX emitted X-* custom headers on the wire: {offenders:?}\n\
         classify it in docs/x-header-inventory.md; extend ALLOWED_X_HEADERS \
         only with a recorded removal plan"
    );
    Ok(())
}
