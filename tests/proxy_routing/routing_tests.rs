use async_trait::async_trait;
use rsipstack::dialog::invitation::InviteOption;
use rsipstack::sip::StatusCode;
use rustpbx::call::{
    DialDirection, DialStrategy, RoutingState, concurrent_call_limiter::ConcurrentCallLimiter,
    cps_limiter::CpsLimiter,
};
use rustpbx::call::{FailureAction, QueueFallbackAction};
use rustpbx::config::{MediaProxyMode, RecordingPolicy, RouteResult, RouteTarget};
use rustpbx::proxy::routing::matcher::{RouteResourceLookup, match_invite};
use rustpbx::proxy::routing::{
    DestConfig, MatchConditions, MediaMode, QueueDialMode, RejectConfig, RewriteRules, RouteAction,
    RouteQueueConfig, RouteQueueFallbackConfig, RouteQueueHoldConfig, RouteQueueStrategyConfig,
    RouteQueueTargetConfig, RouteDirection, RouteRule, SourceTrunk, TrunkConfig, TrunkDirection,
    VideoPolicy,
    candidate_matches_ip,
};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::{collections::HashMap, net::IpAddr};

// Configuration parsing tests removed - focus on core routing functionality

#[tokio::test]
async fn test_match_invite_no_routes() {
    let routing_state = Arc::new(RoutingState::new());
    let option = create_test_invite_option();
    let origin = create_test_request();

    let trunks = HashMap::new();
    let routes = vec![];

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Forward(_) | RouteResult::NotHandled(_, _) => {} // Expected
        RouteResult::Abort(_, _) => panic!("Expected forward, got abort"),
        RouteResult::Queue { .. } => {
            panic!("Unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_source_trunk_codecs_apply_when_no_route_handles_call() {
    let routing_state = Arc::new(RoutingState::new());
    let option = create_test_invite_option();
    let origin = create_test_request();

    let mut trunks = HashMap::new();
    trunks.insert(
        "inbound-trunk".to_string(),
        TrunkConfig {
            dest: "sip:192.168.3.7:5060".to_string(),
            codec: vec!["pcma".to_string()],
            direction: Some(TrunkDirection::Inbound),
            inbound_hosts: vec!["192.168.3.7".to_string()],
            ..Default::default()
        },
    );
    let routes = vec![];
    let source_trunk = SourceTrunk {
        name: "inbound-trunk".to_string(),
        id: None,
        direction: Some(TrunkDirection::Inbound),
    };

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        Some(&source_trunk),
        routing_state,
        &DialDirection::Inbound,
    )
    .await
    .expect("invite should resolve to not handled with source trunk hints");

    match result {
        RouteResult::NotHandled(_, Some(hints)) => {
            assert_eq!(hints.allow_codecs, Some(vec!["pcma".to_string()]));
        }
        _ => panic!("expected not handled with source trunk codec hints"),
    }
}

#[tokio::test]
async fn test_source_addr_candidate_matches_ip_and_cidr() {
    let addr: IpAddr = "1.2.3.4".parse().unwrap();

    assert!(candidate_matches_ip("1.2.3.4", &addr).await);
    assert!(candidate_matches_ip("1.2.3.4:5080", &addr).await);
    assert!(candidate_matches_ip("1.2.3.0/24", &addr).await);
    assert!(!candidate_matches_ip("1.2.4.0/24", &addr).await);
    assert!(!candidate_matches_ip("1.2.3.5", &addr).await);
}

#[tokio::test]
async fn test_selected_trunk_codecs_override_source_trunk_codecs() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();

    trunks.insert(
        "inbound-trunk".to_string(),
        TrunkConfig {
            dest: "sip:192.168.3.7:5060".to_string(),
            codec: vec!["pcma".to_string()],
            direction: Some(TrunkDirection::Inbound),
            inbound_hosts: vec!["192.168.3.7".to_string()],
            ..Default::default()
        },
    );
    trunks.insert(
        "outbound-trunk".to_string(),
        TrunkConfig {
            dest: "sip:gateway.rustpbx.com:5060".to_string(),
            codec: vec!["pcmu".to_string()],
            direction: Some(TrunkDirection::Outbound),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "forward_to_outbound".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("1001".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            dest: Some(DestConfig::Single("outbound-trunk".to_string())),
            select: "rr".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }];
    let source_trunk = SourceTrunk {
        name: "inbound-trunk".to_string(),
        id: None,
        direction: Some(TrunkDirection::Inbound),
    };

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source_trunk),
        routing_state,
        &DialDirection::Inbound,
    )
    .await
    .expect("invite should match outbound route");

    match result {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget {
                hints: Some(hints), ..
            } = targets.pop().unwrap()
            else {
                panic!("expected route hints");
            };
            assert_eq!(hints.allow_codecs, Some(vec!["pcmu".to_string()]));
        }
        _ => panic!("expected forward with selected trunk codec hints"),
    }
}

#[tokio::test]
async fn test_matched_route_context_attached_on_forward() {
    // The matched route (id/name) must ride the dialplan hints so the CDR
    // reporter can attribute the call to the route. A database-backed rule
    // carries its id; a config-file rule only carries its name.
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();
    trunks.insert(
        "outbound-trunk".to_string(),
        TrunkConfig {
            dest: "sip:192.168.3.7:5060".to_string(),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "carrier-us".to_string(),
        id: Some(42),
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("1001".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            dest: Some(DestConfig::Single("outbound-trunk".to_string())),
            select: "rr".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }];

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .expect("invite should match outbound route");

    match result {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget { hints, .. } = targets.pop().unwrap();
            let matched = hints
                .and_then(|hints| {
                    hints
                        .extensions
                        .get::<rustpbx::call::MatchedRoute>()
                        .cloned()
                })
                .expect("matched route context attached to hints");
            assert_eq!(matched.id, Some(42));
            assert_eq!(matched.name, "carrier-us");
        }
        _ => panic!("expected forward with matched route context"),
    }
}

#[tokio::test]
async fn test_matched_route_context_config_file_rule_has_no_id() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();
    trunks.insert(
        "outbound-trunk".to_string(),
        TrunkConfig {
            dest: "sip:192.168.3.7:5060".to_string(),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "toml-only-route".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("1001".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            dest: Some(DestConfig::Single("outbound-trunk".to_string())),
            select: "rr".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }];

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .expect("invite should match outbound route");

    match result {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget { hints, .. } = targets.pop().unwrap();
            let matched = hints
                .and_then(|hints| {
                    hints
                        .extensions
                        .get::<rustpbx::call::MatchedRoute>()
                        .cloned()
                })
                .expect("matched route context attached to hints");
            assert_eq!(matched.id, None);
            assert_eq!(matched.name, "toml-only-route");
        }
        _ => panic!("expected forward with matched route context"),
    }
}

#[tokio::test]
async fn test_trunk_matches_inbound_ip_with_cidr() {
    let trunk = TrunkConfig {
        dest: "sip:10.0.0.1:5060".to_string(),

        inbound_hosts: vec!["192.168.10.0/24".to_string()],
        ..Default::default()
    };

    let inside: IpAddr = "192.168.10.42".parse().unwrap();
    let outside: IpAddr = "192.168.20.1".parse().unwrap();

    assert!(trunk.matches_inbound_ip(&inside).await);
    assert!(!trunk.matches_inbound_ip(&outside).await);
}

#[tokio::test]
async fn test_trunk_matches_inbound_ip_with_hostname() {
    let trunk = TrunkConfig {
        dest: "localhost:5060".to_string(),
        ..Default::default()
    };

    let loopback: IpAddr = "127.0.0.1".parse().unwrap();
    assert!(trunk.matches_inbound_ip(&loopback).await);
}

#[test]
fn test_trunk_incoming_user_prefix_plain() {
    let trunk = TrunkConfig {
        incoming_from_user_prefix: Some("+852".to_string()),
        ..Default::default()
    };
    assert!(trunk.matches_incoming_user_prefixes(Some("+852123456"), None));
    assert!(!trunk.matches_incoming_user_prefixes(Some("+853123456"), None));
}

#[test]
fn test_trunk_incoming_user_prefix_regex() {
    let trunk = TrunkConfig {
        incoming_to_user_prefix: Some(r"^\d{10}$".to_string()),
        ..Default::default()
    };
    assert!(trunk.matches_incoming_user_prefixes(None, Some("1234567890")));
    assert!(!trunk.matches_incoming_user_prefixes(None, Some("1234")));
}

#[test]
fn test_trunk_incoming_user_prefix_invalid_regex() {
    let trunk = TrunkConfig {
        incoming_from_user_prefix: Some("^(".to_string()),
        ..Default::default()
    };
    assert!(!trunk.matches_incoming_user_prefixes(Some("1001"), None));
}

