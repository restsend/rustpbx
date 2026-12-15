//! Destination-prefix routing (`to.user_prefix`) over the wire. Rules are
//! tried in priority order and, within one priority, longest prefix first —
//! so nested prefixes take the most specific route whatever order the rules
//! were written in, an explicit priority still wins over a longer prefix, and
//! the matched prefix can be stripped through the ordinary rewrite rules.

use crate::common::e2e_test_server::E2eTestServer;
use crate::common::test_helpers::pcmu_sdp;
use crate::common::test_ua::{TestUa, TestUaConfig, TestUaEvent};
use crate::common::wait::wait_for_value;
use anyhow::Result;
use rustpbx::config::{MediaProxyMode, ProxyConfig};
use rustpbx::proxy::routing::{
    DestConfig, MatchConditions, RewriteRules, RouteAction, RouteDirection, RouteRule, TrunkConfig,
};
use std::sync::Arc;
use std::time::Duration;

const CARRIER_A: &str = "carrier-a";
const CARRIER_B: &str = "carrier-b";

/// A rule forwarding the numbers starting with `prefix` to `trunk`, with an
/// optional rewrite template for the callee user.
fn prefix_rule(name: &str, priority: i32, prefix: &str, trunk: &str, rewrite: Option<&str>) -> RouteRule {
    RouteRule {
        name: name.to_string(),
        priority,
        match_conditions: MatchConditions {
            to_user_prefix: Some(prefix.to_string()),
            ..Default::default()
        },
        rewrite: rewrite.map(|template| RewriteRules {
            to_user: Some(template.to_string()),
            ..Default::default()
        }),
        action: RouteAction {
            action: Some("forward".to_string()),
            dest: Some(DestConfig::Single(trunk.to_string())),
            ..Default::default()
        },
        ..Default::default()
    }
}

struct Rig {
    server: Arc<E2eTestServer>,
    alice: Arc<TestUa>,
    carrier_a: TestUa,
    carrier_b: TestUa,
}

impl Rig {
    async fn start() -> Result<Self> {
        Self::start_with_routes(vec![
            prefix_rule("mobile-138", 100, "138", CARRIER_A, None),
            prefix_rule("outside-line", 100, "0", CARRIER_A, Some("{1}")),
            prefix_rule("mobile-1380", 100, "1380", CARRIER_B, None),
            prefix_rule("service-95", 50, "95", CARRIER_B, None),
            prefix_rule("service-9", 200, "9", CARRIER_A, None),
        ])
        .await
    }

    async fn start_with_routes(routes: Vec<RouteRule>) -> Result<Self> {
        let port_a = portpicker::pick_unused_port().expect("free port");
        let port_b = portpicker::pick_unused_port().expect("free port");
        let mut config = ProxyConfig {
            addr: "127.0.0.1".to_string(),
            udp_port: Some(portpicker::pick_unused_port().expect("free port")),
            modules: Some(
                ["auth", "registrar", "call"]
                    .iter()
                    .map(|module| module.to_string())
                    .collect(),
            ),
            media_proxy: MediaProxyMode::All,
            ..Default::default()
        };
        config.trunks.insert(
            CARRIER_A.to_string(),
            TrunkConfig {
                dest: format!("127.0.0.1:{port_a}"),
                ..Default::default()
            },
        );
        config.trunks.insert(
            CARRIER_B.to_string(),
            TrunkConfig {
                dest: format!("127.0.0.1:{port_b}"),
                ..Default::default()
            },
        );
        config.routes = Some(routes);
        let server = Arc::new(E2eTestServer::start_with_config(config).await?);

        let carrier = |port, name: &str| TestUa::new(TestUaConfig {
            webrtc: false,
            username: name.to_string(),
            password: String::new(),
            realm: "127.0.0.1".to_string(),
            local_port: port,
            proxy_addr: server.proxy_addr,
        });
        let mut carrier_a = carrier(port_a, CARRIER_A);
        let mut carrier_b = carrier(port_b, CARRIER_B);
        carrier_a.start().await?;
        carrier_b.start().await?;
        let alice = Arc::new(server.create_ua("alice").await?);
        Ok(Self {
            server,
            alice,
            carrier_a,
            carrier_b,
        })
    }

