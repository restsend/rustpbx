//! Fax trunk e2e (DEC-6): a T.38-capable trunk call through the SBC hop.
//!
//! Test 1 pins M0: a fax machine's INVITE carries `m=image` (T.38 UDPTL); the
//! anchored answer strips the image m-line (port 0, inactive) so both ends
//! stay on the negotiated audio codec instead of dying into the T.38 black
//! hole the media stack used to answer with.
//!
//! Test 2 pins mode B: with `trunk.t38_relay = true` the image m-line is
//! terminated on PBX relay sockets — the offer toward the far end carries the
//! callee-side relay port, the answer back carries the caller-side relay
//! port, and datagrams sent by either far end are pumped to the other (the
//! T.30 session runs end to end).

use crate::common::e2e_test_server::E2eTestServer;
use crate::common::test_helpers::pcmu_sdp;
use crate::common::test_ua::TestUaEvent;
use crate::common::wait::wait_for_value;
use std::time::Duration;
use rustpbx::config::{MediaProxyMode, ProxyConfig};
use rustpbx::proxy::routing::{RouteAction, RouteRule, TrunkConfig, TrunkDirection};
use anyhow::Result;
use rsipstack::sip::Method;
use std::net::SocketAddr;
use std::sync::Arc;

const FAX_NUMBER: &str = "fax01";
const TRUNK: &str = "fax-trunk";

struct FaxRig {
    _server: Arc<E2eTestServer>,
    fax: TestUa,
    carrier: TestUa,
    fax_port: u16,
    carrier_port: u16,
}

use crate::common::test_ua::{TestUa, TestUaConfig};

fn fax_offer_sdp(ip: &str, audio_port: u16, image_port: u16) -> String {
    format!(
        "v=0\r\n\
o=- 1 1 IN IP4 {ip}\r\n\
s=fax\r\n\
c=IN IP4 {ip}\r\n\
t=0 0\r\n\
m=audio {audio_port} RTP/AVP 0 101\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n\
m=image {image_port} udptl t38\r\n\
a=T38FaxVersion:0\r\n\
a=T38MaxBitRate:14400\r\n"
    )
}

async fn start_rig(t38_relay: bool, bypass: bool) -> Result<FaxRig> {
    let carrier_port = portpicker::pick_unused_port().expect("free carrier port");
    let fax_port = portpicker::pick_unused_port().expect("free fax port");
    let sip_port = portpicker::pick_unused_port().expect("free sip port");
    let mut config = ProxyConfig {
        addr: "127.0.0.1".to_string(),
        udp_port: Some(sip_port),
        modules: Some(
            ["auth", "registrar", "call"]
                .iter()
                .map(|module| module.to_string())
                .collect(),
        ),
        media_proxy: if bypass {
            MediaProxyMode::None
        } else {
            MediaProxyMode::All
        },
        ensure_user: Some(false),
        ..Default::default()
    };
    config.trunks.insert(
        TRUNK.to_string(),
        TrunkConfig {
            dest: format!("127.0.0.1:{carrier_port}"),
            direction: Some(TrunkDirection::Outbound),
            t38_relay: if t38_relay { Some(true) } else { None },
            ..Default::default()
        },
    );
    config.routes = Some(vec![RouteRule {
        direction: Default::default(),
        name: "fax-route".to_string(),
        priority: 10,
        match_conditions: rustpbx::proxy::routing::MatchConditions {
            to_user: Some(FAX_NUMBER.to_string()),
            ..Default::default()
        },
        action: RouteAction {
            action: Some("forward".to_string()),
            dest: Some(rustpbx::proxy::routing::DestConfig::Single(TRUNK.to_string())),
            ..Default::default()
        },
        ..Default::default()
    }]);
    let server = Arc::new(E2eTestServer::start_with_config(config).await?);

    // The fax machine is a registered extension (charlie) so its INVITE
    // authenticates; the route sends it OUT through the SBC trunk.
    let fax = server.create_ua("charlie").await?;
    let mut carrier = TestUa::new(TestUaConfig {
        webrtc: false,
        username: "fax-server".to_string(),
        password: String::new(),
        realm: "127.0.0.1".to_string(),
        local_port: carrier_port,
        proxy_addr: server.proxy_addr,
    });
    carrier.start().await?;

    Ok(FaxRig {
        _server: server,
        fax,
        carrier,
        fax_port,
        carrier_port,
    })
}

