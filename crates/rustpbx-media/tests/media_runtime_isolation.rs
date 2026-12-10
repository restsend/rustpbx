//! Verify that configuring `rustpbx_media::runtime::set_media_runtime` routes
//! `rustpbx-media` data-plane tasks (RTC `PeerConnection`, egress pacer,
//! RTCP stats, `MediaBridge` watchers, and active-bridge RTCP feedback
//! forwarders) onto the dedicated `media-worker` runtime rather than the
//! caller's `sip-worker` runtime.
//!
//! Lives in its own integration-test binary because `MEDIA_RUNTIME` is a
//! process-wide `OnceLock`.

use std::time::Duration;

use rustpbx_media::{
    CaptureRoute, LegConfig, TransportMode, create_leg,
    media_bridge::{LegSide, MediaBridge},
    runtime::{configured, media_runtime_handle, media_spawn, set_media_runtime},
    spawn_inherited,
};

#[test]
fn data_plane_tasks_run_on_media_runtime_not_sip_runtime() {
    let media_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("media-worker")
        .enable_all()
        .build()
        .expect("build media runtime");
    let media_handle = media_rt.handle().clone();
    let media_id = media_handle.id();

    set_media_runtime(media_handle.clone());
    assert_eq!(configured().expect("configured media runtime").id(), media_id);

    // Use a single-threaded SIP runtime so any leaked one-shot task spawned
    // onto sip_rt cannot finish on a background thread before we assert
    // `sip_handle.metrics().num_alive_tasks() == 0`.
    let sip_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build sip runtime");
    let sip_handle = sip_rt.handle().clone();
    let sip_id = sip_handle.id();
    assert_ne!(sip_id, media_id);

    sip_rt.block_on(async move {
        // Confirm we are executing on the SIP runtime with zero spawned tasks.
        assert_eq!(tokio::runtime::Handle::current().id(), sip_id);
        assert_eq!(
            media_runtime_handle().expect("media handle").id(),
            media_id
        );
        assert_eq!(sip_handle.metrics().num_alive_tasks(), 0);

        // 1. Both media_spawn and spawn_inherited land on a media-worker thread.
        for (label, fut) in [
            (
                "media_spawn",
                media_spawn(async {
                    (
                        tokio::runtime::Handle::current().id(),
                        std::thread::current()
                            .name()
                            .unwrap_or_default()
                            .to_string(),
                    )
                }),
            ),
            (
                "spawn_inherited",
                spawn_inherited(async {
                    (
                        tokio::runtime::Handle::current().id(),
                        std::thread::current()
                            .name()
                            .unwrap_or_default()
                            .to_string(),
                    )
                }),
            ),
        ] {
            let (spawned_rt_id, thread_name) = fut.await.expect("spawn join");
            assert_eq!(spawned_rt_id, media_id, "{label} must run on media_rt");
            assert!(
                thread_name.starts_with("media-worker"),
                "{label}: expected media-worker thread, got {thread_name}"
            );
        }

        // 2. Legs constructed from SIP runtime bind their PeerConnections to
        //    the media runtime and spawn egress/RTCP tasks on media_rt.
        let baseline_media_tasks = media_handle.metrics().num_alive_tasks();
        let cfg = LegConfig::rtp_pcmu();
        let leg_a = create_leg("caller", &cfg, None, CaptureRoute::Classic)
            .expect("create caller leg from sip runtime");
        let leg_b = create_leg("callee", &cfg, None, CaptureRoute::Deferred)
            .expect("create callee leg from sip runtime");

        for leg in [&leg_a, &leg_b] {
            let pc_rt = leg
                .pc()
                .config()
                .runtime_handle
                .as_ref()
                .expect("PeerConnection must receive media runtime_handle");
            assert_eq!(
                pc_rt.id(),
                media_id,
                "PeerConnection runtime_handle should point to media runtime, not SIP runtime"
            );
        }

        let after_legs_tasks = media_handle.metrics().num_alive_tasks();
        assert!(
            after_legs_tasks > baseline_media_tasks,
            "expected leg data-plane tasks on media runtime"
        );
        assert_eq!(
            sip_handle.metrics().num_alive_tasks(),
            0,
            "leg construction must not spawn tasks on the SIP runtime"
        );

        // 3. Negotiate SDP and activate a MediaBridge from the SIP runtime.
        //    Verify bridge stats, leg watchers, SDP-triggered rustrtc tasks,
        //    and RTCP feedback forwarders all land on media_rt, leaving 0
        //    background tasks on sip_rt.
        let mut bridge = MediaBridge::new("test-session");
        bridge
            .select_pair(leg_a.clone(), leg_b.clone())
            .await
            .expect("select pair");
        let offer = leg_a.create_offer().await.expect("create offer");
        let answer = leg_b.answer(&offer).await.expect("create answer");
        leg_a
            .apply_remote_sdp(&answer, rustrtc::SdpType::Answer)
            .await
            .expect("apply remote answer");

        let before_activate_media_tasks = media_handle.metrics().num_alive_tasks();
        bridge.accept(LegSide::A).await;
        bridge.accept(LegSide::B).await;
        assert!(bridge.is_bridged(), "expected active bridge after both legs accept");
        let rtcp_forwarders = bridge.active_rtcp_forwarders();
        assert!(
            rtcp_forwarders > 0,
            "active bridge must spawn RTCP feedback forwarders"
        );

        let after_activate_media_tasks = media_handle.metrics().num_alive_tasks();
        assert!(
            after_activate_media_tasks >= before_activate_media_tasks + rtcp_forwarders,
            "expected RTCP feedback forwarders ({rtcp_forwarders}) on media runtime (before={before_activate_media_tasks}, after={after_activate_media_tasks})"
        );
        assert_eq!(
            sip_handle.metrics().num_alive_tasks(),
            0,
            "SDP negotiation and bridge activation (including RTCP feedback) must not spawn tasks on the SIP runtime"
        );

        bridge.close();
        assert_eq!(sip_handle.metrics().num_alive_tasks(), 0, "after bridge.close");

        // 4. SDES-SRTP rekeying via the production Leg API must keep any
        //    internal rustrtc buffered-packet replay task on media_rt, never
        //    on sip_rt.
        let mut srtp_cfg = LegConfig::rtp_pcmu();
        srtp_cfg.transport = TransportMode::Srtp;
        let srtp_a = create_leg("srtp-a", &srtp_cfg, None, CaptureRoute::Classic)
            .expect("create srtp_a");
        let srtp_b = create_leg("srtp-b", &srtp_cfg, None, CaptureRoute::Deferred)
            .expect("create srtp_b");
        assert_eq!(sip_handle.metrics().num_alive_tasks(), 0, "after create srtp legs");
        let offer1 = srtp_a.create_offer().await.expect("srtp offer1");
        assert_eq!(sip_handle.metrics().num_alive_tasks(), 0, "after offer1");
        let answer1 = srtp_b.answer(&offer1).await.expect("srtp answer1");
        assert_eq!(sip_handle.metrics().num_alive_tasks(), 0, "after answer1");
        srtp_a
            .apply_remote_sdp(&answer1, rustrtc::SdpType::Answer)
            .await
            .expect("srtp apply answer1");
        assert_eq!(sip_handle.metrics().num_alive_tasks(), 0, "after apply answer1");

        // Rekey (local-answer direction): a fresh SRTP peer offers a new SDES
        // crypto key to srtp_b, exercising set_local() -> set_local_description().
        let srtp_rekey = create_leg("srtp-rekey", &srtp_cfg, None, CaptureRoute::Deferred)
            .expect("create srtp_rekey");
        let offer2 = srtp_rekey.create_offer().await.expect("srtp offer2");
        assert_eq!(sip_handle.metrics().num_alive_tasks(), 0, "after offer2");
        let answer2 = srtp_b.answer(&offer2).await.expect("srtp rekey answer2");
        assert_eq!(
            sip_handle.metrics().num_alive_tasks(),
            0,
            "local-answer SDES-SRTP rekey must not spawn replay tasks on the SIP runtime"
        );

        // Rekey (remote-answer direction): srtp_a sends a re-INVITE offer and
        // receives a rekeyed SDES answer from a fresh peer via
        // apply_remote_sdp() -> set_remote_description().
        let srtp_rekey2 = create_leg("srtp-rekey2", &srtp_cfg, None, CaptureRoute::Deferred)
            .expect("create srtp_rekey2");
        let offer3 = srtp_a.create_offer().await.expect("srtp offer3");
        let answer3 = srtp_rekey2.answer(&offer3).await.expect("srtp answer3");
        srtp_a
            .apply_remote_sdp(&answer3, rustrtc::SdpType::Answer)
            .await
            .expect("srtp apply rekey answer3");
        assert_eq!(
            sip_handle.metrics().num_alive_tasks(),
            0,
            "remote-answer SDES-SRTP rekey must not spawn replay tasks on the SIP runtime"
        );
        let _ = answer2;

        drop(srtp_a);
        drop(srtp_b);
        drop(srtp_rekey);
        drop(srtp_rekey2);
    });

    // Match production shutdown order in src/builder/mod.rs:
    // drop SIP runtime first, then shut down media runtime.
    drop(sip_rt);
    media_rt.shutdown_timeout(Duration::from_secs(5));
}