#[tokio::test]
async fn test_match_invite_inbound_respects_source_trunk() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();
    trunks.insert(
        "ingress".to_string(),
        TrunkConfig {
            dest: "sip:ingress.gateway.local:5060".to_string(),
            direction: Some(TrunkDirection::Inbound),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "inbound-route".to_string(),
        priority: 10,
        source_trunks: vec!["ingress".to_string()],
        match_conditions: MatchConditions {
            to_user: Some("1001".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            dest: Some(DestConfig::Single("ingress".to_string())),
            select: "rr".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }];

    let option = create_test_invite_option();
    let origin = create_test_request();
    let source_trunk = SourceTrunk {
        name: "ingress".to_string(),
        id: None,
        direction: Some(TrunkDirection::Inbound),
    };

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        Some(&source_trunk),
        routing_state,
        &DialDirection::Inbound,
    )
    .await
    .expect("invite should resolve");

    match result {
        RouteResult::Forward(_) => {}
        RouteResult::NotHandled(_, _) | RouteResult::Abort(_, _) => {
            panic!("expected inbound invite to forward")
        }
        RouteResult::Queue { .. } => {
            panic!("unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_source_trunks_must_match_inbound() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();
    trunks.insert(
        "ingress".to_string(),
        TrunkConfig {
            dest: "sip:ingress.gateway.local:5060".to_string(),
            direction: Some(TrunkDirection::Inbound),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "inbound-route".to_string(),
        priority: 10,
        source_trunks: vec!["ingress".to_string()],
        match_conditions: MatchConditions {
            to_user: Some("1001".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            dest: Some(DestConfig::Single("ingress".to_string())),
            select: "rr".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }];

    let option = create_test_invite_option();
    let origin = create_test_request();

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Inbound,
    )
    .await
    .expect("invite should resolve");

    match result {
        RouteResult::NotHandled(_, _) => {}
        RouteResult::Forward(_) | RouteResult::Abort(_, _) => {
            panic!("expected invite to be left unhandled when source trunk is missing")
        }
        RouteResult::Queue { .. } => {
            panic!("unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_match_invite_exact_match() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();

    trunks.insert(
        "test_trunk".to_string(),
        TrunkConfig {
            dest: "sip:gateway.rustpbx.com:5060".to_string(),
            username: Some("testuser".to_string()),
            password: Some("testpass".to_string()),
            transport: Some("udp".to_string()),
            codec: vec!["pcma".to_string()],
            media_mode: Some(MediaMode::Bypass),
            video_policy: Some(VideoPolicy::Strip),
            recording: Some(RecordingPolicy {
                enabled: Some(true),
                auto_start: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "test_rule".to_string(),
        description: None,
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("1001".to_string()),
            ..Default::default()
        },
        rewrite: None,
        action: RouteAction {
            action: None,
            dest: Some(DestConfig::Single("test_trunk".to_string())),
            select: "rr".to_string(),
            hash_key: None,
            reject: None,
            ..Default::default()
        },
        disabled: None,
        ..Default::default()
    }];

    let option = create_test_invite_option();
    let origin = create_test_request();

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .expect("Failed to match invite");

    match result {
        RouteResult::NotHandled(_, _) => panic!("Expected forward, got not handled"),
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget { option, hints, .. } = targets.pop().unwrap();
            // Verify destination is set
            assert!(option.destination.is_some());
            let dest = option.destination.unwrap();
            assert_eq!(dest.addr.to_string(), "gateway.rustpbx.com:5060");

            // Verify credential is set
            assert!(option.credential.is_some());
            let cred = option.credential.unwrap();
            assert_eq!(cred.username, "testuser");
            assert_eq!(cred.password, "testpass");

            let hints = hints.expect("selected trunk codec should produce dialplan hints");
            assert_eq!(hints.allow_codecs, Some(vec!["pcma".to_string()]));
            assert_eq!(hints.media_mode, Some(MediaProxyMode::Bypass));
            assert_eq!(hints.video_policy, Some(VideoPolicy::Strip));
            let recording = hints
                .recording
                .expect("selected trunk recording should produce recording hint");
            assert_eq!(recording.enabled, Some(true));
            assert_eq!(recording.auto_start, Some(false));
        }
        RouteResult::Abort(_, _) => panic!("Expected forward, got abort"),
        RouteResult::Queue { .. } => {
            panic!("unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_match_invite_skips_disabled_route() {
    // Paused routes are exported with `disabled = true`; the matcher must skip
    // them so a lower-priority enabled route can take the call.
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();

    trunks.insert(
        "paused_trunk".to_string(),
        TrunkConfig {
            dest: "sip:paused.rustpbx.com:5060".to_string(),
            ..Default::default()
        },
    );
    trunks.insert(
        "fallback_trunk".to_string(),
        TrunkConfig {
            dest: "sip:gateway.rustpbx.com:5060".to_string(),
            ..Default::default()
        },
    );

    let routes = vec![
        RouteRule {
            direction: Default::default(),
            name: "paused_rule".to_string(),
            priority: 100,
            match_conditions: MatchConditions {
                to_user: Some("1001".to_string()),
                ..Default::default()
            },
            action: RouteAction {
                dest: Some(DestConfig::Single("paused_trunk".to_string())),
                select: "rr".to_string(),
                ..Default::default()
            },
            disabled: Some(true),
            ..Default::default()
        },
        RouteRule {
            direction: Default::default(),
            name: "fallback_rule".to_string(),
            priority: 10,
            match_conditions: MatchConditions {
                to_user: Some("1001".to_string()),
                ..Default::default()
            },
            action: RouteAction {
                dest: Some(DestConfig::Single("fallback_trunk".to_string())),
                select: "rr".to_string(),
                ..Default::default()
            },
            disabled: None,
            ..Default::default()
        },
    ];

    let option = create_test_invite_option();
    let origin = create_test_request();

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .expect("Failed to match invite");

    match result {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget { option, .. } = targets.pop().unwrap();
            let dest = option
                .destination
                .expect("forwarded invite should carry a destination");
            assert_eq!(
                dest.addr.to_string(),
                "gateway.rustpbx.com:5060",
                "the disabled high-priority route must be skipped in favor of the enabled fallback"
            );
        }
        RouteResult::NotHandled(_, _) => panic!("Expected forward, got not handled"),
        RouteResult::Abort(_, _) => panic!("Expected forward, got abort"),
        RouteResult::Queue { .. } => {
            panic!("unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_trunk_external_ip_propagates_to_hints() {
    // Bug 1+2: per-trunk external_ip / bind_ip must flow through DialplanHints
    // so that the SDP generated for this trunk's leg advertises the correct IP
    // (e.g. an overlay-network IP for internal trunks, a public NAT IP for
    // external trunks) instead of the single global rtp_config.external_ip.
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();

    trunks.insert(
        "overlay_trunk".to_string(),
        TrunkConfig {
            dest: "sip:overlay.example:5060".to_string(),
            external_ip: Some("100.64.10.1".to_string()),
            bind_ip: Some("100.64.10.2".to_string()),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "overlay_rule".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("1001".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            dest: Some(DestConfig::Single("overlay_trunk".to_string())),
            select: "rr".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }];

    let option = create_test_invite_option();
    let origin = create_test_request();

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .expect("Failed to match invite");

    match result {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget { hints, .. } = targets.pop().unwrap();
            let hints = hints.expect("external_ip on trunk should produce hints");
            assert_eq!(
                hints.external_ip.as_deref(),
                Some("100.64.10.1"),
                "per-trunk external_ip must propagate to DialplanHints"
            );
            assert_eq!(
                hints.bind_ip.as_deref(),
                Some("100.64.10.2"),
                "per-trunk bind_ip must propagate to DialplanHints"
            );
        }
        RouteResult::NotHandled(_, _) => panic!("Expected forward, got not handled"),
        RouteResult::Abort(_, _) => panic!("Expected forward, got abort"),
        RouteResult::Queue { .. } => panic!("unexpected queue result"),
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_route_codecs_override_selected_trunk_codecs() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();

    trunks.insert(
        "pcma_trunk".to_string(),
        TrunkConfig {
            dest: "sip:gateway.rustpbx.com:5060".to_string(),
            codec: vec!["pcma".to_string()],
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "route_codec_rule".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("1001".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            dest: Some(DestConfig::Single("pcma_trunk".to_string())),
            select: "rr".to_string(),
            ..Default::default()
        },
        codecs: vec!["pcmu".to_string()],
        ..Default::default()
    }];

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .expect("invite should match route");

    match result {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget {
                hints: Some(hints), ..
            } = targets.pop().unwrap()
            else {
                panic!("expected route hints");
            };
            assert_eq!(hints.allow_codecs, Some(vec!["pcmu".to_string()]));
        }
        _ => panic!("expected forward with route codec hints"),
    }
}

#[test]
fn test_trunk_config_accepts_allow_codecs_alias() {
    let trunk: TrunkConfig = toml::from_str(
        r#"
        dest = "sip:gateway.rustpbx.com:5060"
        allow_codecs = ["pcma", "pcmu"]
        "#,
    )
    .expect("trunk config should parse allow_codecs");

    assert_eq!(trunk.codec, vec!["pcma".to_string(), "pcmu".to_string()]);
}

#[tokio::test]
async fn test_match_invite_regex_match() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();

    trunks.insert(
        "mobile_trunk".to_string(),
        TrunkConfig {
            dest: "sip:mobile.gateway.com:5060".to_string(),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "mobile_rule".to_string(),
        description: None,
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("^1[3-9]\\d{9}$".to_string()), // Mobile number regex
            ..Default::default()
        },
        rewrite: None,
        action: RouteAction {
            action: None,
            dest: Some(DestConfig::Single("mobile_trunk".to_string())),
            select: "rr".to_string(),
            hash_key: None,
            reject: None,
            ..Default::default()
        },
        disabled: None,
        ..Default::default()
    }];

    let option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:13812345678@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );
    let origin = create_test_request();

    // Test matching mobile number
    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::NotHandled(_option, _) => {
            panic!("Expected forward, got NotHandled")
        }
        RouteResult::Forward(targets) => {
            assert_eq!(targets.len(), 1);
            // Expected
        }
        RouteResult::Abort(_, _) => panic!("Expected forward, got abort"),
        RouteResult::Queue { .. } => {
            panic!("unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_match_invite_queue_action_builds_hold_and_fallback() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();
    trunks.insert(
        "support".to_string(),
        TrunkConfig {
            dest: "sip:support-gateway.rustpbx.com:5060".to_string(),
            ..Default::default()
        },
    );

    let queue_cfg = RouteQueueConfig {
        accept_immediately: true,
        passthrough_ringback: true,
        hold: Some(RouteQueueHoldConfig {
            audio_file: Some("moh/support.wav".to_string()),
            loop_playback: true,
        }),
        fallback: Some(RouteQueueFallbackConfig {
            redirect: Some("sip:voicemail@rustpbx.com".to_string()),
            failure_code: None,
            failure_reason: None,
        }),
        ..RouteQueueConfig::default()
    };

    let queue_path = "queue/support.toml";
    let mut lookup = TestResourceLookup::default();
    lookup.add_queue(queue_path, queue_cfg.clone());

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "support-queue".to_string(),
        priority: 50,
        match_conditions: MatchConditions {
            to_user: Some("1001".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            action: Some("queue".to_string()),
            dest: Some(DestConfig::Single("support".to_string())),
            queue: Some(queue_path.to_string()),
            ..Default::default()
        },
        ..Default::default()
    }];

    let option = create_test_invite_option();
    let origin = create_test_request();

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        Some(&lookup),
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Inbound,
    )
    .await
    .expect("queue route should resolve");

    match result {
        RouteResult::Queue { option, queue, .. } => {
            assert!(
                option.destination.is_some(),
                "queue should select trunk destination"
            );
            assert!(
                queue.accept_immediately,
                "queue must honor accept_immediately flag"
            );
            assert!(
                queue.passthrough_ringback,
                "queue must honor passthrough_ringback flag"
            );

            let hold = queue.hold.expect("queue hold config missing");
            assert_eq!(hold.audio_file.as_deref(), Some("moh/support.wav"));
            assert!(hold.loop_playback);

            match queue.fallback.expect("fallback missing") {
                QueueFallbackAction::Redirect { target } => {
                    assert_eq!(target.to_string(), "sip:voicemail@rustpbx.com");
                }
                other => panic!("unexpected fallback action: {:?}", other),
            }
        }
        RouteResult::Forward(_) => panic!("route forwarded instead of enqueuing"),
        RouteResult::NotHandled(_, _) => panic!("route was not handled"),
        RouteResult::Abort(..) => panic!("queue route aborted"),
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_rule_without_source_trunks_matches_any_source() {
    let routing_state = Arc::new(RoutingState::new());
    let trunks = HashMap::new();
    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "catch-all".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("1001".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            dest: Some(DestConfig::Single("carrier".to_string())),
            select: "rr".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }];

    let source_trunk = SourceTrunk {
        name: "inbound-carrier".to_string(),
        id: None,
        direction: Some(TrunkDirection::Inbound),
    };

    // Rule should match inbound calls (with source trunk)
    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source_trunk),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .expect("rule should match inbound call");
    assert!(
        matches!(&result, RouteResult::Forward(_)),
        "expected Forward for inbound call with no source_trunks restriction"
    );

    // Rule should also match outbound calls (no source trunk)
    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        None,
        routing_state.clone(),
        &DialDirection::Outbound,
    )
    .await
    .expect("rule should match outbound call");
    assert!(
        matches!(&result, RouteResult::Forward(_)),
        "expected Forward for outbound call with no source_trunks restriction"
    );
}

#[tokio::test]
async fn test_source_trunks_filters_by_trunk_name() {
    let routing_state = Arc::new(RoutingState::new());
    let trunks = HashMap::new();
    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "specific-trunk-rule".to_string(),
        priority: 100,
        source_trunks: vec!["carrier-a".to_string()],
        match_conditions: MatchConditions {
            to_user: Some("1001".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            dest: Some(DestConfig::Single("carrier-a".to_string())),
            select: "rr".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }];

    // Match: call from carrier-a
    let source_trunk = SourceTrunk {
        name: "carrier-a".to_string(),
        id: None,
        direction: Some(TrunkDirection::Inbound),
    };
    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source_trunk),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .expect("rule should match call from carrier-a");
    assert!(
        matches!(&result, RouteResult::Forward(_)),
        "expected Forward for matching source_trunk"
    );

    // No match: call from carrier-b
    let source_trunk_b = SourceTrunk {
        name: "carrier-b".to_string(),
        id: None,
        direction: Some(TrunkDirection::Inbound),
    };
    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source_trunk_b),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .expect("rule should resolve NotHandled for different source_trunk");
    assert!(
        matches!(&result, RouteResult::NotHandled(_, _)),
        "expected NotHandled for non-matching source_trunk"
    );

    // No match: no source trunk (outbound call)
    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        None,
        routing_state.clone(),
        &DialDirection::Outbound,
    )
    .await
    .expect("rule should not match outbound call");
    assert!(
        matches!(&result, RouteResult::NotHandled(_, _)),
        "expected NotHandled for outbound call (no source trunk)"
    );
}

#[test]
fn test_queue_fallback_redirect_to_queue_via_transfer() {
    let queue_cfg = RouteQueueConfig {
        fallback: Some(RouteQueueFallbackConfig {
            redirect: Some("queue:tier2".to_string()),
            ..RouteQueueFallbackConfig::default()
        }),
        ..RouteQueueConfig::default()
    };

    let plan = queue_cfg
        .to_queue_plan()
        .expect("queue config should convert to plan");

    match plan.fallback.expect("fallback missing") {
        QueueFallbackAction::Failure(FailureAction::Transfer(
            rustpbx::call::TransferEndpoint::Queue(name),
        )) => {
            assert_eq!(name, "tier2");
        }
        other => panic!("unexpected fallback action: {:?}", other),
    }
}

#[test]
fn test_queue_fallback_redirect_to_ivr_via_transfer() {
    let queue_cfg = RouteQueueConfig {
        fallback: Some(RouteQueueFallbackConfig {
            redirect: Some("ivr:main-menu".to_string()),
            ..RouteQueueFallbackConfig::default()
        }),
        ..RouteQueueConfig::default()
    };

    let plan = queue_cfg
        .to_queue_plan()
        .expect("queue config should convert to plan");

    match plan.fallback.expect("fallback missing") {
        QueueFallbackAction::Failure(FailureAction::Transfer(
            rustpbx::call::TransferEndpoint::Ivr(name),
        )) => {
            assert_eq!(name, "main-menu");
        }
        other => panic!("unexpected fallback action: {:?}", other),
    }
}

#[test]
fn test_queue_fallback_hangup_with_code() {
    let queue_cfg = RouteQueueConfig {
        fallback: Some(RouteQueueFallbackConfig {
            failure_code: Some(486),
            failure_reason: Some("Busy".to_string()),
            ..RouteQueueFallbackConfig::default()
        }),
        ..RouteQueueConfig::default()
    };

    let plan = queue_cfg
        .to_queue_plan()
        .expect("queue config should convert to plan");

    match plan.fallback.expect("fallback missing") {
        QueueFallbackAction::Failure(FailureAction::Hangup { code, reason }) => {
            assert_eq!(code.as_ref().map(|c| c.code()), Some(486));
            assert_eq!(reason.as_deref(), Some("Busy"));
        }
        other => panic!("unexpected fallback action: {:?}", other),
    }
}

#[test]
fn test_queue_plan_preserves_missing_hold_section() {
    let queue_cfg = RouteQueueConfig {
        hold: None,
        ..RouteQueueConfig::default()
    };

    let plan = queue_cfg
        .to_queue_plan()
        .expect("queue config should convert to plan");

    assert!(plan.hold.is_none());
}

#[test]
fn test_queue_strategy_builds_dial_targets() {
    let queue_cfg = RouteQueueConfig {
        strategy: RouteQueueStrategyConfig {
            mode: QueueDialMode::Parallel,
            wait_timeout_secs: Some(12),
            targets: vec![
                RouteQueueTargetConfig {
                    uri: "sip:agent1@pbx.example".to_string(),
                    label: Some("Agent 1".to_string()),
                },
                RouteQueueTargetConfig {
                    uri: "sip:agent2@pbx.example".to_string(),
                    label: None,
                },
            ],
        },
        ..RouteQueueConfig::default()
    };

    let plan = queue_cfg
        .to_queue_plan()
        .expect("queue config should convert to plan");

    match plan.dial_strategy.expect("dial strategy missing") {
        DialStrategy::Parallel(targets) => {
            assert_eq!(targets.len(), 2);
            assert_eq!(targets[0].aor.to_string(), "sip:agent1@pbx.example");
        }
        other => panic!("unexpected strategy: {:?}", other),
    }
    assert_eq!(plan.ring_timeout, Some(std::time::Duration::from_secs(12)));
}

#[test]
fn test_queue_strategy_builds_skill_group_targets() {
    let queue_cfg = RouteQueueConfig {
        strategy: RouteQueueStrategyConfig {
            mode: QueueDialMode::Sequential,
            wait_timeout_secs: Some(15),
            targets: vec![
                RouteQueueTargetConfig {
                    uri: "sip:agent1@pbx.example".to_string(),
                    label: Some("Agent 1".to_string()),
                },
                RouteQueueTargetConfig {
                    uri: "skill-group:support_l1".to_string(),
                    label: Some("Support L1".to_string()),
                },
            ],
        },
        ..RouteQueueConfig::default()
    };

    let plan = queue_cfg
        .to_queue_plan()
        .expect("queue config should convert to plan");

    match plan.dial_strategy.expect("dial strategy missing") {
        DialStrategy::Sequential(targets) => {
            assert_eq!(targets.len(), 2);
            assert_eq!(
                targets[0].location.aor.to_string(),
                "sip:agent1@pbx.example"
            );
            assert_eq!(
                targets[1].location.aor.to_string(),
                "skill-group:support_l1"
            );
            assert_eq!(
                targets[1].location.contact_raw,
                Some("skill-group:support_l1".to_string())
            );
        }
        other => panic!("unexpected strategy: {:?}", other),
    }
}

#[tokio::test]
async fn test_match_invite_reject_rule() {
    let routing_state = Arc::new(RoutingState::new());
    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "emergency_reject".to_string(),
        description: None,
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("^(110|120|119)$".to_string()),
            ..Default::default()
        },
        rewrite: None,
        action: RouteAction {
            action: Some("reject".to_string()),
            dest: None,
            select: "rr".to_string(),
            hash_key: None,
            reject: Some(RejectConfig {
                code: 403,
                reason: Some("Emergency calls not allowed".to_string()),
                headers: HashMap::new(),
            }),
            ..Default::default()
        },
        disabled: None,
        ..Default::default()
    }];

    let option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:110@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );
    let origin = create_test_request();
    let trunks = HashMap::new();
    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Abort(code, reason) => {
            assert_eq!(code, rsipstack::sip::StatusCode::Forbidden);
            assert_eq!(reason, Some("Emergency calls not allowed".to_string()));
        }
        RouteResult::Forward(_) => panic!("Expected abort, got forward"),
        RouteResult::NotHandled(_, _) => panic!("Expected abort, got NotHandled"),
        RouteResult::Queue { .. } => {
            panic!("unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_match_invite_rewrite_rules() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();

    trunks.insert(
        "trunk1".to_string(),
        TrunkConfig {
            dest: "sip:gateway.rustpbx.com:5060".to_string(),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "rewrite_rule".to_string(),
        description: None,
        priority: 100,
        match_conditions: MatchConditions {
            from_user: Some("^\\+86(1\\d{10})$".to_string()),
            ..Default::default()
        },
        rewrite: Some(RewriteRules {
            from_user: Some("0{1}".to_string()), // Rewrite to 0+number
            ..Default::default()
        }),
        action: RouteAction {
            action: None,
            dest: Some(DestConfig::Single("trunk1".to_string())),
            select: "rr".to_string(),
            hash_key: None,
            reject: None,
            ..Default::default()
        },
        disabled: None,
        ..Default::default()
    }];

    let mut option = create_test_invite_option();
    option.caller = "sip:+8613812345678@rustpbx.com".try_into().unwrap();
    let origin = create_test_request();

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget { option, .. } = targets.pop().unwrap();
            // Verify caller was rewritten
            let caller_user = option.caller.user().unwrap_or_default();
            assert_eq!(caller_user, "013812345678");
        }
        RouteResult::Abort(_, _) => panic!("Expected forward, got abort"),
        RouteResult::NotHandled(_, _) => panic!("Expected abort, got NotHandled"),
        RouteResult::Queue { .. } => {
            panic!("unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_match_invite_load_balancing() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();

    trunks.insert(
        "trunk1".to_string(),
        TrunkConfig {
            dest: "sip:gateway1.rustpbx.com:5060".to_string(),
            ..Default::default()
        },
    );

    trunks.insert(
        "trunk2".to_string(),
        TrunkConfig {
            dest: "sip:gateway2.rustpbx.com:5060".to_string(),
            ..Default::default()
        },
    );

    trunks.insert(
        "trunk3".to_string(),
        TrunkConfig {
            dest: "sip:gateway3.rustpbx.com:5060".to_string(),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "load_balance_rule".to_string(),
        description: None,
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("1001".to_string()),
            ..Default::default()
        },
        rewrite: None,
        action: RouteAction {
            action: None,
            dest: Some(DestConfig::Multiple(vec![
                "trunk1".to_string(),
                "trunk2".to_string(),
                "trunk3".to_string(),
            ])),
            select: "rr".to_string(),
            hash_key: None,
            reject: None,
            ..Default::default()
        },
        disabled: None,
        ..Default::default()
    }];

    let _option = create_test_invite_option();
    let origin = create_test_request();

    // Test multiple calls to verify round-robin behavior
    let mut selected_destinations = Vec::new();
    for _ in 0..5 {
        let test_option = create_test_invite_option();
        let result = match_invite(
            Some(&trunks),
            Some(&routes),
            None,
            test_option,
            &origin,
            None,
            routing_state.clone(),
            &DialDirection::Outbound,
        )
        .await
        .unwrap();

        match result {
            RouteResult::Forward(mut targets) => {
                assert_eq!(targets.len(), 1);
                let RouteTarget { option, .. } = targets.pop().unwrap();
                // Verify some trunk was selected
                assert!(option.destination.is_some());
                let dest = option.destination.unwrap();
                selected_destinations.push(dest.addr.to_string());
            }
            RouteResult::Abort(_, _) => panic!("Expected forward, got abort"),
            RouteResult::NotHandled(_, _) => panic!("Expected abort, got NotHandled"),
            RouteResult::Queue { .. } => {
                panic!("unexpected queue result")
            }
            RouteResult::Application { .. } => panic!("unexpected Application route in test"),
        }
    }

    // With round-robin, we should get different trunks
    println!("Selected destinations: {:?}", selected_destinations);
}

#[tokio::test]
async fn test_match_invite_header_matching() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();

    trunks.insert(
        "vip_trunk".to_string(),
        TrunkConfig {
            dest: "sip:vip.gateway.com:5060".to_string(),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "vip_rule".to_string(),
        description: None,
        priority: 100,
        match_conditions: MatchConditions {
            headers: {
                let mut headers = HashMap::new();
                headers.insert("header.X-VIP".to_string(), "gold".to_string());
                headers
            },
            ..Default::default()
        },
        rewrite: None,
        action: RouteAction {
            action: None,
            dest: Some(DestConfig::Single("vip_trunk".to_string())),
            select: "rr".to_string(),
            hash_key: None,
            reject: None,
            ..Default::default()
        },
        disabled: None,
        ..Default::default()
    }];

    let option = create_test_invite_option();
    let origin = create_sip_request(
        rsipstack::sip::Method::Invite,
        "sip:1001@rustpbx.com",
        "Alice <sip:alice@rustpbx.com>",
        "Bob <sip:1001@rustpbx.com>",
        &format!("{}@rustpbx.com", generate_random_string(8)),
        1,
        Some(vec![rsipstack::sip::Header::Other(
            "X-VIP".to_string(),
            "gold".to_string(),
        )]),
    );

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Forward(targets) => {
            assert_eq!(targets.len(), 1);
            // Expected to match VIP header
        }
        RouteResult::Abort(_, _) => panic!("Expected forward, got abort"),
        RouteResult::NotHandled(_, _) => panic!("Expected abort, got NotHandled"),
        RouteResult::Queue { .. } => {
            panic!("unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_match_invite_default_route() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();

    trunks.insert(
        "default".to_string(),
        TrunkConfig {
            dest: "sip:default.gateway.com:5060".to_string(),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "non_matching_rule".to_string(),
        description: None,
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("^999\\d+$".to_string()), // Will not match 1001
            ..Default::default()
        },
        rewrite: None,
        action: RouteAction {
            action: None,
            dest: Some(DestConfig::Single("trunk1".to_string())),
            select: "rr".to_string(),
            hash_key: None,
            reject: None,
            ..Default::default()
        },
        disabled: None,
        ..Default::default()
    }];

    let option = create_test_invite_option();
    let origin = create_test_request();

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget { option, .. } = targets.pop().unwrap();
            // Should use default trunk, but due to our simplified implementation, this just verifies there's a destination
            println!("Default route selected: {:?}", option.destination);
        }
        RouteResult::Abort(_, _) => panic!("Expected forward, got abort"),
        // Accept NotHandled when no route matches and no default forwarding is applied
        RouteResult::NotHandled(_, _) => {
            // acceptable in current behavior
        }
        RouteResult::Queue { .. } => {
            panic!("unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_match_invite_advanced_rewrite_patterns() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();

    trunks.insert(
        "test_trunk".to_string(),
        TrunkConfig {
            dest: "sip:gateway.rustpbx.com:5060".to_string(),
            ..Default::default()
        },
    );

    // Test case 1: US number format +1(5551234567) -> 001{1}
    let routes_config_us = vec![RouteRule {
        direction: Default::default(),
        name: "us_rewrite_rule".to_string(),
        description: None,
        priority: 100,
        match_conditions: MatchConditions {
            from_user: Some("^\\+1(\\d{10})$".to_string()),
            ..Default::default()
        },
        rewrite: Some(RewriteRules {
            from_user: Some("001{1}".to_string()),
            ..Default::default()
        }),
        action: RouteAction {
            action: None,
            dest: Some(DestConfig::Single("test_trunk".to_string())),
            select: "rr".to_string(),
            hash_key: None,
            reject: None,
            ..Default::default()
        },
        disabled: None,
        ..Default::default()
    }];

    let option_us = create_invite_option(
        "sip:+15551234567@rustpbx.com",
        "sip:1001@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );
    let origin_us = create_test_request();

    let result_us = match_invite(
        Some(&trunks),
        Some(&routes_config_us),
        None,
        option_us,
        &origin_us,
        None,
        routing_state.clone(),
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result_us {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget { option, .. } = targets.pop().unwrap();
            let caller_user = option.caller.user().unwrap_or_default();
            assert_eq!(caller_user, "0015551234567");
        }
        RouteResult::Abort(_, _) => panic!("Expected forward, got abort"),
        RouteResult::NotHandled(_, _) => panic!("Expected abort, got NotHandled"),
        RouteResult::Queue { .. } => {
            panic!("unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }

    // Test case 2: Simple digit extraction 12345 -> prefix{1}suffix
    let routes_config_digits = vec![RouteRule {
        direction: Default::default(),
        name: "digit_rewrite_rule".to_string(),
        description: None,
        priority: 100,
        match_conditions: MatchConditions {
            from_user: Some("^(\\d+)$".to_string()),
            ..Default::default()
        },
        rewrite: Some(RewriteRules {
            from_user: Some("ext{1}".to_string()),
            ..Default::default()
        }),
        action: RouteAction {
            action: None,
            dest: Some(DestConfig::Single("test_trunk".to_string())),
            select: "rr".to_string(),
            hash_key: None,
            reject: None,
            ..Default::default()
        },
        disabled: None,
        ..Default::default()
    }];

    let option_digits = create_invite_option(
        "sip:12345@rustpbx.com",
        "sip:1001@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );
    let origin_digits = create_test_request();

    let result_digits = match_invite(
        Some(&trunks),
        Some(&routes_config_digits),
        None,
        option_digits,
        &origin_digits,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result_digits {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget { option, .. } = targets.pop().unwrap();
            let caller_user = option.caller.user().unwrap_or_default();
            assert_eq!(caller_user, "ext12345");
        }
        RouteResult::Abort(_, _) => panic!("Expected forward, got abort"),
        RouteResult::NotHandled(_, _) => panic!("Expected abort, got NotHandled"),
        RouteResult::Queue { .. } => {
            panic!("unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[tokio::test]
async fn test_match_invite_rewrite_from_host_uses_match_capture() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();

    trunks.insert(
        "trunk1".to_string(),
        TrunkConfig {
            dest: "sip:gateway.rustpbx.com:5060".to_string(),
            rewrite_hostport: false, // Don't override route rewrite rules
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "host_rewrite_rule".to_string(),
        description: None,
        priority: 100,
        match_conditions: MatchConditions {
            from_user: Some("^\\+1(\\d{10})$".to_string()),
            from_host: Some("^(gw-[a-z-]+)\\.provider\\.net$".to_string()),
            ..Default::default()
        },
        rewrite: Some(RewriteRules {
            from_user: Some("001{1}".to_string()),
            from_host: Some("proxy-{1}.internal".to_string()),
            ..Default::default()
        }),
        action: RouteAction {
            action: None,
            dest: Some(DestConfig::Single("trunk1".to_string())),
            select: "rr".to_string(),
            hash_key: None,
            reject: None,
            ..Default::default()
        },
        disabled: None,
        ..Default::default()
    }];

    let option = create_invite_option(
        "sip:+15551234567@gw-us-west.provider.net",
        "sip:1001@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );
    let origin = create_test_request();

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget { option, .. } = targets.pop().unwrap();
            let caller_user = option.caller.user().unwrap_or_default();
            assert_eq!(caller_user, "0015551234567");

            let caller_host = option.caller.host().to_string();
            assert_eq!(caller_host, "proxy-gw-us-west.internal");
        }
        RouteResult::Abort(_, _) => panic!("Expected forward, got abort"),
        RouteResult::NotHandled(_, _) => panic!("Expected abort, got NotHandled"),
        RouteResult::Queue { .. } => {
            panic!("unexpected queue result")
        }
        RouteResult::Application { .. } => panic!("unexpected Application route in test"),
    }
}

#[derive(Default)]
struct TestResourceLookup {
    queues: HashMap<String, RouteQueueConfig>,
}

impl TestResourceLookup {
    fn add_queue(&mut self, path: &str, config: RouteQueueConfig) {
        self.queues.insert(path.to_string(), config);
    }
}

#[async_trait]
impl RouteResourceLookup for TestResourceLookup {
    async fn load_queue(&self, path: &str) -> anyhow::Result<Option<RouteQueueConfig>> {
        Ok(self.queues.get(path).cloned())
    }
}

// Helper functions - removed mock implementations and replaced with real SIP message builders
fn create_invite_option(
    caller: &str,
    callee: &str,
    contact: Option<&str>,
    content_type: Option<&str>,
    headers: Option<Vec<rsipstack::sip::Header>>,
) -> InviteOption {
    let default_contact = format!(
        "sip:{}@192.168.1.1:5060",
        caller.split('@').next().unwrap_or("user")
    );
    let contact_uri = contact.unwrap_or(&default_contact);

    InviteOption {
        caller: caller.try_into().expect("Invalid caller URI"),
        callee: callee.try_into().expect("Invalid callee URI"),
        content_type: content_type.map(|s| s.to_string()),
        offer: content_type
            .filter(|ct| ct.contains("sdp"))
            .map(|_| create_minimal_sdp(caller).into_bytes()),
        contact: contact_uri.try_into().expect("Invalid contact URI"),
        headers,
        ..Default::default()
    }
}

fn create_sip_request(
    method: rsipstack::sip::Method,
    request_uri: &str,
    from: &str,
    to: &str,
    call_id: &str,
    cseq_num: u32,
    additional_headers: Option<Vec<rsipstack::sip::Header>>,
) -> rsipstack::sip::Request {
    let branch = format!("z9hG4bK{}", generate_random_string(16));
    let from_tag = generate_random_string(8);

    let mut headers = vec![
        rsipstack::sip::Header::Via(
            format!("SIP/2.0/UDP 192.168.1.1:5060;branch={}", branch)
                .try_into()
                .expect("Invalid Via header"),
        ),
        rsipstack::sip::Header::From(
            format!("{};tag={}", from, from_tag)
                .try_into()
                .expect("Invalid From header"),
        ),
        rsipstack::sip::Header::To(to.into()),
        rsipstack::sip::Header::CallId(call_id.into()),
        rsipstack::sip::Header::CSeq(
            format!("{} {}", cseq_num, method)
                .try_into()
                .expect("Invalid CSeq header"),
        ),
        rsipstack::sip::Header::MaxForwards(70.into()),
    ];

    if let Some(additional) = additional_headers {
        headers.extend(additional);
    }

    let body = if method == rsipstack::sip::Method::Invite {
        create_minimal_sdp(from).into_bytes()
    } else {
        Vec::new()
    };

    if !body.is_empty() {
        headers.push(rsipstack::sip::Header::ContentType(
            "application/sdp".into(),
        ));
        headers.push(rsipstack::sip::Header::ContentLength(
            (body.len() as u32).into(),
        ));
    }

    rsipstack::sip::Request {
        method,
        uri: request_uri.try_into().expect("Invalid request URI"),
        version: rsipstack::sip::Version::V2,
        headers: headers.into(),
        body,
    }
}

fn create_minimal_sdp(user_part: &str) -> String {
    let username = user_part.split('@').next().unwrap_or("user");
    let session_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    format!(
        "v=0\r\n\
         o={} {} {} IN IP4 192.168.1.1\r\n\
         s=Session\r\n\
         c=IN IP4 192.168.1.1\r\n\
         t=0 0\r\n\
         m=audio 5004 RTP/AVP 0 8\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:8 PCMA/8000\r\n",
        username, session_id, session_id
    )
}

fn generate_random_string(length: usize) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{:x}", timestamp).chars().take(length).collect()
}

// Convenience functions for common test scenarios
fn create_test_invite_option() -> InviteOption {
    create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:1001@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    )
}

fn create_test_request() -> rsipstack::sip::Request {
    create_sip_request(
        rsipstack::sip::Method::Invite,
        "sip:1001@rustpbx.com",
        "Alice <sip:alice@rustpbx.com>",
        "Bob <sip:1001@rustpbx.com>",
        &format!("{}@rustpbx.com", generate_random_string(8)),
        1,
        None,
    )
}

/// The engine enforces the console's `direction` column: a rule restricted
/// to one direction never takes calls of the other, and an internal call
/// only matches `Any` rules.
#[tokio::test]
async fn test_direction_restricted_route_only_matches_its_direction() {
    async fn matches_outbound(direction: RouteDirection) -> bool {
        let routes = vec![RouteRule {
            name: "restricted".into(),
            priority: 100,
            direction,
            match_conditions: MatchConditions {
                to_user: Some("1001".into()),
                ..Default::default()
            },
            action: RouteAction {
                dest: Some(DestConfig::Single("outbound-trunk".into())),
                select: "rr".into(),
                ..Default::default()
            },
            ..Default::default()
        }];
        let result = match_invite(
            Some(&HashMap::new()),
            Some(&routes),
            None,
            create_test_invite_option(),
            &create_test_request(),
            None,
            Arc::new(RoutingState::new()),
            &DialDirection::Outbound,
        )
        .await
        .unwrap();
        matches!(result, RouteResult::Forward(_))
    }

    assert!(matches_outbound(RouteDirection::Any).await);
    assert!(matches_outbound(RouteDirection::Outbound).await);
    assert!(
        !matches_outbound(RouteDirection::Inbound).await,
        "an inbound-only rule must not take an outbound call"
    );
}

#[tokio::test]
async fn test_match_invite_application_action() {
    let routing_state = Arc::new(RoutingState::new());
    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "voicemail_route".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("voicemail".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            action: Some("application".to_string()),
            app: Some("voicemail".to_string()),
            app_params: Some(serde_json::json!({"mailbox": "1001"})),
            auto_answer: true,
            ..Default::default()
        },
        ..Default::default()
    }];

    let option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:voicemail@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );
    let origin = create_test_request();
    let trunks = HashMap::new();

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Application {
            app_name,
            app_params,
            auto_answer,
            ..
        } => {
            assert_eq!(app_name, "voicemail");
            assert_eq!(app_params, Some(serde_json::json!({"mailbox": "1001"})));
            assert!(auto_answer);
        }
        RouteResult::Forward(_) => panic!("Expected Application, got Forward"),
        RouteResult::NotHandled(_, _) => panic!("Expected Application, got NotHandled"),
        RouteResult::Abort(_, _) => panic!("Expected Application, got Abort"),
        RouteResult::Queue { .. } => panic!("Expected Application, got Queue"),
    }
}

#[tokio::test]
async fn test_match_invite_application_inferred_from_app_field() {
    let routing_state = Arc::new(RoutingState::new());
    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "implicit_app_route".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("vm".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            app: Some("voicemail".to_string()),
            app_params: None,
            ..Default::default()
        },
        ..Default::default()
    }];

    let option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:vm@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );
    let origin = create_test_request();
    let trunks = HashMap::new();

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Application { app_name, .. } => {
            assert_eq!(app_name, "voicemail");
        }
        _ => panic!("Expected Application"),
    }
}

#[tokio::test]
async fn test_match_invite_application_auto_answer_false() {
    let routing_state = Arc::new(RoutingState::new());
    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "custom_app_route".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("custom".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            action: Some("application".to_string()),
            app: Some("custom_app".to_string()),
            app_params: Some(serde_json::json!({"mode": "interactive"})),
            auto_answer: false,
            ..Default::default()
        },
        ..Default::default()
    }];

    let option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:custom@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );
    let origin = create_test_request();
    let trunks = HashMap::new();

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Application {
            app_name,
            auto_answer,
            ..
        } => {
            assert_eq!(app_name, "custom_app");
            assert!(!auto_answer);
        }
        _ => panic!("Expected Application"),
    }
}

