use anyhow::{Context, Result};
use rsipstack::sip::{Method, Request, StatusCode, prelude::HeadersExt};
use rustpbx::config::{MediaProxyMode, ProxyConfig};
use rustpbx::proxy::routing::{DestConfig, MatchConditions, RouteAction, RouteRule, TrunkConfig};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::common::e2e_test_server::E2eTestServer;
use crate::common::rtp_utils::RtpReceiver;
use crate::common::test_helpers::make_sdp;
use crate::common::test_ua::{TestUa, TestUaEvent};
use crate::common::wait::wait_for_value;

const WAIT: Duration = Duration::from_secs(5);

async fn wait_for_event<T>(ua: &TestUa, select: impl Fn(TestUaEvent) -> Option<T>) -> Option<T> {
    wait_for_value(WAIT, || async {
        ua.process_dialog_events()
            .await
            .unwrap()
            .into_iter()
            .find_map(&select)
    })
    .await
    .ok()
}

async fn cancel_ringing_call(caller: &TestUa) -> Result<()> {
    let id = wait_for_event(caller, |event| match event {
        TestUaEvent::CallRinging(id) => Some(id),
        _ => None,
    })
    .await
    .expect("caller should receive a ringing response");
    timeout(WAIT, caller.cancel_call(&id))
        .await
        .context("caller CANCEL timed out")??;
    Ok(())
}

#[tokio::test]
async fn test_caller_cancel_before_answer() -> Result<()> {
    let server = E2eTestServer::start_with_mode(MediaProxyMode::All).await?;
    let alice = server.create_ua("alice").await?;
    let bob = server.create_ua("bob").await?;
    let rtp = RtpReceiver::bind(0).await?;
    let call = alice.make_call("bob", Some(make_sdp(rtp.port()?)));
    let cancel = async {
        let bob_id = wait_for_event(&bob, |event| match event {
            TestUaEvent::IncomingCall(id, _) => Some(id),
            _ => None,
        })
        .await
        .expect("callee should receive INVITE");
        bob.send_ringing(&bob_id, None).await?;
        cancel_ringing_call(&alice).await?;
        wait_for_event(&bob, |event| match event {
            TestUaEvent::CallTerminated(id) if id == bob_id => Some(()),
            _ => None,
        })
        .await
        .expect("callee should terminate the ringing dialog on CANCEL");
        Ok::<_, anyhow::Error>(())
    };
    let (result, cancel) = tokio::join!(timeout(WAIT * 3, call), cancel);
    cancel?;
    assert_eq!(result?.unwrap_err().to_string(), "Call failed: 487 Request Terminated");
    Ok(())
}

#[tokio::test]
async fn test_caller_cancel_reaches_invites_outbound_proxy() -> Result<()> {
    let proxy = UdpSocket::bind("127.0.0.1:0").await?;
    let trunk = TrunkConfig {
        dest: "sip:carrier.invalid".into(),
        outbound_proxy: Some(format!("localhost:{}", proxy.local_addr()?.port())),
        transport: Some("udp".into()),
        ..Default::default()
    };
    let route = RouteRule {
        name: "to_carrier".into(),
        match_conditions: MatchConditions {
            to_user: Some("^5100$".into()),
            ..Default::default()
        },
        action: RouteAction {
            action: Some("forward".into()),
            dest: Some(DestConfig::Single("carrier".into())),
            ..Default::default()
        },
        ..Default::default()
    };
    let server = E2eTestServer::start_with_config(ProxyConfig {
        trunks: [("carrier".into(), trunk)].into(),
        routes: Some(vec![route]),
        ..Default::default()
    })
    .await?;
    let alice = server.create_ua("alice").await?;
    let rtp = RtpReceiver::bind(0).await?;
    let call = alice.make_call("5100", Some(make_sdp(rtp.port()?)));
    let receive = async |method| -> Result<_> {
        let mut buf = [0u8; 8192];
        loop {
            let (size, source) = proxy.recv_from(&mut buf).await?;
            let request = Request::try_from(&buf[..size])?;
            if request.method == method {
                return Ok((request, source));
            }
        }
    };
    let exchange = async {
        let (invite, pbx) = timeout(WAIT, receive(Method::Invite))
            .await
            .context("outbound proxy did not receive INVITE")??;
        assert_eq!(invite.uri.to_string(), "sip:5100@carrier.invalid");
        let reply = async |request: &Request, status| -> Result<()> {
            let endpoint = &server.server_ref.endpoint.inner;
            let mut response = endpoint.make_response(request, status, None);
            response.to_header_mut()?.mut_tag("carrier-tag".into())?;
            proxy.send_to(response.to_string().as_bytes(), pbx).await?;
            Ok(())
        };
        reply(&invite, StatusCode::Ringing).await?;
        cancel_ringing_call(&alice).await?;
        let (cancel, source) = timeout(WAIT, receive(Method::Cancel))
            .await
            .context("outbound proxy did not receive CANCEL")??;
        assert_eq!(source, pbx);
        assert_eq!(cancel.uri, invite.uri);
        assert_eq!(cancel.via_header()?, invite.via_header()?);
        assert_eq!(cancel.from_header()?, invite.from_header()?);
        assert_eq!(cancel.to_header()?, invite.to_header()?);
        assert_eq!(cancel.call_id_header()?, invite.call_id_header()?);
        assert_eq!(cancel.cseq_header()?.seq()?, invite.cseq_header()?.seq()?);
        reply(&cancel, StatusCode::OK).await?;
        reply(&invite, StatusCode::RequestTerminated).await?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, exchange) = tokio::join!(timeout(WAIT * 3, call), exchange);
    exchange?;
    assert_eq!(result?.unwrap_err().to_string(), "Call failed: 487 Request Terminated");
    Ok(())
}

struct PausedAckLocator {
    inner: rustpbx::proxy::locator::MemoryLocator,
    started: tokio_util::sync::CancellationToken,
    release: tokio_util::sync::CancellationToken,
    finished: tokio_util::sync::CancellationToken,
}

#[async_trait::async_trait]
impl rustpbx::proxy::locator::Locator for PausedAckLocator {
    fn set_realm_checker(&self, checker: rustpbx::proxy::locator::RealmChecker) {
        self.inner.set_realm_checker(checker);
    }

    async fn register(
        &self,
        username: &str,
        realm: Option<&str>,
        location: rustpbx::call::Location,
    ) -> Result<()> {
        self.inner.register(username, realm, location).await
    }

    async fn has_active_bindings(&self, username: &str, realm: Option<&str>) -> Result<bool> {
        self.inner.has_active_bindings(username, realm).await
    }

    async fn unregister(&self, username: &str, realm: Option<&str>) -> Result<()> {
        self.inner.unregister(username, realm).await
    }

    async fn unregister_with_address(
        &self,
        addr: &rsipstack::transport::SipAddr,
    ) -> Result<Option<Vec<rustpbx::call::Location>>> {
        self.inner.unregister_with_address(addr).await
    }

    async fn lookup(&self, uri: &rsipstack::sip::Uri) -> Result<Vec<rustpbx::call::Location>> {
        if uri.user() == Some("ack-target") && !self.started.is_cancelled() {
            let _finished = self.finished.clone().drop_guard();
            self.started.cancel();
            self.release.cancelled().await;
        }
        self.inner.lookup(uri).await
    }
}

