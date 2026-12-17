//! Wire lint: the PBX must not put X-* custom headers on the SIP wire for
//! plain flows (AGENTS.md §五 red line). Coverage = the PBX's outbound
//! surfaces captured by TestUa: the callee's incoming INVITE, the caller's
//! 1xx and 200 OK, both REGISTER 200 OKs, and — for the mid-dialog faces —
//! every in-dialog request the PBX sends (re-INVITE, BYE, NOTIFY, INFO,
//! UPDATE), plus the INVITE a REFER originates. See
//! `docs/x-header-inventory.md` for the full inventory.
//!
//! The allow-list below is intentionally EMPTY: a plain P2P call must carry
//! zero X-* headers in either direction. Extend it only with a removal plan
//! recorded in the inventory doc.

use anyhow::Result;
use rustpbx::config::MediaProxyMode;
use std::sync::Arc;
use std::time::Duration;

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::rtp_utils::RtpReceiver;
use crate::common::test_helpers::make_sdp;
use crate::common::test_ua::{TestUa, TestUaEvent};
use crate::common::wait::wait_for_value;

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

/// Register `ua`, place a call to `callee`, have `callee` answer it, and
/// return both dialog ids. The shared prefix of every lint scenario.
async fn established_call(
    caller: &TestUa,
    callee: &TestUa,
) -> Result<(rsipstack::dialog::DialogId, rsipstack::dialog::DialogId)> {
    caller.register().await?;
    callee.register().await?;
    let caller_receiver = RtpReceiver::bind(0).await?;
    let callee_receiver = RtpReceiver::bind(0).await?;
    let caller_sdp = make_sdp(caller_receiver.port()?);
    let callee_sdp = make_sdp(callee_receiver.port()?);

    let caller_handle = tokio::spawn({
        let caller = caller.clone();
        async move { caller.make_call("bob", Some(caller_sdp)).await }
    });
    let callee_dialog = wait_for_value(Duration::from_secs(10), || {
        let callee = callee.clone();
        let sdp = callee_sdp.clone();
        async move {
            for event in callee.process_dialog_events().await.ok()? {
                if let TestUaEvent::IncomingCall(id, _) = event {
                    callee.answer_call(&id, Some(sdp)).await.ok()?;
                    return Some(id);
                }
            }
            None
        }
    })
    .await
    .expect("callee should receive the call");
    let caller_dialog = tokio::time::timeout(Duration::from_secs(5), caller_handle)
        .await
        .ok()
        .and_then(|r| r.ok())
        .and_then(|r| r.ok())
        .expect("call should be established");
    Ok((caller_dialog, callee_dialog))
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
    let (alice_id, bob_dialog) = established_call(&alice, &bob).await?;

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

/// Mid-dialog outbound faces: the re-INVITEs the PBX relays between the
/// legs (codec renegotiation, hold/unhold) and the BYE it relays when one
/// side hangs up. Bypass media (`Auto` with two UDP UAs) so the hold
/// propagates as a re-INVITE rather than hold music.
#[tokio::test]
async fn wire_lint_mid_dialog_requests_carry_no_custom_headers() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::Auto).await?);
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = Arc::new(server.create_ua("bob").await?);
    let (alice_id, bob_dialog) = established_call(&alice, &bob).await?;

    // Renegotiation from the caller: the PBX re-INVITEs the callee.
    let new_port = RtpReceiver::bind(0).await?.port()?;
    alice
        .send_reinvite(&alice_id, Some(make_sdp(new_port)))
        .await?;
    // Hold from the callee: the PBX re-INVITEs the caller with sendonly.
    let held = make_sdp(new_port).replace("sendrecv", "sendonly");
    bob.send_reinvite(&bob_dialog, Some(held)).await?;
    // Let the relayed requests land before tearing the call down.
    wait_for_value(Duration::from_secs(5), || {
        let (alice, bob) = (alice.clone(), bob.clone());
        async move {
            let a = alice.in_dialog_request_all_headers("INVITE").await.len();
            let b = bob.in_dialog_request_all_headers("INVITE").await.len();
            (a >= 1 && b >= 1).then_some(())
        }
    })
    .await
    .expect("both legs should have received a relayed re-INVITE");

    alice.hangup(&alice_id).await.ok();
    let byes = wait_for_value(Duration::from_secs(5), || {
        let bob = bob.clone();
        async move {
            let byes = bob.in_dialog_request_all_headers("BYE").await;
            (!byes.is_empty()).then_some(byes)
        }
    })
    .await
    .unwrap_or_default();
    // A short settle so a duplicate relayed BYE (if any) would also land.
    tokio::time::sleep(Duration::from_millis(80)).await;
    server.stop();
    assert!(!byes.is_empty(), "callee should receive the relayed BYE");
    // Each BYE request carries exactly one Via header: the Via count is the
    // request count.
    let via_count = bob
        .in_dialog_request_all_headers("BYE")
        .await
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("Via"))
        .count();
    assert_eq!(via_count, 1, "callee must receive exactly one relayed BYE");

    let mut offenders = Vec::new();
    for ua in [&alice, &bob] {
        for method in ["INVITE", "BYE", "NOTIFY", "INFO", "UPDATE"] {
            offenders.extend(x_offenders(&ua.in_dialog_request_all_headers(method).await));
        }
    }
    assert!(
        offenders.is_empty(),
        "PBX emitted X-* custom headers on mid-dialog requests: {offenders:?}\n\
         classify it in docs/x-header-inventory.md; extend ALLOWED_X_HEADERS \
         only with a recorded removal plan"
    );
    Ok(())
}