#[tokio::test]
async fn test_match_invite_application_with_rewrite_headers() {
    let routing_state = Arc::new(RoutingState::new());
    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "app_with_headers".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("ivrapp".to_string()),
            ..Default::default()
        },
        rewrite: Some(RewriteRules {
            headers: vec![
                ("header.X-Custom".to_string(), "custom-value".to_string()),
                (
                    "header.P-Asserted-Identity".to_string(),
                    "<sip:routing@pbx.com>".to_string(),
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        }),
        action: RouteAction {
            action: Some("application".to_string()),
            app: Some("ivr".to_string()),
            app_params: Some(serde_json::json!({"file": "config/ivr/test.toml"})),
            auto_answer: true,
            ..Default::default()
        },
        ..Default::default()
    }];

    let option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:ivrapp@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );
    let origin = create_test_request();
    let trunks = HashMap::new();

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Application {
            option, app_name, ..
        } => {
            assert_eq!(app_name, "ivr");
            let headers = option.headers.expect("routing should carry headers");
            assert!(
                headers
                    .iter()
                    .any(|h| { h.name() == "X-Custom" && h.value() == "custom-value" })
            );
            assert!(headers.iter().any(|h| {
                h.name() == "P-Asserted-Identity" && h.value() == "<sip:routing@pbx.com>"
            }));
        }
        _ => panic!("Expected Application"),
    }
}

