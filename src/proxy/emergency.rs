use crate::call::{DialDirection, DialStrategy, Dialplan, DialplanFlow, Location};
use crate::config::EmergencyConfig;
use crate::proxy::call::{DialplanInspector, DialplanVerdict};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use rsipstack::sip::Request;
use rsipstack::sip::prelude::HeadersExt;
use std::sync::Arc;
use tracing::info;

pub struct EmergencyInspector {
    config: ArcSwap<Option<EmergencyConfig>>,
}

impl EmergencyInspector {
    pub fn new(config: Option<EmergencyConfig>) -> Self {
        Self {
            config: ArcSwap::from_pointee(config),
        }
    }

    /// Hot-reload the emergency config (numbers/trunk) from the live proxy
    /// config. Called by the server during `reload_proxy_config`.
    pub fn reload_from(&self, proxy_config: &crate::config::ProxyConfig) {
        self.config.store(Arc::new(proxy_config.emergency.clone()));
    }
}

#[async_trait]
impl DialplanInspector for EmergencyInspector {
    async fn inspect_dialplan(
        &self,
        mut dialplan: Dialplan,
        _cookie: &crate::call::TransactionCookie,
        original: &Request,
    ) -> DialplanVerdict {
        let guard = self.config.load();
        let cfg = match guard.as_ref() {
            Some(c) => c,
            None => return DialplanVerdict::Continue(dialplan),
        };

        if !cfg.enabled {
            return DialplanVerdict::Continue(dialplan);
        }

        if original.method() != &rsipstack::sip::Method::Invite {
            return DialplanVerdict::Continue(dialplan);
        }

        // Only calls from extensions are emergency calls. A call from a trunk
        // to an emergency number must not be sent back out.
        if matches!(dialplan.direction, DialDirection::Inbound) {
            return DialplanVerdict::Continue(dialplan);
        }

        let callee = match original.to_header() {
            Ok(to) => match to.uri() {
                Ok(uri) => uri.user().unwrap_or_default().to_string(),
                Err(_) => return DialplanVerdict::Continue(dialplan),
            },
            Err(_) => return DialplanVerdict::Continue(dialplan),
        };

        // Whole number only: "030 23125112" or extension 6120 merely contain an
        // emergency number and must keep their normal route.
        if !callee.is_empty() && cfg.numbers.contains(&callee) {
            info!(
                "Emergency call detected: callee={}, routing to trunk {}",
                callee, cfg.emergency_trunk
            );
            if let Ok(trunk_uri) = rsipstack::sip::Uri::try_from(cfg.emergency_trunk.as_str()) {
                dialplan.flow = DialplanFlow::Targets(DialStrategy::Sequential(
                    vec![Location {
                        aor: trunk_uri,
                        ..Default::default()
                    }]
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                ));
            }
        }

        DialplanVerdict::Continue(dialplan)
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::call::DialplanInspector;

    fn emg_request(callee: &str) -> Request {
        let hp = rsipstack::sip::HostWithPort {
            host: "127.0.0.1".parse().unwrap(),
            port: Some(5060.into()),
        };

        let uri = rsipstack::sip::Uri {
            scheme: Some(rsipstack::sip::Scheme::Sip),
            auth: None,
            host_with_port: hp.clone(),
            params: vec![],
            headers: vec![],
        };

        let callee_uri = rsipstack::sip::Uri {
            scheme: Some(rsipstack::sip::Scheme::Sip),
            auth: Some(rsipstack::sip::Auth {
                user: callee.to_string(),
                password: None,
            }),
            host_with_port: hp.clone(),
            params: vec![],
            headers: vec![],
        };

        let from = rsipstack::sip::typed::From {
            display_name: None,
            uri: uri.clone(),
            params: vec![rsipstack::sip::Param::Tag(rsipstack::sip::param::Tag::new(
                "t1",
            ))],
        };

        let to = rsipstack::sip::typed::To {
            display_name: None,
            uri: callee_uri,
            params: vec![],
        };

        Request {
            method: rsipstack::sip::Method::Invite,
            uri: uri.clone(),
            version: rsipstack::sip::Version::V2,
            headers: vec![
                from.into(),
                to.into(),
                rsipstack::sip::headers::Via::new("SIP/2.0/UDP 10.0.0.1:5060;branch=z9hG4bK-b")
                    .into(),
                rsipstack::sip::headers::CallId::new("c1").into(),
                rsipstack::sip::headers::typed::CSeq {
                    seq: 1,
                    method: rsipstack::sip::Method::Invite,
                }
                .into(),
                rsipstack::sip::typed::Contact {
                    display_name: None,
                    uri,
                    params: vec![],
                }
                .into(),
            ]
            .into(),
            body: vec![],
        }
    }

    fn empty_targets(flow: &DialplanFlow) -> bool {
        matches!(
            flow,
            DialplanFlow::Targets(s)
                if matches!(s, DialStrategy::Sequential(v) if v.is_empty())
        )
    }

    fn make_cfg(enabled: bool, numbers: &[&str], trunk: &str) -> Option<EmergencyConfig> {
        Some(EmergencyConfig {
            enabled,
            numbers: numbers.iter().map(|s| s.to_string()).collect(),
            emergency_trunk: trunk.to_string(),
        })
    }

    fn extract_dp(verdict: DialplanVerdict) -> Dialplan {
        match verdict {
            DialplanVerdict::Continue(dp) | DialplanVerdict::Final(dp) => dp,
            DialplanVerdict::Reject(err) => panic!("unexpected reject: {:?}", err),
        }
    }

    #[tokio::test]
    async fn test_emergency_matches_911() {
        let inspector = EmergencyInspector::new(make_cfg(true, &["911", "999"], "sip:emg@pbx.com"));
        let req = emg_request("911");
        let dp = Dialplan::new("s".into(), req.clone(), DialDirection::Outbound);
        let r = inspector
            .inspect_dialplan(dp, &Default::default(), &req)
            .await;
        let r = extract_dp(r);
        match r.flow {
            DialplanFlow::Targets(s) => {
                let t = match s {
                    DialStrategy::Sequential(t) => t,
                    _ => vec![],
                };
                assert_eq!(t.len(), 1);
                assert_eq!(t[0].location.aor.to_string(), "sip:emg@pbx.com");
            }
            _ => panic!("expected Targets"),
        }
    }

    #[tokio::test]
    async fn test_emergency_no_match() {
        let inspector = EmergencyInspector::new(make_cfg(true, &["911"], "sip:emg@pbx.com"));
        let req = emg_request("14085551234");
        let dp = Dialplan::new("s".into(), req.clone(), DialDirection::Outbound);
        let r = inspector
            .inspect_dialplan(dp, &Default::default(), &req)
            .await;
        let r = extract_dp(r);
        assert!(empty_targets(&r.flow));
    }

    /// Trunk the inspector redirected a call to `callee` to, if it did.
    async fn redirected_to(cfg: Option<EmergencyConfig>, callee: &str) -> Option<String> {
        let inspector = EmergencyInspector::new(cfg);
        let req = emg_request(callee);
        let dp = Dialplan::new("s".into(), req.clone(), DialDirection::Outbound);
        let verdict = inspector
            .inspect_dialplan(dp, &Default::default(), &req)
            .await;
        match extract_dp(verdict).flow {
            DialplanFlow::Targets(DialStrategy::Sequential(targets)) => {
                targets.first().map(|t| t.location.aor.to_string())
            }
            _ => None,
        }
    }

    /// The config an operator gets who leaves `numbers` out.
    fn default_cfg() -> Option<EmergencyConfig> {
        let cfg = toml::from_str("enabled = true\nemergency_trunk = \"sip:emg@pbx.com\"")
            .expect("numbers are optional");
        Some(cfg)
    }

    #[tokio::test]
    async fn default_numbers_match_exactly() {
        let numbers = default_cfg().unwrap().numbers;
        assert_eq!(numbers, ["110", "119", "120", "122", "911", "999"]);

        for number in &numbers {
            assert_eq!(
                redirected_to(default_cfg(), number).await.as_deref(),
                Some("sip:emg@pbx.com"),
                "{number} is an emergency number"
            );
            for longer in [
                format!("0{number}"),
                format!("6{number}"),
                format!("{number}0"),
                format!("00{number}"),
                format!("03023125{number}"),
                format!("+493023125{number}"),
            ] {
                assert_eq!(
                    redirected_to(default_cfg(), &longer).await,
                    None,
                    "{longer} only contains {number}"
                );
            }
        }
    }

    #[tokio::test]
    async fn calls_from_a_trunk_are_never_redirected() {
        let inspector = EmergencyInspector::new(default_cfg());
        for (direction, expected) in [
            (DialDirection::Inbound, None),
            (DialDirection::Outbound, Some("sip:emg@pbx.com")),
            (DialDirection::Internal, Some("sip:emg@pbx.com")),
        ] {
            let req = emg_request("110");
            let dp = Dialplan::new("s".into(), req.clone(), direction);
            let verdict = inspector
                .inspect_dialplan(dp, &Default::default(), &req)
                .await;
            let target = match extract_dp(verdict).flow {
                DialplanFlow::Targets(DialStrategy::Sequential(targets)) => {
                    targets.first().map(|t| t.location.aor.to_string())
                }
                _ => None,
            };
            assert_eq!(target.as_deref(), expected, "{direction}");
        }
    }

    #[tokio::test]
    async fn partial_and_empty_numbers_do_not_match() {
        for callee in ["", "1", "11", "12"] {
            assert_eq!(
                redirected_to(default_cfg(), callee).await,
                None,
                "{callee:?}"
            );
        }
        // A stray empty entry used to match every call, and must not match an empty callee either.
        let cfg = make_cfg(true, &[""], "sip:emg@pbx.com");
        assert_eq!(redirected_to(cfg.clone(), "1001").await, None);
        assert_eq!(redirected_to(cfg, "").await, None);
    }

    #[tokio::test]
    async fn test_emergency_disabled() {
        let inspector = EmergencyInspector::new(make_cfg(false, &["911"], "sip:t@c.com"));
        let req = emg_request("911");
        let dp = Dialplan::new("s".into(), req.clone(), DialDirection::Outbound);
        let r = inspector
            .inspect_dialplan(dp, &Default::default(), &req)
            .await;
        let r = extract_dp(r);
        assert!(empty_targets(&r.flow));
    }

    #[tokio::test]
    async fn test_emergency_no_config() {
        let inspector = EmergencyInspector::new(None);
        let req = emg_request("911");
        let dp = Dialplan::new("s".into(), req.clone(), DialDirection::Outbound);
        let r = inspector
            .inspect_dialplan(dp, &Default::default(), &req)
            .await;
        let r = extract_dp(r);
        assert!(empty_targets(&r.flow));
    }

    #[tokio::test]
    async fn test_emergency_not_invite() {
        let inspector = EmergencyInspector::new(make_cfg(true, &["911"], "sip:t@c.com"));
        let mut req = emg_request("911");
        req.method = rsipstack::sip::Method::Register;
        let dp = Dialplan::new("s".into(), req.clone(), DialDirection::Outbound);
        let r = inspector
            .inspect_dialplan(dp, &Default::default(), &req)
            .await;
        let r = extract_dp(r);
        assert!(empty_targets(&r.flow));
    }
}
