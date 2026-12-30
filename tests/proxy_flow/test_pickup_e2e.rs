//! Call pickup: the directed pickup feature code (`[proxy] pickup_prefix`)
//! and BLF pickup (`INVITE` with `Replaces` naming the ringing dialog).
//!
//! alice calls bob; while bob's phone rings, charlie takes the call. alice is
//! answered and talks to charlie, bob's phone stops ringing, and when one side
//! hangs up the other is released.

use anyhow::Result;
use rsipstack::dialog::DialogId;
use rustpbx::config::MediaProxyMode;
use rustpbx::proxy::active_call_registry::ActiveProxyCallStatus;
use rustpbx::proxy::pickup::is_ringing_outgoing_dialog;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::rtp_utils::RtpReceiver;
use crate::common::test_helpers::{make_sdp, test_proxy_config};
use crate::common::test_ua::{TestUa, TestUaEvent};
use crate::common::wait::{wait_for_value, wait_until};

async fn server() -> Result<Arc<E2eTestServer>> {
    let mut cfg = test_proxy_config(15063);
    cfg.media_proxy = MediaProxyMode::All;
    cfg.pickup_prefix = Some("**".to_string());
    Ok(Arc::new(
        E2eTestServer::start_with_inject(cfg, E2eTestServerInject::default()).await?,
    ))
}

async fn sdp() -> Result<String> {
    let receiver = RtpReceiver::bind(0).await?;
    Ok(make_sdp(receiver.port()?))
}

/// alice calls bob and bob's phone rings (180, never answered). Returns
/// alice's pending call and bob's side of the ringing dialog, once the PBX
/// has processed the 180 and the call can be picked up.
async fn alice_rings_bob(
    server: &E2eTestServer,
    alice: &Arc<TestUa>,
    bob: &TestUa,
) -> Result<(JoinHandle<Result<DialogId>>, DialogId)> {
    let offer = sdp().await?;
    let call = tokio::spawn({
        let alice = alice.clone();
        async move { alice.make_call("bob", Some(offer)).await }
    });
    let id = wait_for_event(bob, "bob's phone to get the call", |event| match event {
        TestUaEvent::IncomingCall(id, _) => Some(id.clone()),
        _ => None,
    })
    .await?;
    bob.send_ringing(&id, None).await?;
    wait_until(Duration::from_secs(5), || async {
        server
            .get_active_calls()
            .iter()
            .any(|entry| entry.status == ActiveProxyCallStatus::Ringing)
            && is_ringing_outgoing_dialog(
                &server.server_ref.dialog_layer,
                &id.call_id,
                &id.local_tag,
                &id.remote_tag,
            )
    })
    .await
    .expect("the PBX must see bob ringing within 5s");
    Ok((call, id))
}

/// The first event of `ua` that `select` maps to a value.
async fn wait_for_event<T>(
    ua: &TestUa,
    what: &str,
    select: impl Fn(&TestUaEvent) -> Option<T>,
) -> Result<T> {
    wait_for_value(Duration::from_secs(8), || async {
        match ua.process_dialog_events().await {
            Ok(events) => events.iter().find_map(&select).map(Ok),
            Err(error) => Some(Err(error)),
        }
    })
    .await
    .map_err(|()| anyhow::anyhow!("timed out waiting for {what}"))?
}

async fn wait_for(ua: &TestUa, what: &str, matches: impl Fn(&TestUaEvent) -> bool) -> Result<()> {
    wait_for_event(ua, what, |event| matches(event).then_some(())).await
}

/// charlie's pickup is answered, alice's call is answered, bob stops ringing,
/// and charlie hanging up releases alice.
async fn assert_picked_up(
    alice: &TestUa,
    bob: &TestUa,
    charlie: &TestUa,
    alice_call: JoinHandle<Result<DialogId>>,
    charlie_call: Result<DialogId>,
) -> Result<()> {
    let charlie_dialog = charlie_call.expect("the pickup call must be answered");
    let alice_dialog = tokio::time::timeout(Duration::from_secs(10), alice_call)
        .await
        .expect("alice must be answered by the pickup")??;
    wait_for(bob, "bob's ringing to stop", |event| {
        matches!(event, TestUaEvent::CallTerminated(..))
    })
    .await?;

    charlie.hangup(&charlie_dialog).await?;
    wait_for(
        alice,
        "alice to be released after charlie hung up",
        |event| matches!(event, TestUaEvent::CallTerminated(id) if *id == alice_dialog),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn directed_pickup_feature_code_takes_the_ringing_call() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = server().await?;
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = server.create_ua("bob").await?;
    let charlie = server.create_ua("charlie").await?;

    let (alice_call, _) = alice_rings_bob(&server, &alice, &bob).await?;
    let charlie_call = charlie.make_call("**bob", Some(sdp().await?)).await;
    assert_picked_up(&alice, &bob, &charlie, alice_call, charlie_call).await?;

    server.stop();
    Ok(())
}

#[tokio::test]
async fn blf_pickup_replaces_the_ringing_dialog() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = server().await?;
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = server.create_ua("bob").await?;
    let charlie = server.create_ua("charlie").await?;

    let (alice_call, bob_dialog) = alice_rings_bob(&server, &alice, &bob).await?;
    // The dialog the PBX dialed toward bob: From = PBX (bob's remote tag),
    // To = bob (bob's local tag).
    let replaces = format!(
        "{};to-tag={};from-tag={}",
        bob_dialog.call_id, bob_dialog.local_tag, bob_dialog.remote_tag
    );
    let charlie_call = charlie
        .make_call_with_headers(
            "bob",
            Some(sdp().await?),
            vec![("Replaces".into(), replaces)],
        )
        .await;
    assert_picked_up(&alice, &bob, &charlie, alice_call, charlie_call).await?;

    server.stop();
    Ok(())
}

#[tokio::test]
async fn pickup_with_nothing_ringing_is_rejected() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = server().await?;
    let charlie = server.create_ua("charlie").await?;
    let _bob = server.create_ua("bob").await?;

    let err = charlie
        .make_call("**bob", Some(sdp().await?))
        .await
        .expect_err("nothing rings at bob");
    assert!(err.to_string().contains("404"), "expected 404, got: {err}");

    server.stop();
    Ok(())
}

#[tokio::test]
async fn caller_hanging_up_releases_the_picker() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = server().await?;
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = server.create_ua("bob").await?;
    let charlie = server.create_ua("charlie").await?;

    let (alice_call, _) = alice_rings_bob(&server, &alice, &bob).await?;
    let charlie_dialog = charlie
        .make_call("**bob", Some(sdp().await?))
        .await
        .expect("the pickup call must be answered");
    let alice_dialog = tokio::time::timeout(Duration::from_secs(10), alice_call)
        .await
        .expect("alice must be answered by the pickup")??;

    alice.hangup(&alice_dialog).await?;
    wait_for(
        &charlie,
        "charlie to be released after alice hung up",
        |event| matches!(event, TestUaEvent::CallTerminated(id) if *id == charlie_dialog),
    )
    .await?;

    server.stop();
    Ok(())
}