fn parse_image_port(sdp: &str) -> Option<u16> {
    sdp.lines()
        .find(|l| l.trim().starts_with("m=image"))
        .and_then(|l| {
            l.split_whitespace()
                .nth(1)
                .and_then(|p| p.parse::<u16>().ok())
        })
}

fn image_is_stripped(sdp: &str) -> bool {
    // M0: the image m-line survives with port 0 and a=inactive (kept so the
    // far end's parser sees a consistent m-line count).
    parse_image_port(sdp) == Some(0) && sdp.contains("a=inactive")
}

fn audio_port_of(sdp: &str) -> Option<u16> {
    sdp.lines()
        .find(|l| l.trim().starts_with("m=audio"))
        .and_then(|l| {
            l.split_whitespace()
                .nth(1)
                .and_then(|p| p.parse::<u16>().ok())
        })
}

#[tokio::test]
async fn fax_answer_strips_t38_image_mline_in_anchored_mode() -> Result<()> {
    let rig = start_rig(false, false).await?;

    // The fax machine offers audio + T.38 image through the SBC trunk.
    let offer = fax_offer_sdp("127.0.0.1", rig.fax_port + 1000, rig.fax_port + 1002);
    let fax_call = rustpbx::utils::spawn({
        let fax = rig.fax.clone();
        async move {
            fax.make_call_with_headers(FAX_NUMBER, Some(offer), Vec::new())
                .await
        }
    });

    // The far-end fax server receives the PBX's anchored offer (audio only —
    // rustrtc-generated, no image m-line) and answers with plain audio.
    let (dialog, pbx_offer) = wait_for_value(Duration::from_secs(5), || {
        let carrier = rig.carrier.clone();
        async move {
            for event in carrier.process_dialog_events().await.ok()? {
                if let TestUaEvent::IncomingCall(id, offer) = event {
                    return Some((id, offer));
                }
            }
            None
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the trunk did not receive the fax call"))?;
    let pbx_offer = pbx_offer.expect("the PBX's outbound offer must carry SDP");
    assert!(
        parse_image_port(&pbx_offer).is_none(),
        "the PBX's own offer has no image m-line: {pbx_offer}"
    );
    rig.carrier.answer_call(&dialog, Some(pcmu_sdp("127.0.0.1", 40010)))
        .await?;

    // The fax machine's 200 OK: image stripped (M0), audio live.
    let call_id = tokio::time::timeout(Duration::from_secs(8), fax_call)
        .await
        .map_err(|_| anyhow::anyhow!("the fax call did not complete"))??
        .map_err(|e| anyhow::anyhow!("fax INVITE failed: {e}"))?;
    let answer = rig
        .fax
        .get_negotiated_answer_sdp(&call_id)
        .await
        .expect("the fax machine received the PBX's answer");
    assert!(
        image_is_stripped(&answer),
        "anchored answer must strip the T.38 image m-line: {answer}"
    );
    assert_eq!(
        audio_port_of(&answer).map(|p| p > 0),
        Some(true),
        "audio stays live"
    );

        rig.fax.hangup(&call_id).await.ok();
    Ok(())
}

#[tokio::test]
async fn fax_mode_b_relay_pumps_udptl_between_far_ends() -> Result<()> {
    let rig = start_rig(true, true).await?;

    // The far-end fax server binds its UDPTL socket and pre-arms an answer
    // carrying that socket's image port. The PBX rewrites the answer's image
    // m-line to the CALLER relay socket before it reaches the fax machine.
    let server_udptl = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let server_udptl_port = server_udptl.local_addr()?.port();
    // 1) The fax machine sends its audio+image INVITE; in bypass mode the
    //    PBX relays it signaling-only, rewriting the image m-line to the
    //    CALLEE relay socket for the far end.
    let fax_call = rustpbx::utils::spawn({
        let fax = rig.fax.clone();
        let offer = fax_offer_sdp("127.0.0.1", rig.fax_port + 1000, rig.fax_port + 1002);
        async move {
            fax.make_call_with_headers(FAX_NUMBER, Some(offer), Vec::new())
                .await
        }
    });

    let (carrier_dialog, relayed_offer) = wait_for_value(Duration::from_secs(5), || {
        let carrier = rig.carrier.clone();
        async move {
            for event in carrier.process_dialog_events().await.ok()? {
                if let TestUaEvent::IncomingCall(id, offer) = event {
                    return Some((id, offer));
                }
            }
            None
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the trunk did not receive the fax call"))?;
    let relayed_offer = relayed_offer.expect("the relayed offer carries SDP");
    let callee_relay_port = parse_image_port(&relayed_offer)
        .expect("the relayed offer carries the image m-line");
    assert!(
        callee_relay_port > 0 && callee_relay_port != rig.fax_port + 1002,
        "the offer's image m-line points at the PBX relay socket (rewritten)"
    );

    // 2) The carrier answers with its own image m-line (its UDPTL socket);
    //    the PBX rewrites it to the CALLER relay socket before it reaches the
    //    fax machine.
    rig.carrier
        .answer_call(
            &carrier_dialog,
            Some(fax_answer_sdp_with_image(
                "127.0.0.1",
                40010,
                server_udptl_port,
            )),
        )
        .await?;
    let call_id = tokio::time::timeout(Duration::from_secs(8), fax_call)
        .await
        .map_err(|_| anyhow::anyhow!("the fax call did not complete"))??
        .map_err(|e| anyhow::anyhow!("fax INVITE failed: {e}"))?;
    let fax_answer = rig
        .fax
        .get_negotiated_answer_sdp(&call_id)
        .await
        .expect("the fax machine received the answer");
    let caller_relay_port = parse_image_port(&fax_answer)
        .expect("the answer carries the relayed image m-line");
    assert!(
        caller_relay_port > 0 && caller_relay_port != server_udptl_port,
        "the answer's image m-line points at the PBX relay socket (rewritten)"
    );
    assert_ne!(
        caller_relay_port, callee_relay_port,
        "the two legs get distinct relay sockets"
    );

    // 3) The pump: datagrams sent by either far end (to ITS relay port) reach
    //    the other far end's socket — both directions.
    let fax_udptl = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    // Both far ends send repeatedly (UDPTL retransmits with redundancy) so
    // the pump learns both peer addresses before the cross-delivery matters.
    let caller_addr = format!("127.0.0.1:{caller_relay_port}")
        .parse::<std::net::SocketAddr>()?;
    let callee_addr = format!("127.0.0.1:{callee_relay_port}")
        .parse::<std::net::SocketAddr>()?;
    for _ in 0..10 {
        fax_udptl.send_to(b"fax-cng", caller_addr).await?;
        server_udptl.send_to(b"fax-ced", callee_addr).await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut buf = [0u8; 64];
    let got = tokio::time::timeout(
        Duration::from_secs(3),
        server_udptl.recv_from(&mut buf),
    )
    .await
    .expect("relay must deliver the fax datagram")
    .expect("recv");
    assert_eq!(&buf[..got.0], b"fax-cng", "caller → server direction");

    let got = tokio::time::timeout(
        Duration::from_secs(3),
        fax_udptl.recv_from(&mut buf),
    )
    .await
    .expect("relay must deliver the server datagram")
    .expect("recv");
    assert_eq!(&buf[..got.0], b"fax-ced", "server → caller direction");

    rig.fax.hangup(&call_id).await.ok();
    Ok(())
}

fn fax_answer_sdp_with_image(ip: &str, audio_port: u16, image_port: u16) -> String {
    format!(
        "v=0\r\n\
o=- 2 2 IN IP4 {ip}\r\n\
s=fax-answer\r\n\
c=IN IP4 {ip}\r\n\
t=0 0\r\n\
m=audio {audio_port} RTP/AVP 0 101\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n\
m=image {image_port} udptl t38\r\n\
a=T38FaxVersion:0\r\n"
    )
}