#[tokio::test]
async fn test_caller_cancel_during_udp_callee_ack_still_sends_bye() -> Result<()> {
    use crate::common::test_helpers::{
        register_standard_modules, standard_test_users, test_proxy_config,
    };
    use crate::common::test_ua::TestUaConfig;
    use rsipstack::sip::Header;
    use rustpbx::proxy::{server::SipServerBuilder, user::MemoryUserBackend};
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    let callee = UdpSocket::bind("127.0.0.1:0").await?;
    let callee_addr = callee.local_addr()?;
    let trunk = TrunkConfig {
        dest: format!("sip:{callee_addr}"),
        transport: Some("udp".into()),
        ..Default::default()
    };
    let route = RouteRule {
        name: "to_carrier".into(),
        match_conditions: MatchConditions {
            to_user: Some("^5100$".into()),
            ..Default::default()
        },
        action: RouteAction {
            action: Some("forward".into()),
            dest: Some(DestConfig::Single("carrier".into())),
            ..Default::default()
        },
        ..Default::default()
    };

    let proxy_port = portpicker::pick_unused_port().context("no free SIP port")?;
    let mut config = test_proxy_config(proxy_port);
    config.nat_fix = false;
    config.ensure_user = Some(false);
    config.trunks.insert("carrier".into(), trunk);
    config.routes = Some(vec![route]);
    let users = MemoryUserBackend::new(None);
    for user in standard_test_users() {
        users.create_user(user).await?;
    }
    let ack_started = CancellationToken::new();
    let ack_release = CancellationToken::new();
    let ack_finished = CancellationToken::new();
    let locator = PausedAckLocator {
        inner: rustpbx::proxy::locator::MemoryLocator::new(),
        started: ack_started.clone(),
        release: ack_release.clone(),
        finished: ack_finished.clone(),
    };
    let shutdown = CancellationToken::new();
    let _stop_server = shutdown.clone().drop_guard();
    let server = register_standard_modules(
        SipServerBuilder::new(Arc::new(config))
            .with_user_backend(Box::new(users))
            .with_locator(Box::new(locator))
            .with_cancel_token(shutdown),
    )
    .build()
    .await?;
    let server_ref = server.get_inner();
    tokio::spawn(async move { server.serve().await });

    let mut alice = TestUa::new(TestUaConfig {
        webrtc: false,
        username: "alice".into(),
        password: "password123".into(),
        realm: "127.0.0.1".into(),
        local_port: portpicker::pick_unused_port().context("no free caller SIP port")?,
        proxy_addr: format!("127.0.0.1:{proxy_port}").parse()?,
    });
    alice.start().await?;
    alice.register().await?;

    let caller_rtp = RtpReceiver::bind(0).await?;
    let callee_rtp = RtpReceiver::bind(0).await?;
    let endpoint = &server_ref.endpoint.inner;
    let dialogs = &server_ref.dialog_layer;
    let call = alice.make_call("5100", Some(make_sdp(caller_rtp.port()?)));
    let cancel_during_ack = async {
        let mut buf = [0; 8192];
        let (len, pbx) = timeout(WAIT, callee.recv_from(&mut buf))
            .await
            .context("callee did not receive UDP INVITE")??;
        let invite = Request::try_from(&buf[..len])?;
        assert_eq!(invite.method, Method::Invite);

        let mut ringing = endpoint.make_response(&invite, StatusCode::Ringing, None);
        ringing.to_header_mut()?.mut_tag("carrier-tag".into())?;
        callee.send_to(ringing.to_string().as_bytes(), pbx).await?;

        // Put the lookup marker only in the final Contact so ACK is the first
        // request to use it. Its destination is the same UDP socket as the INVITE.
        let answer = make_sdp(callee_rtp.port()?).into_bytes();
        let mut ok = endpoint.make_response(&invite, StatusCode::OK, Some(answer));
        ok.to_header_mut()?.mut_tag("carrier-tag".into())?;
        ok.headers.push(Header::Contact(
            format!("<sip:ack-target@{callee_addr};transport=udp>").into(),
        ));
        ok.headers
            .push(Header::ContentType("application/sdp".into()));
        callee.send_to(ok.to_string().as_bytes(), pbx).await?;

        timeout(WAIT, ack_started.cancelled())
            .await
            .context("PBX did not start the callee's UDP ACK lookup")?;
        let callee_dialog = dialogs
            .get_client_dialog_by_call_id(invite.call_id_header()?.value())
            .into_iter()
            .find(|dialog| dialog.state().is_confirmed())
            .context("callee must be confirmed while ACK is held")?;

        cancel_ringing_call(&alice).await?;
        Ok::<_, anyhow::Error>(callee_dialog.id())
    };

    let (call_result, cancel_result) = tokio::join!(timeout(WAIT * 3, call), cancel_during_ack);
    let callee_id = cancel_result?;
    assert_eq!(
        call_result?.unwrap_err().to_string(),
        "Call failed: 487 Request Terminated"
    );

    // Observe a dropped lookup while it is still held. A fixed dial loop can
    // keep the lookup alive until release, so this wait is deliberately bounded.
    let _ = timeout(Duration::from_millis(250), ack_finished.cancelled()).await;
    ack_release.cancel();

    for method in [Method::Ack, Method::Bye] {
        let (request, source) = timeout(WAIT, async {
            let mut buf = [0; 8192];
            loop {
                let (len, source) = callee.recv_from(&mut buf).await?;
                let request = Request::try_from(&buf[..len])?;
                if request.method != Method::Invite {
                    return Ok::<_, anyhow::Error>((request, source));
                }
            }
        })
        .await
        .with_context(|| {
            format!(
                "callee did not receive UDP {method} after caller got 487 (callee dialog still registered: {})",
                dialogs.get_dialog(&callee_id).is_some()
            )
        })??;
        assert_eq!(request.method, method);
        assert_eq!(request.call_id_header()?.value(), callee_id.call_id);
        if method == Method::Bye {
            let response = endpoint.make_response(&request, StatusCode::OK, None);
            callee.send_to(response.to_string().as_bytes(), source).await?;
        }
    }

    crate::common::wait::wait_until(WAIT, || async {
        dialogs.get_dialog(&callee_id).is_none()
    })
    .await
    .expect("cancelled callee dialog should be removed after BYE");
    Ok(())
}