    /// alice dials `number`; the call is answered on whichever carrier
    /// received the INVITE. Returns that carrier's name, the `To` header its
    /// INVITE carried, and the callee user the proxy dialled.
    async fn dial(&self, number: &str) -> Result<(&'static str, Option<String>)> {
        let alice = self.alice.clone();
        let dialed = number.to_string();
        let caller = rustpbx::utils::spawn(async move {
            alice
                .make_call_with_headers(&dialed, Some(pcmu_sdp("127.0.0.1", 40000)), Vec::new())
                .await
        });

        let carriers = [(CARRIER_A, &self.carrier_a), (CARRIER_B, &self.carrier_b)];
        let (carrier, dialog, ua) = wait_for_value(Duration::from_secs(5), || {
            let carriers = carriers;
            async move {
                for (name, ua) in carriers {
                    for event in ua.process_dialog_events().await.ok()? {
                        if let TestUaEvent::IncomingCall(id, _) = event {
                            return Some((name, id, ua));
                        }
                    }
                }
                None
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("neither carrier received the INVITE for {number}"))?;

        ua.send_ringing(&dialog, Some(pcmu_sdp("127.0.0.1", 40010)))
            .await?;
        ua.answer_call(&dialog, Some(pcmu_sdp("127.0.0.1", 40010)))
            .await?;
        let to = ua.incoming_invite_header(&dialog, "To").await;

        let caller_id = tokio::time::timeout(Duration::from_secs(8), caller)
            .await
            .map_err(|_| anyhow::anyhow!("alice's INVITE timed out"))?
            .map_err(|e| anyhow::anyhow!("join: {e}"))?
            .map_err(|e| anyhow::anyhow!("call: {e}"))?;
        self.alice.hangup(&caller_id).await.ok();
        // Let the carrier's dialog close before the next call reuses it.
        wait_for_value(Duration::from_secs(3), || async {
            ua.process_dialog_events()
                .await
                .ok()?
                .into_iter()
                .any(|event| matches!(event, TestUaEvent::CallTerminated(id) if id == dialog))
                .then_some(())
        })
        .await
        .map_err(|_| anyhow::anyhow!("carrier {carrier} never saw the BYE"))?;
        Ok((carrier, to))
    }
}

/// The `To` header's user part (what the carrier was asked to reach).
fn to_user(to: &Option<String>) -> String {
    let to = to.as_deref().expect("carrier INVITE has a To header");
    let user = to
        .split_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or(to)
        .split(['@', ';', '>'])
        .next()
        .unwrap_or("")
        .to_string();
    user
}

#[tokio::test]
async fn longest_prefix_wins_over_the_wire() -> Result<()> {
    let rig = Rig::start().await?;

    // 1380 is tried before 138: the nested prefix takes its own route.
    let (carrier, to) = rig.dial("13801234567").await?;
    assert_eq!(carrier, CARRIER_B, "the longer prefix 1380 wins over 138");
    assert_eq!(to_user(&to), "13801234567", "no rewrite: the number is dialled as is");

    // Numbers under 138 but not 1380 fall to the shorter prefix.
    let (carrier, _) = rig.dial("13812345678").await?;
    assert_eq!(carrier, CARRIER_A, "138 catches what 1380 does not");

    rig.server.stop();
    Ok(())
}

#[tokio::test]
async fn explicit_priority_beats_the_longer_prefix_over_the_wire() -> Result<()> {
    let rig = Rig::start().await?;

    // `service-95` is the longer prefix, on a lower priority (50); the
    // priority-200 rule for `9` is tried first and takes the call.
    let (carrier, _) = rig.dial("951234").await?;
    assert_eq!(carrier, CARRIER_A, "priority is the primary key");

    rig.server.stop();
    Ok(())
}

#[tokio::test]
async fn prefix_is_stripped_through_the_ordinary_rewrite_rules() -> Result<()> {
    let rig = Rig::start().await?;

    // Outside-line prefix 0 with `to.user = "{1}"`: the carrier is asked for
    // the number without the prefix.
    let (carrier, to) = rig.dial("08613800000001").await?;
    assert_eq!(carrier, CARRIER_A);
    assert_eq!(
        to_user(&to),
        "8613800000001",
        "the remainder is capture group 1"
    );

    rig.server.stop();
    Ok(())
}

/// The engine enforces the console's `direction` column: a rule restricted
/// to `inbound` never takes an outbound call over the wire (before this was
/// enforced, the column was purely decorative).
#[tokio::test]
async fn direction_restricted_route_does_not_take_outbound_calls() -> Result<()> {
    let rule = RouteRule {
        direction: RouteDirection::Inbound,
        ..prefix_rule("mobile-138", 100, "138", CARRIER_A, None)
    };
    let rig = Rig::start_with_routes(vec![rule]).await?;

    let dialed = rig
        .dial("13801234567")
        .await;
    assert!(
        dialed.is_err(),
        "an inbound-only rule must not route an outbound call"
    );

    rig.server.stop();
    Ok(())
}