/// REFER flow outbound faces: the INVITE the PBX originates toward the
/// transfer target, and the NOTIFYs it sends to the transferor.
#[tokio::test]
async fn wire_lint_refer_flow_carries_no_custom_headers() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let mut config =
        crate::common::test_helpers::test_proxy_config(portpicker::pick_unused_port().unwrap());
    config.media_proxy = MediaProxyMode::All;
    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users {
        user.is_support_webrtc = false;
    }
    let server = Arc::new(
        E2eTestServer::start_with_inject(
            config,
            E2eTestServerInject {
            realtime_presets: None,
                bans: None,
                queue_enricher: None,
                users,
                ..Default::default()
            },
        )
        .await?,
    );
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = Arc::new(server.create_ua("bob").await?);
    let charlie = Arc::new(server.create_ua("charlie").await?);
    charlie.register().await?;
    let (alice_id, bob_dialog) = established_call(&alice, &bob).await?;
    // The caller must answer the re-INVITE that anchors the new target.
    alice.set_answer_sdp(&alice_id, &make_sdp(40000)).await;

    let target = format!("sip:charlie@127.0.0.1:{}", charlie.local_port());
    assert_eq!(bob.send_refer(&bob_dialog, &target).await?, 202);

    let target_dialog = wait_for_value(Duration::from_secs(5), || {
        let charlie = charlie.clone();
        async move {
            for event in charlie.process_dialog_events().await.ok()? {
                if let TestUaEvent::IncomingCall(id, _) = event {
                    charlie.answer_call(&id, Some(make_sdp(40001))).await.ok()?;
                    return Some(id);
                }
            }
            None
        }
    })
    .await
    .expect("transfer target should receive the originated INVITE");
    wait_for_value(Duration::from_secs(5), || {
        let bob = bob.clone();
        async move {
            let notifies = bob.in_dialog_request_all_headers("NOTIFY").await;
            (notifies.len() >= 2).then_some(())
        }
    })
    .await
    .expect("transferor should receive the NOTIFY sequence");
    server.stop();

    let mut offenders = Vec::new();
    offenders.extend(x_offenders(&charlie.incoming_invite_all_headers(&target_dialog).await));
    offenders.extend(x_offenders(&bob.in_dialog_request_all_headers("NOTIFY").await));
    for ua in [&alice, &bob, &charlie] {
        for method in ["INVITE", "BYE", "NOTIFY", "INFO", "UPDATE"] {
            offenders.extend(x_offenders(&ua.in_dialog_request_all_headers(method).await));
        }
    }
    assert!(
        offenders.is_empty(),
        "PBX emitted X-* custom headers on the REFER flow: {offenders:?}\n\
         classify it in docs/x-header-inventory.md; extend ALLOWED_X_HEADERS \
         only with a recorded removal plan"
    );
    Ok(())
}