#[test]
fn test_route_action_get_action_type_application() {
    let action_explicit = RouteAction {
        action: Some("application".to_string()),
        app: Some("voicemail".to_string()),
        ..Default::default()
    };
    assert_eq!(
        action_explicit.get_action_type(),
        rustpbx::proxy::routing::ActionType::Application
    );

    let action_implicit = RouteAction {
        action: None,
        app: Some("voicemail".to_string()),
        ..Default::default()
    };
    assert_eq!(
        action_implicit.get_action_type(),
        rustpbx::proxy::routing::ActionType::Application
    );

    let action_forward = RouteAction {
        action: None,
        dest: Some(DestConfig::Single("trunk1".to_string())),
        ..Default::default()
    };
    assert_eq!(
        action_forward.get_action_type(),
        rustpbx::proxy::routing::ActionType::Forward
    );
}

#[tokio::test]
async fn test_apply_trunk_config_rewrites_callee_host() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;

    let mut option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:1001@rustpbx.com", // Original callee host is rustpbx.com
        None,
        Some("application/sdp"),
        None,
    );

    let trunk = TrunkConfig {
        dest: "sip:carrier.gateway.com:5060".to_string(),
        username: Some("user".to_string()),
        password: Some("pass".to_string()),
        ..Default::default()
    };

    // Apply trunk config
    apply_trunk_config(&mut option, &trunk).unwrap();

    // Verify callee host is rewritten to trunk's dest
    assert_eq!(
        option.callee.host().to_string(),
        "carrier.gateway.com",
        "callee host should be rewritten to trunk's dest host"
    );

    // Verify callee port is preserved from trunk's dest
    assert_eq!(
        option.callee.host_with_port.port,
        Some(5060.into()),
        "callee port should be set from trunk's dest port"
    );

    // Verify destination is set
    assert!(option.destination.is_some(), "destination should be set");
    let dest = option.destination.unwrap();
    assert_eq!(
        dest.addr.host.to_string(),
        "carrier.gateway.com",
        "destination host should match trunk's dest"
    );

    // Verify credentials are set
    assert!(option.credential.is_some(), "credential should be set");
    let cred = option.credential.unwrap();
    assert_eq!(cred.username, "user");
    assert_eq!(cred.password, "pass");
}

