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