/// Real-time quality autostarted on `EarlyMedia` during an inbound UAS dial
/// can execute `Trace` and cancel the still-ringing callee via `Hangup` before
/// 200 OK, sending SIP CANCEL to the callee, 487 to the caller, and recording
/// `Autohangup` + quality traces in the CDR.
#[tokio::test]
async fn test_inbound_dial_live_quality_hangup_cancels_ringing_callee() -> Result<()> {
    use crate::common::e2e_test_server::E2eTestServerInject;
    use crate::common::rtp_utils::RtpPacket;
    use futures::{SinkExt, StreamExt};
    use rustpbx::call::quality::{QualityConfig, QualitySides};
    use rustpbx::callrecord::CallRecordHangupReason;
    use tokio_tungstenite::tungstenite::Message;

    let quality_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let quality_url = format!("ws://{}", quality_listener.local_addr()?);

    let config = ProxyConfig {
        media_proxy: MediaProxyMode::All,
        max_ring_time: Some(30),
        early_quality: Some(QualityConfig {
            enabled: true,
            url: quality_url,
            sides: QualitySides::Callee,
            reject_code: Some(487),
            ..Default::default()
        }),
        ..Default::default()
    };
    let server =
        E2eTestServer::start_with_inject(config, E2eTestServerInject::default()).await?;
    let alice = server.create_ua("alice").await?;
    let bob = server.create_ua("bob").await?;

    let quality_task = tokio::spawn(async move {
        let (socket, _) = timeout(WAIT, quality_listener.accept())
            .await
            .context("quality WS did not connect on 183 early media")??;
        let mut ws = tokio_tungstenite::accept_async(socket).await?;
        let start = timeout(WAIT, ws.next())
            .await
            .context("quality WS did not send start message")?
            .context("quality WS closed before start")??;
        let start_json: serde_json::Value = serde_json::from_str(start.to_text()?)?;
        assert_eq!(start_json["side"], "callee");

        // Wait for non-silent early-media PCM16 frame from callee.
        timeout(WAIT, async {
            while let Some(msg) = ws.next().await {
                let msg = msg?;
                if msg.is_binary() {
                    let pcm = msg.into_data();
                    if pcm
                        .chunks_exact(2)
                        .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 1000)
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            }
            anyhow::bail!("quality WS closed before receiving early-media PCM")
        })
        .await??;

        // Send a calltrace event followed by a hangup command while callee is still ringing.
        ws.send(Message::Text(
            serde_json::json!({
                "type": "calltrace",
                "kind": "quality",
                "code": "quality.early_signal",
                "message": "detected early announcement"
            })
            .to_string()
            .into(),
        ))
        .await?;
        ws.send(Message::Text(
            serde_json::json!({
                "type": "hangup",
                "reason": "quality.voicemail_early_media"
            })
            .to_string()
            .into(),
        ))
        .await?;

        // Drain until PBX closes the quality WS on teardown.
        let _ = timeout(WAIT, async {
            while let Some(Ok(msg)) = ws.next().await {
                if msg.is_close() {
                    break;
                }
            }
        })
        .await;
        Ok::<_, anyhow::Error>(())
    });

    let alice_rtp = UdpSocket::bind("127.0.0.1:0").await?;
    let bob_rtp = UdpSocket::bind("127.0.0.1:0").await?;
    let alice_sdp = crate::common::test_helpers::pcmu_sdp("127.0.0.1", alice_rtp.local_addr()?.port());
    let bob_sdp = crate::common::test_helpers::pcmu_sdp("127.0.0.1", bob_rtp.local_addr()?.port());

    let call = alice.make_call("bob", Some(alice_sdp));
    let callee_flow = async {
        let (bob_id, offer) = wait_for_event(&bob, |event| match event {
            TestUaEvent::IncomingCall(id, offer) => Some((id, offer)),
            _ => None,
        })
        .await
        .context("callee did not receive INVITE")?;
        let pbx_rtp_target = rustpbx::sipflow::extract_rtp_addr(
            &offer.context("callee INVITE missing SDP offer")?,
        )
        .context("callee SDP missing RTP address")?;

        bob.send_ringing(&bob_id, Some(bob_sdp)).await?;

        // Stream early-media PCMU RTP toward PBX while keeping the dialog unanswered.
        let rtp_sender = tokio::spawn(async move {
            for seq in 0..40u16 {
                let packet = RtpPacket::new(
                    0,
                    seq,
                    u32::from(seq) * 160,
                    0x22334455,
                    vec![0x00; 160],
                )
                .encode();
                let _ = bob_rtp.send_to(&packet, &pbx_rtp_target).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        // Quality service must trigger SIP CANCEL to bob well before the 30s ring timeout.
        wait_for_event(&bob, |event| match event {
            TestUaEvent::CallTerminated(id) if id == bob_id => Some(()),
            _ => None,
        })
        .await
        .context("callee did not receive SIP CANCEL after live_quality hangup")?;
        rtp_sender.abort();
        Ok::<_, anyhow::Error>(())
    };

    let (call_res, callee_res) = tokio::join!(timeout(WAIT * 3, call), callee_flow);
    callee_res?;
    quality_task.await??;
    assert_eq!(
        call_res?.unwrap_err().to_string(),
        "Call failed: 487 Request Terminated"
    );

    let records = server
        .cdr_capture
        .wait_for_records(1, WAIT)
        .await
        .context("CDR record missing after early live_quality hangup")?;
    let record = &records[0];
    assert_eq!(record.hangup_reason, Some(CallRecordHangupReason::Autohangup));
    let trace = record
        .details
        .metadata
        .as_ref()
        .and_then(|m| m.get("trace"))
        .and_then(|v| v.as_array())
        .context("CDR missing trace array")?;
    assert!(
        trace.iter().any(|e| e["code"] == "quality.early_signal"),
        "pre-answer Trace command must be recorded in CDR trace: {trace:?}"
    );
    assert!(
        trace.iter().any(|e| e["kind"] == "end"
            && e["detail"]["source"] == "realtime_quality"
            && e["detail"]["reason"] == "quality.voicemail_early_media"),
        "CDR end trace must carry realtime_quality hangup detail: {trace:?}"
    );

    server.stop();
    Ok(())
}

fn sdp_with_g729_and_pcmu(ip: &str, port: u16) -> String {
    format!(
        "v=0\r\n\
         o=test 123 456 IN IP4 {ip}\r\n\
         s=test\r\n\
         c=IN IP4 {ip}\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP 18 0\r\n\
         a=rtpmap:18 G729/8000\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=sendrecv\r\n"
    )
}

fn g729_only_sdp(ip: &str, port: u16) -> String {
    format!(
        "v=0\r\n\
         o=test 123 457 IN IP4 {ip}\r\n\
         s=test\r\n\
         c=IN IP4 {ip}\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP 18\r\n\
         a=rtpmap:18 G729/8000\r\n\
         a=sendrecv\r\n"
    )
}

/// Separate 183 early-media quality decodes G.729 early media, intercepts on
/// hangup before 200 OK by sending SIP CANCEL downstream and the configured
/// 480 status code upstream, and records the configured CDR hangup_reason.
#[tokio::test]
async fn test_early_media_quality_g729_intercept_returns_480_and_cancels_callee() -> Result<()> {
    use crate::common::e2e_test_server::E2eTestServerInject;
    use crate::common::rtp_utils::RtpPacket;
    use futures::{SinkExt, StreamExt};
    use rustpbx::call::quality::{QualityConfig, QualitySides};
    use rustpbx::callrecord::CallRecordHangupReason;
    use tokio_tungstenite::tungstenite::Message;

    let quality_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let quality_url = format!("ws://{}", quality_listener.local_addr()?);

    let config = ProxyConfig {
        media_proxy: MediaProxyMode::All,
        max_ring_time: Some(30),
        early_quality: Some(QualityConfig {
            enabled: true,
            url: quality_url,
            sides: QualitySides::Callee,
            reject_code: Some(480),
            hangup_reason: Some(CallRecordHangupReason::AnswerMachine),
            ..Default::default()
        }),
        ..Default::default()
    };
    let server =
        E2eTestServer::start_with_inject(config, E2eTestServerInject::default()).await?;
    let alice = server.create_ua("alice").await?;
    let bob = server.create_ua("bob").await?;

    let quality_task = tokio::spawn(async move {
        let (socket, _) = timeout(WAIT, quality_listener.accept())
            .await
            .context("early-media quality WS did not connect on 183")??;
        let mut ws = tokio_tungstenite::accept_async(socket).await?;
        let start = timeout(WAIT, ws.next())
            .await
            .context("early-media quality WS did not send start message")?
            .context("early-media quality WS closed before start")??;
        let start_json: serde_json::Value = serde_json::from_str(start.to_text()?)?;
        assert_eq!(start_json["side"], "callee");
        assert_eq!(start_json["sample_rate"], 8000);

        // Wait for non-silent decoded PCM16LE audio from the G.729 183 stream.
        timeout(WAIT, async {
            while let Some(msg) = ws.next().await {
                let msg = msg?;
                if msg.is_binary() {
                    let pcm = msg.into_data();
                    if pcm
                        .chunks_exact(2)
                        .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 500)
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            }
            anyhow::bail!("early-media quality WS closed before receiving decoded G.729 PCM")
        })
        .await??;

        ws.send(Message::Text(
            serde_json::json!({
                "type": "hangup",
                "reason": "voicemail_183_g729"
            })
            .to_string()
            .into(),
        ))
        .await?;

        let _ = timeout(WAIT, async {
            while let Some(Ok(msg)) = ws.next().await {
                if msg.is_close() {
                    break;
                }
            }
        })
        .await;
        Ok::<_, anyhow::Error>(())
    });

    let alice_rtp = UdpSocket::bind("127.0.0.1:0").await?;
    let bob_rtp = UdpSocket::bind("127.0.0.1:0").await?;
    let alice_sdp = sdp_with_g729_and_pcmu("127.0.0.1", alice_rtp.local_addr()?.port());
    let bob_sdp = g729_only_sdp("127.0.0.1", bob_rtp.local_addr()?.port());

    let call = alice.make_call("bob", Some(alice_sdp));
    let callee_flow = async {
        let (bob_id, offer) = wait_for_event(&bob, |event| match event {
            TestUaEvent::IncomingCall(id, offer) => Some((id, offer)),
            _ => None,
        })
        .await
        .context("callee did not receive INVITE")?;
        let pbx_rtp_target = rustpbx::sipflow::extract_rtp_addr(
            &offer.context("callee INVITE missing SDP offer")?,
        )
        .context("callee SDP missing RTP address")?;

        bob.send_ringing(&bob_id, Some(bob_sdp)).await?;

        // Encode a 440 Hz tone as G.729 (PT 18) and stream early media toward PBX.
        let rtp_sender = tokio::spawn(async move {
            let mut enc = audio_codec::create_encoder(audio_codec::CodecType::G729);
            let sine: Vec<i16> = (0..160)
                .map(|i| {
                    ((i as f32 * 440.0 * std::f32::consts::TAU / 8000.0).sin() * 14_000.0) as i16
                })
                .collect();
            for seq in 0..40u16 {
                let payload = enc.encode(&sine);
                let packet =
                    RtpPacket::new(18, seq, u32::from(seq) * 160, 0x33445566, payload).encode();
                let _ = bob_rtp.send_to(&packet, &pbx_rtp_target).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        wait_for_event(&bob, |event| match event {
            TestUaEvent::CallTerminated(id) if id == bob_id => Some(()),
            _ => None,
        })
        .await
        .context("callee did not receive SIP CANCEL after early-media quality intercept")?;
        rtp_sender.abort();
        Ok::<_, anyhow::Error>(())
    };

    let (call_res, callee_res) = tokio::join!(timeout(WAIT * 3, call), callee_flow);
    callee_res?;
    quality_task.await??;
    assert_eq!(
        call_res?.unwrap_err().to_string(),
        "Call failed: 480 Temporarily Unavailable"
    );

    let records = server
        .cdr_capture
        .wait_for_records(1, WAIT)
        .await
        .context("CDR record missing after early-media quality intercept")?;
    let record = &records[0];
    assert_eq!(record.status_code, 480);
    assert_eq!(
        record.hangup_reason,
        Some(CallRecordHangupReason::AnswerMachine)
    );

    server.stop();
    Ok(())
}

/// Separate 183 (`intercept: false`, PCMU) and 200 OK (`auto_hangup: true`, G.729)
/// run as independent connections: a 183 hit is trace-only (does not cancel),
/// the 183 WS stops on 200 OK, and the 200 OK WS attaches fresh to the new G.729
/// codec and hangs up with the configured post-answer reason.
#[tokio::test]
async fn test_separated_early_media_trace_only_and_post_answer_g729_switch() -> Result<()> {
    use crate::common::e2e_test_server::E2eTestServerInject;
    use crate::common::rtp_utils::RtpPacket;
    use futures::{SinkExt, StreamExt};
    use rustpbx::call::quality::{QualityConfig, QualitySides};
    use rustpbx::callrecord::CallRecordHangupReason;
    use tokio_tungstenite::tungstenite::Message;

    let early_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let early_url = format!("ws://{}", early_listener.local_addr()?);
    let post_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let post_url = format!("ws://{}", post_listener.local_addr()?);

    let mut early_params = serde_json::Map::new();
    early_params.insert("phase".into(), serde_json::json!("183"));
    let mut post_params = serde_json::Map::new();
    post_params.insert("phase".into(), serde_json::json!("200"));

    let config = ProxyConfig {
        media_proxy: MediaProxyMode::All,
        max_ring_time: Some(30),
        quality: Some(QualityConfig {
            enabled: true,
            url: post_url,
            sides: QualitySides::Callee,
            parameters: post_params,
            hangup_reason: Some(CallRecordHangupReason::AnswerMachine),
            ..Default::default()
        }),
        early_quality: Some(QualityConfig {
            enabled: true,
            url: early_url,
            sides: QualitySides::Callee,
            parameters: early_params,
            ..Default::default()
        }),
        ..Default::default()
    };
    let server =
        E2eTestServer::start_with_inject(config, E2eTestServerInject::default()).await?;
    let alice = server.create_ua("alice").await?;
    let bob = server.create_ua("bob").await?;

    let (early_hit_tx, early_hit_rx) = tokio::sync::oneshot::channel::<()>();

    let early_task = tokio::spawn(async move {
        let (socket, _) = timeout(WAIT, early_listener.accept())
            .await
            .context("early-media quality WS did not connect")??;
        let mut ws = tokio_tungstenite::accept_async(socket).await?;
        let start = timeout(WAIT, ws.next())
            .await
            .context("early-media WS missing start")?
            .context("early-media WS closed")??;
        let start_json: serde_json::Value = serde_json::from_str(start.to_text()?)?;
        assert_eq!(start_json["parameters"]["phase"], "183");

        // Wait for non-silent PCMU audio during 183, then emit a hangup hit
        // which MUST be suppressed because intercept == false.
        timeout(WAIT, async {
            while let Some(msg) = ws.next().await {
                let msg = msg?;
                if msg.is_binary() {
                    let pcm = msg.into_data();
                    if pcm
                        .chunks_exact(2)
                        .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 500)
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            }
            anyhow::bail!("early-media WS closed before PCMU audio")
        })
        .await??;

        // Service emits a calltrace event without hangup (e.g. hangup_on_beep=false).
        ws.send(Message::Text(
            serde_json::json!({
                "type": "calltrace",
                "kind": "quality",
                "code": "quality.early_detect_only",
                "message": "early media detected without hangup"
            })
            .to_string()
            .into(),
        ))
        .await?;
        let _ = early_hit_tx.send(());

        // Early-media WS must close once 200 OK answers the call.
        timeout(WAIT, async {
            while let Some(msg) = ws.next().await {
                if matches!(msg, Ok(Message::Close(_)) | Err(_)) {
                    return Ok::<_, anyhow::Error>(());
                }
            }
            Ok(())
        })
        .await??;
        Ok::<_, anyhow::Error>(())
    });

    let post_task = tokio::spawn(async move {
        let (socket, _) = timeout(WAIT * 2, post_listener.accept())
            .await
            .context("post-answer quality WS did not connect on 200 OK")??;
        let mut ws = tokio_tungstenite::accept_async(socket).await?;
        let start = timeout(WAIT, ws.next())
            .await
            .context("post-answer WS missing start")?
            .context("post-answer WS closed")??;
        let start_json: serde_json::Value = serde_json::from_str(start.to_text()?)?;
        assert_eq!(start_json["parameters"]["phase"], "200");
        assert_eq!(start_json["sample_rate"], 8000);

        // Wait for non-silent decoded G.729 PCM after the 183 PCMU -> 200 OK G.729 switch.
        timeout(WAIT, async {
            while let Some(msg) = ws.next().await {
                let msg = msg?;
                if msg.is_binary() {
                    let pcm = msg.into_data();
                    if pcm
                        .chunks_exact(2)
                        .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 500)
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            }
            anyhow::bail!("post-answer WS closed before receiving decoded G.729 PCM")
        })
        .await??;

        ws.send(Message::Text(
            serde_json::json!({
                "type": "hangup",
                "reason": "post_answer_vm"
            })
            .to_string()
            .into(),
        ))
        .await?;
        Ok::<_, anyhow::Error>(())
    });

    let alice_rtp = UdpSocket::bind("127.0.0.1:0").await?;
    let bob_rtp = UdpSocket::bind("127.0.0.1:0").await?;
    let bob_port = bob_rtp.local_addr()?.port();
    let alice_sdp = sdp_with_g729_and_pcmu("127.0.0.1", alice_rtp.local_addr()?.port());
    let bob_early_pcmu_sdp = crate::common::test_helpers::pcmu_sdp("127.0.0.1", bob_port);
    let bob_answer_g729_sdp = g729_only_sdp("127.0.0.1", bob_port);

    let call = alice.make_call("bob", Some(alice_sdp));
    let callee_flow = async {
        let (bob_id, offer) = wait_for_event(&bob, |event| match event {
            TestUaEvent::IncomingCall(id, offer) => Some((id, offer)),
            _ => None,
        })
        .await
        .context("callee did not receive INVITE")?;
        let pbx_rtp_target = rustpbx::sipflow::extract_rtp_addr(
            &offer.context("callee INVITE missing SDP offer")?,
        )
        .context("callee SDP missing RTP address")?;

        // 183 with PCMU
        bob.send_ringing(&bob_id, Some(bob_early_pcmu_sdp)).await?;
        let bob_rtp = std::sync::Arc::new(bob_rtp);
        let early_rtp_sock = bob_rtp.clone();
        let early_target = pbx_rtp_target.clone();
        let early_rtp_sender = tokio::spawn(async move {
            for seq in 0..40u16 {
                let packet =
                    RtpPacket::new(0, seq, u32::from(seq) * 160, 0x44556677, vec![0x00; 160])
                        .encode();
                let _ = early_rtp_sock.send_to(&packet, &early_target).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        // Wait until the 183 hit was sent, then wait briefly to verify call was NOT cancelled.
        timeout(WAIT, early_hit_rx).await??;
        tokio::time::sleep(Duration::from_millis(150)).await;
        early_rtp_sender.abort();

        // Answer 200 OK with G.729 (codec switched from PCMU -> G.729)
        bob.answer_call(&bob_id, Some(bob_answer_g729_sdp)).await?;
        let post_rtp_sender = tokio::spawn(async move {
            let mut enc = audio_codec::create_encoder(audio_codec::CodecType::G729);
            let sine: Vec<i16> = (0..160)
                .map(|i| {
                    ((i as f32 * 440.0 * std::f32::consts::TAU / 8000.0).sin() * 14_000.0) as i16
                })
                .collect();
            for seq in 100..160u16 {
                let payload = enc.encode(&sine);
                let packet =
                    RtpPacket::new(18, seq, u32::from(seq) * 160, 0x55667788, payload).encode();
                let _ = bob_rtp.send_to(&packet, &pbx_rtp_target).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        wait_for_event(&bob, |event| match event {
            TestUaEvent::CallTerminated(id) if id == bob_id => Some(()),
            _ => None,
        })
        .await
        .context("callee did not receive BYE after post-answer quality hangup")?;
        post_rtp_sender.abort();
        Ok::<_, anyhow::Error>(())
    };

    let (call_res, callee_res) = tokio::join!(timeout(WAIT * 3, call), callee_flow);
    callee_res?;
    let _alice_id = call_res??;
    early_task.await??;
    post_task.await??;

    let records = server
        .cdr_capture
        .wait_for_records(1, WAIT)
        .await
        .context("CDR record missing after post-answer quality hangup")?;
    let record = &records[0];
    assert_eq!(
        record.hangup_reason,
        Some(CallRecordHangupReason::AnswerMachine)
    );
    let trace = record
        .details
        .metadata
        .as_ref()
        .and_then(|m| m.get("trace"))
        .and_then(|v| v.as_array())
        .context("CDR missing trace array")?;
    assert!(
        trace.iter().any(|e| e["code"] == "quality.early_detect_only"),
        "CDR trace must record early-media calltrace event: {trace:?}"
    );
    assert!(
        trace.iter().any(|e| e["kind"] == "end"
            && e["detail"]["source"] == "realtime_quality"
            && e["detail"]["phase"] == "accepted"
            && e["detail"]["reason"] == "post_answer_vm"),
        "CDR end trace must carry post-answer quality hangup detail: {trace:?}"
    );

    server.stop();
    Ok(())
}

/// Full 3-route × 2-policy matrix E2E test with real callee audio (PCMU & G.729):
/// - Case 1b: Route 1 (Early only) — early detects without hangup, closes on 200 OK, accepted WS never connects
/// - Case 2:  Route 2 (Accepted only) — early WS never connects on 183, accepted WS decodes G.729 on 200 OK & hangs up with BySystem
/// - Case 3a: Route 3 (Both) — early hits on 183 G.729 with custom reject_code=486 & AnswerMachine; accepted WS never connects
#[tokio::test]
async fn test_early_and_accepted_quality_matrix_e2e() -> Result<()> {
    use crate::common::e2e_test_server::E2eTestServerInject;
    use crate::common::rtp_utils::RtpPacket;
    use futures::{SinkExt, StreamExt};
    use rustpbx::call::quality::{QualityConfig, QualitySides};
    use rustpbx::callrecord::CallRecordHangupReason;
    use tokio_tungstenite::tungstenite::Message;

    fn g729_tone_frames(count: u16, start_seq: u16, ssrc: u32) -> Vec<Vec<u8>> {
        let mut enc = audio_codec::create_encoder(audio_codec::CodecType::G729);
        let sine: Vec<i16> = (0..160)
            .map(|i| {
                ((i as f32 * 440.0 * std::f32::consts::TAU / 8000.0).sin() * 14_000.0) as i16
            })
            .collect();
        (0..count)
            .map(|i| {
                let seq = start_seq + i;
                RtpPacket::new(18, seq, u32::from(seq) * 160, ssrc, enc.encode(&sine)).encode()
            })
            .collect()
    }

    // ── Case 1b: Route 1 (Early only, no hangup) → closes on 200 OK, accepted WS never connects ──
    {
        let early_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let early_url = format!("ws://{}", early_listener.local_addr()?);
        let accepted_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let accepted_url = format!("ws://{}", accepted_listener.local_addr()?);

        let config = ProxyConfig {
            media_proxy: MediaProxyMode::All,
            max_ring_time: Some(30),
            quality: Some(QualityConfig {
                enabled: false,
                url: accepted_url,
                sides: QualitySides::Callee,
                ..Default::default()
            }),
            early_quality: Some(QualityConfig {
                enabled: true,
                url: early_url,
                reject_code: Some(480),
                hangup_reason: Some(CallRecordHangupReason::AnswerMachine),
                ..Default::default()
            }),
            ..Default::default()
        };
        let server = E2eTestServer::start_with_inject(config, E2eTestServerInject::default()).await?;
        let alice = server.create_ua("alice").await?;
        let bob = server.create_ua("bob").await?;

        let (early_seen_tx, early_seen_rx) = tokio::sync::oneshot::channel::<()>();
        let early_task = tokio::spawn(async move {
            let (socket, _) = timeout(WAIT, early_listener.accept()).await??;
            let mut ws = tokio_tungstenite::accept_async(socket).await?;
            let _start = timeout(WAIT, ws.next()).await.unwrap().unwrap()?;
            timeout(WAIT, async {
                while let Some(msg) = ws.next().await {
                    let msg = msg?;
                    if msg.is_binary()
                        && msg
                            .into_data()
                            .chunks_exact(2)
                            .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 500)
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
                anyhow::bail!("early WS closed before audio")
            })
            .await??;
            let _ = early_seen_tx.send(());
            // Must close once 200 OK arrives.
            timeout(WAIT, async {
                while let Some(msg) = ws.next().await {
                    if matches!(msg, Ok(Message::Close(_)) | Err(_)) {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
                Ok(())
            })
            .await??;
            Ok::<_, anyhow::Error>(())
        });

        let alice_rtp = UdpSocket::bind("127.0.0.1:0").await?;
        let bob_rtp = UdpSocket::bind("127.0.0.1:0").await?;
        let bob_port = bob_rtp.local_addr()?.port();
        let alice_sdp = sdp_with_g729_and_pcmu("127.0.0.1", alice_rtp.local_addr()?.port());
        let bob_sdp = g729_only_sdp("127.0.0.1", bob_port);

        let call = alice.make_call("bob", Some(alice_sdp));
        let callee_flow = async {
            let (bob_id, offer) = wait_for_event(&bob, |e| match e {
                TestUaEvent::IncomingCall(id, offer) => Some((id, offer)),
                _ => None,
            })
            .await
            .context("1b: callee did not receive INVITE")?;
            let target = rustpbx::sipflow::extract_rtp_addr(&offer.unwrap()).unwrap();
            bob.send_ringing(&bob_id, Some(bob_sdp.clone())).await?;
            let frames = g729_tone_frames(30, 0, 0x11112222);
            let rtp_task = tokio::spawn(async move {
                for pkt in frames {
                    let _ = bob_rtp.send_to(&pkt, &target).await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            timeout(WAIT, early_seen_rx).await??;
            bob.answer_call(&bob_id, Some(bob_sdp)).await?;
            rtp_task.abort();
            Ok::<_, anyhow::Error>(bob_id)
        };
        let (call_res, callee_res) = tokio::join!(timeout(WAIT * 3, call), callee_flow);
        let alice_id = call_res??;
        let _bob_id = callee_res?;
        early_task.await??;
        // Accepted WS must NOT connect on Route 1 (Early only).
        assert!(
            tokio::time::timeout(Duration::from_millis(250), accepted_listener.accept())
                .await
                .is_err(),
            "1b: accepted WS must not connect when only early_quality is enabled"
        );
        alice.hangup(&alice_id).await?;
        server.stop();
    }

    // ── Case 2: Route 2 (Accepted only) → early WS never connects; accepted WS decodes G.729 & hangs up with BySystem ──
    {
        let early_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let early_url = format!("ws://{}", early_listener.local_addr()?);
        let accepted_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let accepted_url = format!("ws://{}", accepted_listener.local_addr()?);

        let config = ProxyConfig {
            media_proxy: MediaProxyMode::All,
            max_ring_time: Some(30),
            quality: Some(QualityConfig {
                enabled: true,
                url: accepted_url,
                sides: QualitySides::Callee,
                hangup_reason: Some(CallRecordHangupReason::BySystem),
                ..Default::default()
            }),
            early_quality: Some(QualityConfig {
                enabled: false,
                url: early_url,
                ..Default::default()
            }),
            ..Default::default()
        };
        let server = E2eTestServer::start_with_inject(config, E2eTestServerInject::default()).await?;
        let alice = server.create_ua("alice").await?;
        let bob = server.create_ua("bob").await?;

        let accepted_task = tokio::spawn(async move {
            let (socket, _) = timeout(WAIT * 2, accepted_listener.accept()).await??;
            let mut ws = tokio_tungstenite::accept_async(socket).await?;
            let _start = timeout(WAIT, ws.next()).await.unwrap().unwrap()?;
            timeout(WAIT, async {
                while let Some(msg) = ws.next().await {
                    let msg = msg?;
                    if msg.is_binary()
                        && msg
                            .into_data()
                            .chunks_exact(2)
                            .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 500)
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
                anyhow::bail!("accepted WS closed before G.729 audio")
            })
            .await??;
            ws.send(Message::Text(
                serde_json::json!({"type": "hangup", "reason": "accepted_only_hit"})
                    .to_string()
                    .into(),
            ))
            .await?;
            Ok::<_, anyhow::Error>(())
        });

        let alice_rtp = UdpSocket::bind("127.0.0.1:0").await?;
        let bob_rtp = UdpSocket::bind("127.0.0.1:0").await?;
        let bob_port = bob_rtp.local_addr()?.port();
        let alice_sdp = sdp_with_g729_and_pcmu("127.0.0.1", alice_rtp.local_addr()?.port());
        let bob_sdp = g729_only_sdp("127.0.0.1", bob_port);

        let call = alice.make_call("bob", Some(alice_sdp));
        let callee_flow = async {
            let (bob_id, offer) = wait_for_event(&bob, |e| match e {
                TestUaEvent::IncomingCall(id, offer) => Some((id, offer)),
                _ => None,
            })
            .await
            .context("2: callee did not receive INVITE")?;
            let target = rustpbx::sipflow::extract_rtp_addr(&offer.unwrap()).unwrap();
            bob.send_ringing(&bob_id, Some(bob_sdp.clone())).await?;
            // Early WS must NOT connect on 183.
            assert!(
                tokio::time::timeout(Duration::from_millis(250), early_listener.accept())
                    .await
                    .is_err(),
                "2: early WS must not connect when early_quality is disabled"
            );
            bob.answer_call(&bob_id, Some(bob_sdp)).await?;
            let frames = g729_tone_frames(40, 0, 0x22223333);
            let rtp_task = tokio::spawn(async move {
                for pkt in frames {
                    let _ = bob_rtp.send_to(&pkt, &target).await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            wait_for_event(&bob, |e| match e {
                TestUaEvent::CallTerminated(id) if id == bob_id => Some(()),
                _ => None,
            })
            .await
            .context("2: callee did not receive BYE")?;
            rtp_task.abort();
            Ok::<_, anyhow::Error>(())
        };
        let (call_res, callee_res) = tokio::join!(timeout(WAIT * 3, call), callee_flow);
        let _alice_id = call_res??;
        callee_res?;
        accepted_task.await??;

        let records = server
            .cdr_capture
            .wait_for_records(1, WAIT)
            .await
            .context("CDR record missing")?;
        assert_eq!(records[0].hangup_reason, Some(CallRecordHangupReason::BySystem));
        server.stop();
    }

    // ── Case 3a: Route 3 (Both) — early hits on 183 G.729 with custom reject_code=486 & AnswerMachine ──
    {
        let early_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let early_url = format!("ws://{}", early_listener.local_addr()?);
        let accepted_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let accepted_url = format!("ws://{}", accepted_listener.local_addr()?);

        let config = ProxyConfig {
            media_proxy: MediaProxyMode::All,
            max_ring_time: Some(30),
            quality: Some(QualityConfig {
                enabled: true,
                url: accepted_url,
                sides: QualitySides::Callee,
                hangup_reason: Some(CallRecordHangupReason::BySystem),
                ..Default::default()
            }),
            early_quality: Some(QualityConfig {
                enabled: true,
                url: early_url,
                reject_code: Some(486),
                hangup_reason: Some(CallRecordHangupReason::AnswerMachine),
                ..Default::default()
            }),
            ..Default::default()
        };
        let server = E2eTestServer::start_with_inject(config, E2eTestServerInject::default()).await?;
        let alice = server.create_ua("alice").await?;
        let bob = server.create_ua("bob").await?;

        let early_task = tokio::spawn(async move {
            let (socket, _) = timeout(WAIT, early_listener.accept()).await??;
            let mut ws = tokio_tungstenite::accept_async(socket).await?;
            let _start = timeout(WAIT, ws.next()).await.unwrap().unwrap()?;
            timeout(WAIT, async {
                while let Some(msg) = ws.next().await {
                    let msg = msg?;
                    if msg.is_binary()
                        && msg
                            .into_data()
                            .chunks_exact(2)
                            .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 500)
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
                anyhow::bail!("3a: early WS closed before G.729 audio")
            })
            .await??;
            ws.send(Message::Text(
                serde_json::json!({"type": "hangup", "reason": "early_486_hit"})
                    .to_string()
                    .into(),
            ))
            .await?;
            Ok::<_, anyhow::Error>(())
        });

        let alice_rtp = UdpSocket::bind("127.0.0.1:0").await?;
        let bob_rtp = UdpSocket::bind("127.0.0.1:0").await?;
        let bob_port = bob_rtp.local_addr()?.port();
        let alice_sdp = sdp_with_g729_and_pcmu("127.0.0.1", alice_rtp.local_addr()?.port());
        let bob_sdp = g729_only_sdp("127.0.0.1", bob_port);

        let call = alice.make_call("bob", Some(alice_sdp));
        let callee_flow = async {
            let (bob_id, offer) = wait_for_event(&bob, |e| match e {
                TestUaEvent::IncomingCall(id, offer) => Some((id, offer)),
                _ => None,
            })
            .await
            .context("3a: callee did not receive INVITE")?;
            let target = rustpbx::sipflow::extract_rtp_addr(&offer.unwrap()).unwrap();
            bob.send_ringing(&bob_id, Some(bob_sdp)).await?;
            let frames = g729_tone_frames(40, 0, 0x33334444);
            let rtp_task = tokio::spawn(async move {
                for pkt in frames {
                    let _ = bob_rtp.send_to(&pkt, &target).await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            wait_for_event(&bob, |e| match e {
                TestUaEvent::CallTerminated(id) if id == bob_id => Some(()),
                _ => None,
            })
            .await
            .context("3a: callee did not receive CANCEL")?;
            rtp_task.abort();
            Ok::<_, anyhow::Error>(())
        };
        let (call_res, callee_res) = tokio::join!(timeout(WAIT * 3, call), callee_flow);
        callee_res?;
        early_task.await??;
        assert_eq!(call_res?.unwrap_err().to_string(), "Call failed: 486 Busy Here");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), accepted_listener.accept())
                .await
                .is_err(),
            "3a: accepted WS must not connect when early_quality intercepted before 200 OK"
        );
        let records = server
            .cdr_capture
            .wait_for_records(1, WAIT)
            .await
            .context("CDR record missing")?;
        assert_eq!(records[0].status_code, 486);
        assert_eq!(records[0].hangup_reason, Some(CallRecordHangupReason::AnswerMachine));
        server.stop();
    }

    Ok(())
}

/// RFC 3261 §15: when `CallCommand::Answer` sends 200 OK to the caller during
/// dialing (putting the caller dialog in `WaitAck`) and `CallCommand::Hangup`
/// arrives before the caller sends ACK, the callee must receive CANCEL, the
/// caller must NOT receive BYE while withholding ACK, and once the caller sends
/// ACK the PBX must send BYE to terminate the confirmed caller dialog.
#[tokio::test]
async fn test_setup_answer_then_hangup_defers_caller_bye_until_ack() -> Result<()> {
    use crate::common::e2e_test_server::E2eTestServerInject;
    use rsipstack::sip::{Response, SipMessage, prelude::ToTypedHeader};
    use rustpbx::call::domain::{CallCommand, HangupCommand, LegId};

    let mut users = crate::common::test_helpers::standard_test_users();
    for user in &mut users {
        if user.username == "bob" {
            user.allow_guest_calls = true;
        }
    }
    let server = E2eTestServer::start_with_inject(
        ProxyConfig {
            media_proxy: MediaProxyMode::All,
            ..Default::default()
        },
        E2eTestServerInject {
            users,
            ..Default::default()
        },
    )
    .await?;
    let bob = server.create_ua("bob").await?;

    let caller = UdpSocket::bind("127.0.0.1:0").await?;
    let caller_addr = caller.local_addr()?;
    let caller_rtp = RtpReceiver::bind(0).await?;
    let sdp = make_sdp(caller_rtp.port()?);
    let call_id = format!("waitack-hangup-{}", uuid::Uuid::new_v4().simple());
    let from_tag = "caller-waitack-tag";
    let pbx_addr = server.proxy_addr;

    let invite = format!(
        "INVITE sip:bob@{pbx_addr} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller_addr};branch=z9hG4bK-waitack-inv\r\n\
         Max-Forwards: 70\r\n\
         From: <sip:alice@{caller_addr}>;tag={from_tag}\r\n\
         To: <sip:bob@{pbx_addr}>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Contact: <sip:alice@{caller_addr};transport=udp>\r\n\
         Content-Type: application/sdp\r\n\
         Content-Length: {}\r\n\
         \r\n\
         {sdp}",
        sdp.len()
    );
    caller.send_to(invite.as_bytes(), pbx_addr).await?;

    let bob_id = wait_for_event(&bob, |event| match event {
        TestUaEvent::IncomingCall(id, _) => Some(id),
        _ => None,
    })
    .await
    .context("callee did not receive INVITE")?;
    bob.send_ringing(&bob_id, None).await?;

    let handle = wait_for_value(WAIT, || async {
        server
            .server_ref
            .active_call_registry
            .get_handle_by_call_id(&call_id)
    })
    .await
    .ok()
    .context("session handle not registered")?;

    // Answer the caller during dialing, then withhold ACK.
    handle.send_command(CallCommand::Answer {
        leg_id: LegId::from("caller"),
    })?;

    let (ok_resp, ok_source) = timeout(WAIT, async {
        let mut buf = [0u8; 8192];
        loop {
            let (len, src) = caller.recv_from(&mut buf).await?;
            if let Ok(SipMessage::Response(resp)) = SipMessage::try_from(&buf[..len])
                && resp.status_code == StatusCode::OK
            {
                return Ok::<(Response, std::net::SocketAddr), anyhow::Error>((resp, src));
            }
        }
    })
    .await
    .context("caller did not receive 200 OK after Answer")??;

    // Now hang up the session while the caller dialog is still in WaitAck.
    handle.send_command(CallCommand::Hangup(HangupCommand::all(None, None)))?;

    // Callee must be cancelled promptly.
    wait_for_event(&bob, |event| match event {
        TestUaEvent::CallTerminated(id) if id == bob_id => Some(()),
        _ => None,
    })
    .await
    .context("callee did not receive CANCEL after setup hangup")?;

    // While ACK is withheld, PBX must NOT send BYE to the caller (200 OK
    // retransmissions are expected).
    let premature_bye = timeout(Duration::from_millis(400), async {
        let mut buf = [0u8; 8192];
        loop {
            let (len, _) = caller.recv_from(&mut buf).await?;
            if let Ok(SipMessage::Request(req)) = SipMessage::try_from(&buf[..len])
                && req.method == Method::Bye
            {
                return Ok::<Request, anyhow::Error>(req);
            }
        }
    })
    .await;
    assert!(
        premature_bye.is_err(),
        "caller must not receive BYE before ACK (RFC 3261 §15), got: {premature_bye:?}"
    );

    // Send ACK for the 200 OK; PBX must now send BYE.
    let to_header = ok_resp.to_header()?.value().to_string();
    let ack_uri = ok_resp
        .contact_header()
        .ok()
        .and_then(|c| c.typed().ok())
        .map(|c| c.uri.to_string())
        .unwrap_or_else(|| format!("sip:bob@{pbx_addr}"));
    let ack = format!(
        "ACK {ack_uri} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller_addr};branch=z9hG4bK-waitack-ack\r\n\
         Max-Forwards: 70\r\n\
         From: <sip:alice@{caller_addr}>;tag={from_tag}\r\n\
         To: {to_header}\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 ACK\r\n\
         Content-Length: 0\r\n\
         \r\n"
    );
    caller.send_to(ack.as_bytes(), ok_source).await?;

    let (bye_req, bye_source) = timeout(WAIT, async {
        let mut buf = [0u8; 8192];
        loop {
            let (len, src) = caller.recv_from(&mut buf).await?;
            if let Ok(SipMessage::Request(req)) = SipMessage::try_from(&buf[..len])
                && req.method == Method::Bye
            {
                return Ok::<(Request, std::net::SocketAddr), anyhow::Error>((req, src));
            }
        }
    })
    .await
    .context("caller did not receive deferred BYE after sending ACK")??;
    assert_eq!(bye_req.call_id_header()?.value(), call_id);

    let bye_ok = server
        .server_ref
        .endpoint
        .inner
        .make_response(&bye_req, StatusCode::OK, None);
    caller
        .send_to(bye_ok.to_string().as_bytes(), bye_source)
        .await?;

    server.stop();
    Ok(())
}

/// A pre-answer `CallCommand::Reject` with reason `"busy"` must reject the
/// caller with `486 Busy Here` and CANCEL the ringing callee.
#[tokio::test]
async fn test_setup_reject_with_busy_sends_486_and_cancels_callee() -> Result<()> {
    use rustpbx::call::domain::{CallCommand, LegId};

    let server = E2eTestServer::start_with_mode(MediaProxyMode::All).await?;
    let alice = server.create_ua("alice").await?;
    let bob = server.create_ua("bob").await?;
    let rtp = RtpReceiver::bind(0).await?;

    let call = alice.make_call("bob", Some(make_sdp(rtp.port()?)));
    let reject_flow = async {
        let bob_id = wait_for_event(&bob, |event| match event {
            TestUaEvent::IncomingCall(id, _) => Some(id),
            _ => None,
        })
        .await
        .context("callee did not receive INVITE")?;
        bob.send_ringing(&bob_id, None).await?;

        let handle = wait_for_value(WAIT, || async {
            server
                .server_ref
                .active_call_registry
                .handles_snapshot()
                .into_iter()
                .next()
        })
        .await
        .ok()
        .context("session handle not registered")?;
        handle.send_command(CallCommand::Reject {
            leg_id: LegId::from("caller"),
            reason: Some("busy".to_string()),
        })?;

        wait_for_event(&bob, |event| match event {
            TestUaEvent::CallTerminated(id) if id == bob_id => Some(()),
            _ => None,
        })
        .await
        .context("callee did not receive CANCEL after setup reject")?;
        Ok::<_, anyhow::Error>(())
    };

    let (call_res, reject_res) = tokio::join!(timeout(WAIT * 3, call), reject_flow);
    reject_res?;
    assert_eq!(call_res?.unwrap_err().to_string(), "Call failed: 486 Busy Here");

    server.stop();
    Ok(())
}

/// A pre-answer `CallCommand::Hangup` carrying a non-rejection status code like
/// `Some(200)` (e.g. RWI/Console normal clearing) must NOT answer the caller
/// with 200 OK; it must reject the caller with 487 and CANCEL the callee.
#[tokio::test]
async fn test_setup_hangup_with_200_rejects_caller_with_487() -> Result<()> {
    use rustpbx::call::domain::{CallCommand, HangupCommand};

    let server = E2eTestServer::start_with_mode(MediaProxyMode::All).await?;
    let alice = server.create_ua("alice").await?;
    let bob = server.create_ua("bob").await?;
    let rtp = RtpReceiver::bind(0).await?;

    let call = alice.make_call("bob", Some(make_sdp(rtp.port()?)));
    let hangup_flow = async {
        let bob_id = wait_for_event(&bob, |event| match event {
            TestUaEvent::IncomingCall(id, _) => Some(id),
            _ => None,
        })
        .await
        .context("callee did not receive INVITE")?;
        bob.send_ringing(&bob_id, None).await?;

        let handle = wait_for_value(WAIT, || async {
            server
                .server_ref
                .active_call_registry
                .handles_snapshot()
                .into_iter()
                .next()
        })
        .await
        .ok()
        .context("session handle not registered")?;
        handle.send_command(CallCommand::Hangup(HangupCommand::all(None, Some(200))))?;

        wait_for_event(&bob, |event| match event {
            TestUaEvent::CallTerminated(id) if id == bob_id => Some(()),
            _ => None,
        })
        .await
        .context("callee did not receive CANCEL after code-200 setup hangup")?;
        Ok::<_, anyhow::Error>(())
    };

    let (call_res, hangup_res) = tokio::join!(timeout(WAIT * 3, call), hangup_flow);
    hangup_res?;
    assert_eq!(
        call_res?.unwrap_err().to_string(),
        "Call failed: 487 Request Terminated"
    );

    server.stop();
    Ok(())
}