#[tokio::test]
async fn test_apply_trunk_config_with_ipv6_dest() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;

    let mut option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:1001@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );

    // Use a hostname that resolves to IPv6 instead of raw IPv6 literal
    let trunk = TrunkConfig {
        dest: "sip:ipv6.carrier.com:5060".to_string(),
        ..Default::default()
    };

    apply_trunk_config(&mut option, &trunk).unwrap();

    assert_eq!(
        option.callee.host().to_string(),
        "ipv6.carrier.com",
        "callee host should be rewritten to trunk dest"
    );
}

#[tokio::test]
async fn test_apply_trunk_config_preserves_callee_user() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;

    let mut option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:1001@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );

    let trunk = TrunkConfig {
        dest: "sip:carrier.com:5060".to_string(),
        ..Default::default()
    };

    apply_trunk_config(&mut option, &trunk).unwrap();

    // Verify callee user is preserved
    assert_eq!(
        option.callee.user().unwrap_or_default(),
        "1001",
        "callee user should be preserved during trunk rewrite"
    );
}

#[tokio::test]
async fn test_match_invite_queue_with_trunk_rewrites_callee() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();
    trunks.insert(
        "wholesale_carrier".to_string(),
        TrunkConfig {
            dest: "sip:sip.carrier.com:5060".to_string(),
            username: Some("carrier_user".to_string()),
            password: Some("carrier_pass".to_string()),
            ..Default::default()
        },
    );

    // Create a queue route that uses the wholesale trunk
    // Note: when queue has explicit targets, trunk config is NOT applied
    // When queue has NO targets (dial_strategy is None), trunk config IS applied
    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "wholesale_route".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("^\\d+$".to_string()), // Match numeric destinations
            ..Default::default()
        },
        action: RouteAction {
            action: Some("queue".to_string()),
            queue: Some("sales".to_string()),
            dest: Some(DestConfig::Single("wholesale_carrier".to_string())),
            ..Default::default()
        },
        ..Default::default()
    }];

    // Queue config WITHOUT targets - will use trunk from route's dest
    let mut lookup = TestResourceLookup::default();
    lookup.add_queue(
        "sales",
        RouteQueueConfig {
            name: Some("sales".to_string()),
            accept_immediately: true,
            // No strategy.targets - will rely on trunk from route
            ..Default::default()
        },
    );

    let option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:8613888888888@rustpbx.com", // Original callee has local domain
        None,
        Some("application/sdp"),
        None,
    );

    let origin = create_sip_request(
        rsipstack::sip::Method::Invite,
        "sip:8613888888888@rustpbx.com",
        "Alice <sip:alice@rustpbx.com>",
        "Bob <sip:8613888888888@rustpbx.com>",
        "test-call-id@rustpbx.com",
        1,
        None,
    );

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        Some(&lookup),
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Queue { option, .. } => {
            // Verify callee is rewritten to trunk's dest
            assert_eq!(
                option.callee.host().to_string(),
                "sip.carrier.com",
                "callee host should be rewritten to trunk's sip_server"
            );

            // Verify destination is set (this triggers skip of same_realm check)
            assert!(
                option.destination.is_some(),
                "destination should be set for trunk routing"
            );

            // Verify credentials are set from trunk
            assert!(
                option.credential.is_some(),
                "credential should be set from trunk config"
            );

            // Verify callee user is preserved
            assert_eq!(
                option.callee.user().unwrap_or_default(),
                "8613888888888",
                "callee user should be preserved"
            );
        }
        _ => panic!("Expected Queue result, got non-queue result"),
    }
}

