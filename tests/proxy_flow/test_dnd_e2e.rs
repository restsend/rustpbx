//! Do-Not-Disturb presence and `[proxy] dnd_action`.
//!
//! With `dnd_action = "busy"` a direct call to an extension in DND fails with
//! 486 Busy Here without ringing the phone; with the default `ignore` the
//! phone rings as usual.

use crate::common::wait::wait_for_value;
use anyhow::Result;
use rustpbx::config::{DndAction, MediaProxyMode};
use rustpbx::proxy::cluster_event::EventSource;
use rustpbx::proxy::presence::{PresenceState, PresenceStatus};
use std::sync::Arc;
use std::time::Duration;

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::rtp_utils::RtpReceiver;
use crate::common::test_helpers::{make_sdp, test_proxy_config};
use crate::common::test_ua::TestUaEvent;

async fn server_with(dnd_action: DndAction) -> Result<Arc<E2eTestServer>> {
    let mut cfg = test_proxy_config(15062);
    cfg.media_proxy = MediaProxyMode::All;
    cfg.dnd_action = dnd_action;
    Ok(Arc::new(
        E2eTestServer::start_with_inject(cfg, E2eTestServerInject::default()).await?,
    ))
}

async fn set_dnd(server: &E2eTestServer, user: &str) {
    server
        .server_ref
        .presence_manager
        .update_state(
            user,
            PresenceState {
                status: PresenceStatus::Dnd,
                ..Default::default()
            },
            &EventSource::Local,
        )
        .await;
}

#[tokio::test]
async fn dnd_busy_rejects_without_ringing() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = server_with(DndAction::Busy).await?;
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = server.create_ua("bob").await?;
    set_dnd(&server, "bob").await;

    let receiver = RtpReceiver::bind(0).await?;
    let sdp = make_sdp(receiver.port()?);
    let result = tokio::time::timeout(Duration::from_secs(10), alice.make_call("bob", Some(sdp)))
        .await
        .expect("a DND reject must not wait for a ring timeout");
    let err = result.expect_err("a call to a DND extension must fail");
    assert!(err.to_string().contains("486"), "expected 486, got: {err}");

    let rang = bob
        .process_dialog_events()
        .await?
        .into_iter()
        .any(|e| matches!(e, TestUaEvent::IncomingCall(..)));
    assert!(!rang, "the DND phone must not ring");

    server.stop();
    Ok(())
}

#[tokio::test]
async fn dnd_ignore_still_rings() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = server_with(DndAction::Ignore).await?;
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = server.create_ua("bob").await?;
    set_dnd(&server, "bob").await;

    let receiver = RtpReceiver::bind(0).await?;
    let sdp = make_sdp(receiver.port()?);
    let caller = tokio::spawn({
        let alice = alice.clone();
        async move { alice.make_call("bob", Some(sdp)).await }
    });

    let bob_ref = &bob;
    let incoming = wait_for_value(Duration::from_secs(5), || async move {
        bob_ref
            .process_dialog_events()
            .await
            .ok()?
            .into_iter()
            .find_map(|event| match event {
                TestUaEvent::IncomingCall(id, _) => Some(id),
                _ => None,
            })
    })
    .await
    .expect("with dnd_action = ignore the phone rings despite DND");
    bob.reject_call_with_reason(&incoming, Some(603), Some("Decline".to_string()))
        .await?;
    let _ = caller.await;

    server.stop();
    Ok(())
}

/// DND stored on the extension (REST API) reaches presence at once: with
/// `dnd_action = "busy"` the next call fails with 486, and switching it off
/// lets the phone ring again.
#[tokio::test]
async fn stored_dnd_flag_applies_to_the_next_call() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = server_with(DndAction::Busy).await?;
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = server.create_ua("bob").await?;
    let presence = server.server_ref.presence_manager.clone();
    // A registered phone without a PUBLISH of its own is idle.
    presence
        .update_state(
            "bob",
            PresenceState {
                status: PresenceStatus::Idle,
                ..Default::default()
            },
            &EventSource::Local,
        )
        .await;

    presence.apply_dnd_flag("bob", true).await;
    let receiver = RtpReceiver::bind(0).await?;
    let sdp = make_sdp(receiver.port()?);
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        alice.make_call("bob", Some(sdp.clone())),
    )
    .await
    .expect("a DND reject must not wait for a ring timeout");
    let err = result.expect_err("a call to a DND extension must fail");
    assert!(err.to_string().contains("486"), "expected 486, got: {err}");

    presence.apply_dnd_flag("bob", false).await;
    let caller = tokio::spawn({
        let alice = alice.clone();
        async move { alice.make_call("bob", Some(sdp)).await }
    });
    let bob_ref = &bob;
    let incoming = wait_for_value(Duration::from_secs(5), || async move {
        bob_ref
            .process_dialog_events()
            .await
            .ok()?
            .into_iter()
            .find_map(|event| match event {
                TestUaEvent::IncomingCall(id, _) => Some(id),
                _ => None,
            })
    })
    .await
    .expect("with DND off the phone rings again");
    bob.reject_call_with_reason(&incoming, Some(603), Some("Decline".to_string()))
        .await?;
    let _ = caller.await;

    server.stop();
    Ok(())
}
