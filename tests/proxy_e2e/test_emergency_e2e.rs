//! `[proxy.emergency]`: only the whole dialled number is an emergency number,
//! and only calls from extensions are sent to `emergency_trunk`.

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::test_helpers::pcmu_sdp;
use crate::common::test_ua::{TestUa, TestUaConfig, TestUaEvent};
use crate::common::wait::wait_for_value;
use anyhow::Result;
use rsipstack::dialog::DialogId;
use rustpbx::call::SipUser;
use rustpbx::config::{MediaProxyMode, ProxyConfig};
use rustpbx::proxy::routing::TrunkConfig;
use std::sync::Arc;
use std::time::Duration;

/// The passwords `E2eTestServer::create_ua` registers with.
fn user(id: u64, name: &str, password: &str) -> SipUser {
    SipUser {
        id,
        username: name.to_string(),
        password: Some(password.to_string()),
        enabled: true,
        realm: Some("127.0.0.1".to_string()),
        voicemail_disabled: true,
        ..Default::default()
    }
}

struct Setup {
    server: E2eTestServer,
    /// Bare UA standing in for the provider behind `pstn-trunk`, which is
    /// also the `emergency_trunk`.
    carrier: Arc<TestUa>,
    alice: Arc<TestUa>,
}

impl Setup {
    /// Extensions alice, 110 and 6110; `110` is the only emergency number.
    async fn start() -> Result<Self> {
        let carrier_port = portpicker::pick_unused_port().expect("free port");
        let mut config = ProxyConfig {
            media_proxy: MediaProxyMode::All,
            acl_rules: Some(vec!["allow all".to_string()]),
            ..Default::default()
        };
        // Not `110@`: a URI on the PBX's own host resolves to the registered
        // extension 110 instead of the carrier.
        let emergency = format!(
            "enabled = true\nnumbers = [\"110\"]\nemergency_trunk = \"sip:emergency@127.0.0.1:{carrier_port}\""
        );
        config.emergency = Some(toml::from_str(&emergency)?);
        config.trunks.insert(
            "pstn-trunk".to_string(),
            TrunkConfig {
                dest: format!("127.0.0.1:{carrier_port}"),
                // With the port: the phones send from the same address.
                inbound_hosts: vec![format!("127.0.0.1:{carrier_port}")],
                ..Default::default()
            },
        );
        let server = E2eTestServer::start_with_inject(
            config,
            E2eTestServerInject {
                users: vec![
                    user(1, "alice", "password123"),
                    user(2, "110", "password"),
                    user(3, "6110", "password"),
                ],
                // Identifies the carrier as `pstn-trunk`.
                register_acl: true,
                ..Default::default()
            },
        )
        .await?;

        let mut carrier = TestUa::new(TestUaConfig {
            webrtc: false,
            username: "carrier".to_string(),
            password: String::new(),
            realm: "127.0.0.1".to_string(),
            local_port: carrier_port,
            proxy_addr: server.proxy_addr,
        });
        carrier.start().await?;
        let alice = Arc::new(server.create_ua("alice").await?);
        Ok(Self {
            server,
            carrier: Arc::new(carrier),
            alice,
        })
    }

    /// `caller` dials `number`, `callee` answers. Returns the user part of the
    /// To header `callee` received.
    async fn answered_call(
        &self,
        caller: &Arc<TestUa>,
        number: &str,
        callee: &TestUa,
    ) -> Result<String> {
        let dialling = caller.clone();
        let dialled = number.to_string();
        let call = rustpbx::utils::spawn(async move {
            dialling
                .make_call(&dialled, Some(pcmu_sdp("127.0.0.1", 40000)))
                .await
        });
        let id = incoming(callee)
            .await
            .ok_or_else(|| anyhow::anyhow!("{number}: the callee never got the INVITE"))?;
        callee
            .answer_call(&id, Some(pcmu_sdp("127.0.0.1", 40010)))
            .await?;
        let caller_id = call.await??;
        let to = callee
            .incoming_invite_header(&id, "To")
            .await
            .expect("To header");
        caller.hangup(&caller_id).await.ok();
        let (_, rest) = to.split_once("sip:").expect("SIP URI in To");
        Ok(rest.split('@').next().unwrap_or_default().to_string())
    }

    async fn carrier_was_called(&self) -> Result<bool> {
        Ok(received_invite(&self.carrier).await?.is_some())
    }
}

/// Dialog of an INVITE that reached `ua` since the last call. The UA reports its
/// own outgoing calls as `IncomingCall` too; those have no stored headers.
async fn received_invite(ua: &TestUa) -> Result<Option<DialogId>> {
    for event in ua.process_dialog_events().await? {
        if let TestUaEvent::IncomingCall(id, _) = event
            && ua.incoming_invite_header(&id, "To").await.is_some()
        {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

async fn incoming(ua: &TestUa) -> Option<DialogId> {
    wait_for_value(Duration::from_secs(5), || async {
        received_invite(ua).await.ok().flatten()
    })
    .await
    .ok()
}

#[tokio::test]
async fn emergency_number_from_a_phone_reaches_the_emergency_trunk() -> Result<()> {
    let setup = Setup::start().await?;
    let to = setup
        .answered_call(&setup.alice, "110", &setup.carrier)
        .await?;
    assert_eq!(to, "emergency");
    setup.server.stop();
    Ok(())
}

/// Before, any number that contained `110` went to the emergency trunk.
#[tokio::test]
async fn number_containing_an_emergency_number_keeps_its_route() -> Result<()> {
    let setup = Setup::start().await?;
    let extension = setup.server.create_ua("6110").await?;
    let to = setup
        .answered_call(&setup.alice, "6110", &extension)
        .await?;
    assert_eq!(to, "6110");
    assert!(
        !setup.carrier_was_called().await?,
        "6110 reached the emergency trunk"
    );
    setup.server.stop();
    Ok(())
}

/// A call from the provider to `110` must not be sent back to the provider.
#[tokio::test]
async fn call_from_the_trunk_is_never_sent_to_the_emergency_trunk() -> Result<()> {
    let setup = Setup::start().await?;
    let extension = setup.server.create_ua("110").await?;
    let to = setup
        .answered_call(&setup.carrier, "110", &extension)
        .await?;
    assert_eq!(to, "110");
    assert!(
        !setup.carrier_was_called().await?,
        "the call went back out to the trunk"
    );
    setup.server.stop();
    Ok(())
}