#[tokio::test]
async fn test_match_invite_forward_with_trunk_rewrites_callee() {
    let routing_state = Arc::new(RoutingState::new());
    let mut trunks = HashMap::new();
    trunks.insert(
        "carrier1".to_string(),
        TrunkConfig {
            dest: "sip:10.0.0.1:5060".to_string(),
            username: Some("user1".to_string()),
            password: Some("pass1".to_string()),
            ..Default::default()
        },
    );

    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "route_to_carrier".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            to_user: Some("^9\\d+$".to_string()), // Match outbound dialing prefix
            ..Default::default()
        },
        action: RouteAction {
            dest: Some(DestConfig::Single("carrier1".to_string())),
            select: "rr".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }];

    let option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:91234567890@rustpbx.com", // Local domain, but should route to trunk
        None,
        Some("application/sdp"),
        None,
    );

    let origin = create_sip_request(
        rsipstack::sip::Method::Invite,
        "sip:91234567890@rustpbx.com",
        "Alice <sip:alice@rustpbx.com>",
        "Bob <sip:91234567890@rustpbx.com>",
        "test-call-id@rustpbx.com",
        1,
        None,
    );

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        option,
        &origin,
        None,
        routing_state,
        &DialDirection::Outbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget { option, .. } = targets.pop().unwrap();
            // Verify callee is rewritten to trunk's dest
            assert_eq!(
                option.callee.host().to_string(),
                "10.0.0.1",
                "callee host should be rewritten to trunk's IP"
            );

            // Verify port is set correctly
            assert_eq!(
                option.callee.host_with_port.port,
                Some(5060.into()),
                "callee port should be set from trunk's dest"
            );

            // Verify destination is set
            assert!(option.destination.is_some(), "destination should be set");

            // Verify callee user is preserved
            assert_eq!(
                option.callee.user().unwrap_or_default(),
                "91234567890",
                "callee user should be preserved during trunk rewrite"
            );
        }
        _ => panic!("Expected Forward result"),
    }
}

#[tokio::test]
async fn test_trunk_transport_preserved_in_destination() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;

    let mut option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:1001@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );

    // Test TLS transport
    let trunk_tls = TrunkConfig {
        dest: "sip:secure.carrier.com:5061".to_string(),
        transport: Some("tls".to_string()),
        ..Default::default()
    };

    apply_trunk_config(&mut option, &trunk_tls).unwrap();

    let dest = option.destination.unwrap();
    assert_eq!(dest.r#type, Some(rsipstack::sip::transport::Transport::Tls));
}

#[test]
fn test_apply_trunk_config_pai_enabled_is_independent_of_credentials() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;

    for rewrite in [true, false] {
        for username in [None, Some("account".to_string())] {
            let trunk = TrunkConfig {
                dest: "sip:ims.example.com".into(),
                send_p_asserted_identity: Some(true),
                rewrite_hostport: rewrite,
                username: username.clone(),
                ..Default::default()
            };
            let mut option = create_invite_option(
                "sip:+12025550123@198.51.100.5", "sip:10086@pbx.local",
                None, Some("application/sdp"), None,
            );
            option.headers = Some(vec![
                rsipstack::sip::Header::Other("P-Asserted-Identity".into(), "<sip:explicit@old.test>".into()),
                rsipstack::sip::Header::Other("X-Test".into(), "keep".into()),
            ]);
            apply_trunk_config(&mut option, &trunk).unwrap();
            let headers = option.headers.as_ref().unwrap();
            let pai: Vec<_> = headers.iter().filter(|h| h.name().eq_ignore_ascii_case("P-Asserted-Identity")).collect();
            assert_eq!(pai.len(), 2);
            assert_eq!(pai[0].value(), "<sip:explicit@old.test>");
            assert_eq!(pai[1].value(), "<sip:+12025550123@198.51.100.5>");
            let expected_host = if rewrite { "ims.example.com" } else { "198.51.100.5" };
            assert_eq!(option.caller.host().to_string(), expected_host);
            assert!(headers.iter().any(|h| h.name() == "X-Test" && h.value() == "keep"));
        }
    }
}

#[test]
fn test_apply_trunk_config_pai_disabled_preserves_explicit_headers() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;
    for setting in ["", "send_p_asserted_identity = false"] {
        let trunk: TrunkConfig = toml::from_str(&format!(r#"
            dest = "sip:ims.example.com"
            username = "account"
            password = "password"
            {setting}
        "#)).unwrap();
        let mut option = create_invite_option(
            "sip:alice@pbx.local", "sip:10086@pbx.local",
            None, Some("application/sdp"), None,
        );
        apply_trunk_config(&mut option, &trunk).unwrap();
        assert!(option.headers.iter().flatten().all(|h| !h.name().eq_ignore_ascii_case("P-Asserted-Identity")));
        option.headers = Some(vec![rsipstack::sip::Header::Other(
            "P-Asserted-Identity".into(), "<sip:explicit@ims.example.com>".into(),
        )]);
        apply_trunk_config(&mut option, &trunk).unwrap();
        assert_eq!(option.headers.as_ref().unwrap()[0].value(), "<sip:explicit@ims.example.com>");
    }
}

#[test]
fn test_apply_trunk_config_does_not_add_p_asserted_identity() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;

    let mut option = create_invite_option(
        "sip:alice@rustpbx.com",
        "sip:1001@rustpbx.com",
        None,
        Some("application/sdp"),
        None,
    );

    let trunk = TrunkConfig {
        dest: "sip:carrier.com:5060".to_string(),
        username: Some("auth_user".to_string()),
        password: Some("auth_pass".to_string()),
        ..Default::default()
    };

    apply_trunk_config(&mut option, &trunk).unwrap();

    // Trunk credentials must not implicitly assert the caller's identity.
    assert!(
        !option.headers.iter().flatten().any(|header| header
            .to_string()
            .split_once(':')
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case("P-Asserted-Identity"))),
        "Trunk authentication must not add P-Asserted-Identity"
    );
    let credential = option.credential.as_ref().expect("trunk credentials");
    assert_eq!(credential.username, "auth_user");
    assert_eq!(credential.password, "auth_pass");
    assert_eq!(option.caller.host().to_string(), "carrier.com");
}

// ============================================================================
// rewrite_hostport tests
// ============================================================================

// The originate direct-to-trunk path (rwi::processor::apply_explicit_originate_trunk)
// relies on apply_trunk_config to stamp an otherwise-unrouted originate InviteOption
// (destination/credential unset) with the trunk's next-hop + credential. These two
// tests pin that contract.
#[tokio::test]
async fn test_apply_trunk_config_originate_auth_trunk_stamps_dest_and_credential() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;

    // Mirrors the RWI originate's base InviteOption: destination/credential unset.
    let mut option = create_invite_option(
        "sip:rwi@pbx.invalid",
        "sip:18005551234@example.invalid",
        None,
        Some("application/sdp"),
        None,
    );
    assert!(option.destination.is_none());
    assert!(option.credential.is_none());

    let trunk = TrunkConfig {
        dest: "sip:1.2.3.4:5060".to_string(),
        username: Some("user1".to_string()),
        password: Some("pass1".to_string()),
        transport: Some("udp".to_string()),
        ..Default::default()
    };

    apply_trunk_config(&mut option, &trunk).unwrap();

    let dest = option.destination.expect("destination stamped");
    assert!(
        dest.addr.to_string().contains("1.2.3.4:5060"),
        "dest={}",
        dest.addr
    );
    let cred = option.credential.expect("credential stamped");
    assert_eq!(cred.username, "user1");
    assert_eq!(cred.password, "pass1");
    // rewrite_hostport defaults true -> callee host becomes the trunk dest host.
    assert!(option.callee.host().to_string().contains("1.2.3.4"));
}

#[tokio::test]
async fn test_apply_trunk_config_originate_ip_auth_trunk_sets_no_credential() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;

    // An IP-auth trunk (no username/password) still gets a destination, but no
    // credential — correct, and not a regression of the no-auth case.
    let mut option = create_invite_option(
        "sip:rwi@pbx.invalid",
        "sip:18005551234@example.invalid",
        None,
        Some("application/sdp"),
        None,
    );
    let trunk = TrunkConfig {
        dest: "sip:5.6.7.8:5060".to_string(),
        ..Default::default()
    };

    apply_trunk_config(&mut option, &trunk).unwrap();

    assert!(option.destination.is_some());
    assert!(option.credential.is_none());
}

#[tokio::test]
async fn test_apply_trunk_config_rewrite_hostport_true() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;

    let mut option = create_invite_option(
        "sip:alice@original.com",
        "sip:1001@original.com:5060", // Original callee host
        None,
        Some("application/sdp"),
        None,
    );

    // trunk with rewrite_hostport = true (default)
    let trunk = TrunkConfig {
        dest: "sip:carrier.gateway.com:5080".to_string(),
        rewrite_hostport: true,
        ..Default::default()
    };

    apply_trunk_config(&mut option, &trunk).unwrap();

    // Verify callee host is rewritten to trunk's dest
    assert_eq!(
        option.callee.host().to_string(),
        "carrier.gateway.com",
        "callee host should be rewritten when rewrite_hostport is true"
    );
    assert_eq!(
        option.callee.host_with_port.port,
        Some(5080.into()),
        "callee port should be rewritten when rewrite_hostport is true"
    );

    // Verify caller host is also rewritten to trunk's dest
    assert_eq!(
        option.caller.host().to_string(),
        "carrier.gateway.com",
        "caller host should be rewritten when rewrite_hostport is true"
    );
    assert_eq!(
        option.caller.host_with_port.port,
        Some(5080.into()),
        "caller port should be rewritten when rewrite_hostport is true"
    );

    // Verify destination is still set
    assert!(option.destination.is_some());
}

#[tokio::test]
async fn test_apply_trunk_config_rewrite_hostport_false() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;

    let mut option = create_invite_option(
        "sip:alice@original.com",
        "sip:1001@original.com:5060", // Original callee host
        None,
        Some("application/sdp"),
        None,
    );

    // trunk with rewrite_hostport = false
    let trunk = TrunkConfig {
        dest: "sip:carrier.gateway.com:5080".to_string(),
        rewrite_hostport: false,
        ..Default::default()
    };

    apply_trunk_config(&mut option, &trunk).unwrap();

    // Verify callee host is NOT rewritten
    assert_eq!(
        option.callee.host().to_string(),
        "original.com",
        "callee host should NOT be rewritten when rewrite_hostport is false"
    );
    assert_eq!(
        option.callee.host_with_port.port,
        Some(5060.into()),
        "callee port should NOT be rewritten when rewrite_hostport is false"
    );

    // Verify caller host is also NOT rewritten
    assert_eq!(
        option.caller.host().to_string(),
        "original.com",
        "caller host should NOT be rewritten when rewrite_hostport is false"
    );
    assert_eq!(
        option.caller.host_with_port.port, None,
        "caller port should NOT be rewritten when rewrite_hostport is false"
    );

    // Verify destination is still set to trunk's dest
    assert!(option.destination.is_some());
    let dest = option.destination.unwrap();
    assert_eq!(
        dest.addr.host.to_string(),
        "carrier.gateway.com",
        "destination should still be set to trunk's dest"
    );
}

#[tokio::test]
async fn test_apply_trunk_config_rewrite_hostport_default() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;

    let mut option = create_invite_option(
        "sip:alice@original.com",
        "sip:1001@original.com:5060",
        None,
        Some("application/sdp"),
        None,
    );

    // trunk with default TrunkConfig (rewrite_hostport should default to true)
    let trunk = TrunkConfig {
        dest: "sip:carrier.gateway.com:5080".to_string(),
        ..Default::default()
    };

    apply_trunk_config(&mut option, &trunk).unwrap();

    // Verify callee host is rewritten (default behavior)
    assert_eq!(
        option.callee.host().to_string(),
        "carrier.gateway.com",
        "callee host should be rewritten by default (rewrite_hostport defaults to true)"
    );
}

#[tokio::test]
async fn test_apply_trunk_config_rewrite_hostport_preserves_user() {
    use rustpbx::proxy::routing::matcher::apply_trunk_config;

    // Test that callee user is preserved regardless of rewrite_hostport setting
    let test_cases = vec![
        (
            true,
            "callee user should be preserved with rewrite_hostport=true",
        ),
        (
            false,
            "callee user should be preserved with rewrite_hostport=false",
        ),
    ];

    for (rewrite, msg) in test_cases {
        let mut option = create_invite_option(
            "sip:alice@original.com",
            "sip:12345@original.com:5060",
            None,
            Some("application/sdp"),
            None,
        );

        let trunk = TrunkConfig {
            dest: "sip:carrier.com:5080".to_string(),
            rewrite_hostport: rewrite,
            ..Default::default()
        };

        apply_trunk_config(&mut option, &trunk).unwrap();

        assert_eq!(option.callee.user().unwrap_or_default(), "12345", "{}", msg);
    }
}

// ── Trunk CPS / Concurrent rate-limit enforcement ─────────────────────────
//
// These tests verify that `max_cps` / `max_concurrent` configured on a SIP
// trunk are actually enforced during routing, and that acquired slots are
// correctly released or attached to the resulting hints.

/// Helper: build a trunks map with one inbound and one outbound trunk.
fn make_trunks_with_limits(
    inbound_name: &str,
    inbound_limits: (Option<u32>, Option<u32>),
    outbound_name: &str,
    outbound_limits: (Option<u32>, Option<u32>),
) -> HashMap<String, TrunkConfig> {
    let mut trunks = HashMap::new();
    trunks.insert(
        inbound_name.to_string(),
        TrunkConfig {
            dest: "sip:192.168.3.7:5060".to_string(),
            codec: vec!["pcma".to_string()],
            direction: Some(TrunkDirection::Inbound),
            inbound_hosts: vec!["192.168.3.7".to_string()],
            max_calls: inbound_limits.0,
            max_cps: inbound_limits.1,
            cps_limiter: inbound_limits
                .1
                .and_then(NonZeroU32::new)
                .map(CpsLimiter::new)
                .map(Arc::new),
            concurrent_call_limiter: inbound_limits
                .0
                .map(ConcurrentCallLimiter::new)
                .map(Arc::new),
            ..Default::default()
        },
    );
    trunks.insert(
        outbound_name.to_string(),
        TrunkConfig {
            dest: "sip:gateway.example.com:5060".to_string(),
            codec: vec!["pcmu".to_string()],
            direction: Some(TrunkDirection::Outbound),
            max_calls: outbound_limits.0,
            max_cps: outbound_limits.1,
            cps_limiter: outbound_limits
                .1
                .and_then(NonZeroU32::new)
                .map(CpsLimiter::new)
                .map(Arc::new),
            concurrent_call_limiter: outbound_limits
                .0
                .map(ConcurrentCallLimiter::new)
                .map(Arc::new),
            ..Default::default()
        },
    );
    trunks
}

/// Helper: a simple forward rule matching any callee to `outbound`.
fn forward_route(outbound: &str) -> Vec<RouteRule> {
    vec![RouteRule {
        direction: Default::default(),
        name: "forward".to_string(),
        priority: 100,
        match_conditions: MatchConditions::default(),
        action: RouteAction {
            dest: Some(DestConfig::Single(outbound.to_string())),
            select: "rr".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }]
}

fn inbound_source_trunk(name: &str) -> SourceTrunk {
    SourceTrunk {
        name: name.to_string(),
        id: None,
        direction: Some(TrunkDirection::Inbound),
    }
}

fn trunk_concurrent_count(trunks: &HashMap<String, TrunkConfig>, name: &str) -> u32 {
    trunks
        .get(name)
        .and_then(|trunk| trunk.concurrent_call_limiter.as_ref())
        .map(|limiter| limiter.current())
        .unwrap_or(0)
}

#[tokio::test]
async fn test_source_trunk_cps_limit_rejects() {
    let trunks = make_trunks_with_limits(
        "in",
        (None, Some(1)), // max_cps = 1
        "out",
        (None, None),
    );
    let routing_state = Arc::new(RoutingState::new());
    let routes = forward_route("out");
    let source = inbound_source_trunk("in");

    // First call passes.
    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .unwrap();
    assert!(
        matches!(
            result,
            RouteResult::Forward(_) | RouteResult::NotHandled(_, _)
        ),
        "first call should pass"
    );

    // Second call within the same 1-second window should be rejected with 503.
    let result2 = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .unwrap();
    match result2 {
        RouteResult::Abort(code, _) => {
            assert_eq!(code, StatusCode::ServiceUnavailable);
        }
        _ => panic!("expected 503 abort, got unexpected RouteResult variant"),
    }
}

#[tokio::test]
async fn test_source_trunk_concurrent_limit_rejects() {
    let trunks = make_trunks_with_limits(
        "in",
        (Some(1), None), // max_concurrent = 1
        "out",
        (None, None),
    );
    let routing_state = Arc::new(RoutingState::new());
    let routes = forward_route("out");
    let source = inbound_source_trunk("in");

    // First call passes.
    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .unwrap();
    assert!(matches!(result, RouteResult::Forward(_)));

    // Second call without releasing should be rejected with 503.
    let result2 = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .unwrap();
    match result2 {
        RouteResult::Abort(code, _) => {
            assert_eq!(code, StatusCode::ServiceUnavailable);
        }
        _ => panic!("expected 503 abort, got unexpected RouteResult variant"),
    }
}

#[tokio::test]
async fn test_source_trunk_concurrent_releases_on_reject_action() {
    // If a routing rule has a Reject action, the source-trunk slot acquired at
    // the beginning must be released so subsequent calls are not stuck.
    let trunks = make_trunks_with_limits("in", (Some(1), None), "out", (None, None));
    let routing_state = Arc::new(RoutingState::new());
    let routes = vec![RouteRule {
        direction: Default::default(),
        name: "reject_all".to_string(),
        priority: 100,
        match_conditions: MatchConditions::default(),
        action: RouteAction {
            action: Some("reject".to_string()),
            reject: Some(RejectConfig {
                code: 603,
                reason: Some("declined".to_string()),
                headers: HashMap::new(),
            }),
            ..Default::default()
        },
        ..Default::default()
    }];
    let source = inbound_source_trunk("in");

    // First call is rejected by the rule; slot should be released.
    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .unwrap();
    assert!(matches!(result, RouteResult::Abort(_, _)));

    // Counter must be back to 0 after the reject released the slot.
    assert_eq!(
        trunk_concurrent_count(&trunks, "in"),
        0,
        "source trunk slot must be released after Reject action"
    );

    // A second call should pass the concurrent check (slot was released).
    let result2 = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .unwrap();
    assert!(matches!(result2, RouteResult::Abort(_, _)));
    assert_eq!(
        trunk_concurrent_count(&trunks, "in"),
        0,
        "source trunk slot must be released again"
    );
}

#[tokio::test]
async fn test_dest_trunk_concurrent_limit_rejects() {
    let trunks = make_trunks_with_limits(
        "in",
        (None, None),
        "out",
        (Some(1), None), // dest trunk max_concurrent = 1
    );
    let routing_state = Arc::new(RoutingState::new());
    let routes = forward_route("out");
    let source = inbound_source_trunk("in");

    // First forwarded call passes.
    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .unwrap();
    assert!(matches!(result, RouteResult::Forward(_)));

    // Second call to the same dest trunk should be rejected with 486.
    let result2 = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .unwrap();
    match result2 {
        RouteResult::Abort(code, _) => {
            assert_eq!(code, StatusCode::ServiceUnavailable);
        }
        _ => panic!("expected 503 abort for dest trunk, got unexpected RouteResult variant"),
    }
}

#[tokio::test]
async fn test_dest_trunk_reject_releases_source_slot() {
    // When the dest trunk is at capacity and the call is aborted, the source
    // trunk slot acquired earlier must also be released.
    let trunks = make_trunks_with_limits(
        "in",
        (Some(5), None), // source allows 5
        "out",
        (Some(1), None), // dest allows 1
    );
    let routing_state = Arc::new(RoutingState::new());
    let routes = forward_route("out");
    let source = inbound_source_trunk("in");

    // First call: source acquires 1, dest acquires 1.
    let r1 = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .unwrap();
    assert!(matches!(r1, RouteResult::Forward(_)));
    assert_eq!(trunk_concurrent_count(&trunks, "in"), 1);
    assert_eq!(trunk_concurrent_count(&trunks, "out"), 1);

    // Second call: dest is full → abort. Source slot for THIS call must be
    // released (the first call's source slot stays at 1 because it's attached
    // to the first call's hints for session-level release).
    let r2 = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .unwrap();
    assert!(matches!(
        r2,
        RouteResult::Abort(StatusCode::ServiceUnavailable, _)
    ));
    assert_eq!(
        trunk_concurrent_count(&trunks, "in"),
        1,
        "only the first (successful) call's source slot should remain; \
         the second call's source slot must be released on dest reject"
    );
}

#[tokio::test]
async fn test_trunk_concurrent_call_permits_attached_to_forward_hints() {
    let trunks = make_trunks_with_limits("in", (Some(10), None), "out", (Some(10), None));
    let routing_state = Arc::new(RoutingState::new());
    let routes = forward_route("out");
    let source = inbound_source_trunk("in");

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget {
                hints: Some(hints), ..
            } = targets.pop().unwrap()
            else {
                panic!("expected route hints");
            };
            assert_eq!(
                hints.concurrent_call_lease.len(),
                2,
                "both source and dest trunk holds should be attached"
            );
            assert_eq!(trunk_concurrent_count(&trunks, "in"), 1);
            assert_eq!(trunk_concurrent_count(&trunks, "out"), 1);
            let ctx = hints
                .extensions
                .get::<rustpbx::call::OutboundTrunkContext>()
                .expect("forward hints should include outbound trunk context");
            assert_eq!(ctx.name, "out");
        }
        _ => panic!("expected Forward with hints, got unexpected RouteResult variant"),
    }
}

#[tokio::test]
async fn test_no_limits_means_no_holds() {
    let trunks = make_trunks_with_limits("in", (None, None), "out", (None, None));
    let routing_state = Arc::new(RoutingState::new());
    let routes = forward_route("out");
    let source = inbound_source_trunk("in");

    let result = match_invite(
        Some(&trunks),
        Some(&routes),
        None,
        create_test_invite_option(),
        &create_test_request(),
        Some(&source),
        routing_state.clone(),
        &DialDirection::Inbound,
    )
    .await
    .unwrap();

    match result {
        RouteResult::Forward(mut targets) => {
            assert_eq!(targets.len(), 1);
            let RouteTarget { hints, .. } = targets.pop().unwrap();
            let holds = hints.map(|h| h.concurrent_call_lease).unwrap_or_default();
            assert!(holds.is_empty(), "no trunk holds when no limits configured");
        }
        _ => panic!("expected Forward"),
    }
}

#[test]
fn header_passthrough_default_all_allows_everything() {
    use rustpbx::proxy::routing::HeaderPassthrough;
    let rule = HeaderPassthrough::default();
    assert_eq!(
        rule.mode,
        rustpbx::proxy::routing::HeaderPassthroughMode::All
    );
    assert!(rule.allows("X-Smart2Agent"));
    assert!(rule.allows("X-Referred-Id"));
    assert!(rule.allows("x-smart2agent"));
}

#[test]
fn header_passthrough_whitelist_matches_case_insensitively() {
    use rustpbx::proxy::routing::{HeaderPassthrough, HeaderPassthroughMode};
    let rule = HeaderPassthrough {
        mode: HeaderPassthroughMode::Whitelist,
        whitelist: vec!["X-Smart2Agent".into(), "X-SmartParams".into()],
        blacklist: vec![],
    };
    assert!(rule.allows("x-smart2agent"));
    assert!(rule.allows("X-SMARTPARAMS"));
    assert!(!rule.allows("X-SmartBridgeType"));
    assert!(!rule.allows("X-Referred-Id"));
}

#[test]
fn header_passthrough_blacklist_excludes_matched() {
    use rustpbx::proxy::routing::{HeaderPassthrough, HeaderPassthroughMode};
    let rule = HeaderPassthrough {
        mode: HeaderPassthroughMode::Blacklist,
        whitelist: vec![],
        blacklist: vec!["x-token".into(), "authorization".into()],
    };
    assert!(rule.allows("X-Smart2Agent"));
    assert!(rule.allows("X-Referred-Id"));
    assert!(!rule.allows("X-Token"));
    assert!(!rule.allows("x-token"));
}

#[test]
fn header_passthrough_all_mode_honors_whitelist_then_blacklist() {
    use rustpbx::proxy::routing::{HeaderPassthrough, HeaderPassthroughMode};
    // mode=All + non-empty whitelist behaves like a whitelist
    let wl = HeaderPassthrough {
        mode: HeaderPassthroughMode::All,
        whitelist: vec!["X-Smart2Agent".into()],
        blacklist: vec![],
    };
    assert!(wl.allows("x-smart2agent"));
    assert!(!wl.allows("X-Referred-Id"));

    // mode=All + non-empty blacklist behaves like a blacklist
    let bl = HeaderPassthrough {
        mode: HeaderPassthroughMode::All,
        whitelist: vec![],
        blacklist: vec!["x-token".into()],
    };
    assert!(bl.allows("X-Smart2Agent"));
    assert!(!bl.allows("X-Token"));
}

#[test]
fn header_passthrough_lists_accept_prefix_patterns() {
    use rustpbx::proxy::routing::{HeaderPassthrough, HeaderPassthroughMode};
    let wl = HeaderPassthrough {
        mode: HeaderPassthroughMode::Whitelist,
        whitelist: vec!["x-*".into(), "P-Early-Media".into()],
        blacklist: vec![],
    };
    assert!(wl.allows("X-Smart2Agent"));
    assert!(wl.allows("p-early-media"));
    assert!(!wl.allows("P-Charging-Vector"));
    assert!(!wl.allows("X"));

    let bl = HeaderPassthrough {
        mode: HeaderPassthroughMode::Blacklist,
        whitelist: vec![],
        blacklist: vec!["P-*".into()],
    };
    assert!(bl.allows("X-Smart2Agent"));
    assert!(!bl.allows("P-Charging-Vector"));
}

#[test]
fn header_passthrough_none_forwards_nothing() {
    use rustpbx::proxy::routing::HeaderPassthrough;
    let none = HeaderPassthrough::none();
    assert!(!none.allows("X-Smart2Agent"));
    assert!(!none.allows("P-Early-Media"));
}

#[test]
fn trunk_dest_host_port_parses_uris_and_bare_addresses() {
    use rustpbx::proxy::routing::trunk_dest_host_port;
    assert_eq!(
        trunk_dest_host_port("sip:172.25.225.2:15060"),
        Some(("172.25.225.2".to_string(), 15060))
    );
    assert_eq!(
        trunk_dest_host_port("sip:gateway.example.com"),
        Some(("gateway.example.com".to_string(), 5060))
    );
    assert_eq!(
        trunk_dest_host_port("1.2.3.4:5080"),
        Some(("1.2.3.4".to_string(), 5080))
    );
    assert_eq!(
        trunk_dest_host_port("5.6.7.8"),
        Some(("5.6.7.8".to_string(), 5060))
    );
    assert_eq!(trunk_dest_host_port(""), None);
}

#[test]
fn find_trunk_by_dest_matches_host_port_case_insensitively() {
    use rustpbx::proxy::routing::{TrunkConfig, find_trunk_by_dest};
    let mut trunks = std::collections::HashMap::new();
    trunks.insert(
        "gw".to_string(),
        TrunkConfig {
            dest: "sip:GW.EXAMPLE.COM:5060".to_string(),
            ..Default::default()
        },
    );
    let hit = find_trunk_by_dest(&trunks, "gw.example.com", 5060);
    assert!(hit.is_some());
    assert_eq!(hit.unwrap().dest, "sip:GW.EXAMPLE.COM:5060");
    assert!(find_trunk_by_dest(&trunks, "gw.example.com", 5080).is_none());
    assert!(find_trunk_by_dest(&trunks, "other.example.com", 5060).is_none());
}

#[test]
fn trunk_config_deserializes_header_passthrough() {
    use rustpbx::proxy::routing::TrunkConfig;
    let toml_str = r#"
        dest = "sip:gw.example.com:5060"
        [header_passthrough]
        mode = "whitelist"
        whitelist = ["X-Smart2Agent", "X-SmartParams"]
        blacklist = []
    "#;
    let trunk: TrunkConfig = toml::from_str(toml_str).unwrap();
    let hp = trunk.header_passthrough.unwrap();
    assert_eq!(
        hp.mode,
        rustpbx::proxy::routing::HeaderPassthroughMode::Whitelist
    );
    assert!(hp.allows("x-smart2agent"));
    assert!(!hp.allows("X-SmartBridgeType"));
}

#[test]
fn trunk_config_header_passthrough_defaults_to_none() {
    use rustpbx::proxy::routing::TrunkConfig;
    let toml_str = r#"dest = "sip:gw.example.com:5060""#;
    let trunk: TrunkConfig = toml::from_str(toml_str).unwrap();
    assert!(trunk.header_passthrough.is_none());
}
