//! Recording scopes: the recording decision is made per call shape.
//!
//! A call is classified once, when its dialplan is built, into a shape —
//! inbound / outbound / extension-to-extension, plus the "three-way" and
//! "cluster child leg" facts. The policy consults the scopes for that shape,
//! most specific first: an explicit scope rule decides outright, and only
//! when none applies do the legacy direction / caller / callee selectors
//! decide. A policy without `scopes` therefore behaves exactly as before.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use super::common::{create_test_request, create_test_server_with_config};
use crate::call::{DialDirection, Location, RouteInvite, SipUser, TransactionCookie};
use crate::config::{
    CallBaseShape, CallShape, ProxyConfig, RecordingPolicy, RecordingScope,
    RecordingScopeDecision,
};
use crate::proxy::call::CallModule;

use RecordingScope::{ClusterChildLeg, ExtensionToExtension, ThreeWay, WholeCall};
use RecordingScopeDecision::{Inherit, Record, Skip};

fn rules(scopes: &[(&str, bool)]) -> RecordingPolicy {
    RecordingPolicy {
        enabled: Some(true),
        scopes: scopes.iter().map(|(key, record)| (key.to_string(), *record)).collect(),
        ..Default::default()
    }
}

fn plain(base: CallBaseShape) -> CallShape {
    CallShape {
        base,
        three_way: false,
        cluster_child_leg: false,
    }
}

fn internal() -> CallShape {
    plain(CallBaseShape::ExtensionToExtension)
}

fn decided(policy: &RecordingPolicy, shape: &CallShape) -> RecordingScopeDecision {
    policy.decision_for_shape(shape)
}

// ─────────────────────────────────────────────────────────────────────────────
// Shape classification
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn shapes_are_classified_from_the_call_direction() {
    assert_eq!(CallShape::classify(&DialDirection::Inbound), plain(CallBaseShape::Inbound));
    assert_eq!(CallShape::classify(&DialDirection::Outbound), plain(CallBaseShape::Outbound));
    assert_eq!(
        CallShape::classify(&DialDirection::Internal),
        internal()
    );
}

#[test]
fn scopes_are_consulted_most_specific_first() {
    assert_eq!(plain(CallBaseShape::Inbound).scope_chain(), vec![WholeCall]);
    assert_eq!(plain(CallBaseShape::Outbound).scope_chain(), vec![WholeCall]);
    assert_eq!(
        internal().scope_chain(),
        vec![ExtensionToExtension, WholeCall]
    );

    let mut three_way = internal();
    three_way.mark_three_way();
    assert_eq!(
        three_way.scope_chain(),
        vec![ThreeWay, ExtensionToExtension, WholeCall]
    );

    let mut child = plain(CallBaseShape::Inbound);
    child.cluster_child_leg = true;
    assert_eq!(child.scope_chain(), vec![ClusterChildLeg, WholeCall]);
}

// ─────────────────────────────────────────────────────────────────────────────
// Resolver
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn a_policy_without_scopes_inherits_for_every_shape() {
    let policy = rules(&[]);
    for shape in [
        plain(CallBaseShape::Inbound),
        plain(CallBaseShape::Outbound),
        internal(),
    ] {
        assert_eq!(decided(&policy, &shape), Inherit, "{shape:?}");
    }
    let mut three_way = internal();
    three_way.mark_three_way();
    assert_eq!(decided(&policy, &three_way), Inherit);
    // An adopted leg included: whether the owning node records the call is
    // said by that node, not guessed from the shape.
    assert_eq!(decided(&policy, &child_leg()), Inherit);
}

#[test]
fn whole_call_decides_every_shape() {
    let never = rules(&[("whole_call", false)]);
    let always = rules(&[("whole_call", true)]);
    for shape in [
        plain(CallBaseShape::Inbound),
        plain(CallBaseShape::Outbound),
        internal(),
    ] {
        assert_eq!(decided(&never, &shape), Skip, "{shape:?}");
        assert_eq!(decided(&always, &shape), Record, "{shape:?}");
    }
}

#[test]
fn extension_to_extension_narrows_whole_call_for_internal_calls_only() {
    let no_internal = rules(&[("whole_call", true), ("extension_to_extension", false)]);
    assert_eq!(decided(&no_internal, &internal()), Skip);
    assert_eq!(decided(&no_internal, &plain(CallBaseShape::Inbound)), Record);
    assert_eq!(decided(&no_internal, &plain(CallBaseShape::Outbound)), Record);

    // Without a whole_call rule the other shapes fall through to the selectors.
    let only_internal = rules(&[("extension_to_extension", true)]);
    assert_eq!(decided(&only_internal, &internal()), Record);
    assert_eq!(decided(&only_internal, &plain(CallBaseShape::Inbound)), Inherit);
}

#[test]
fn three_way_overrides_the_base_scopes() {
    let policy = rules(&[
        ("whole_call", true),
        ("extension_to_extension", true),
        ("three_way", false),
    ]);
    let mut three_way = internal();
    three_way.mark_three_way();
    assert_eq!(decided(&policy, &three_way), Skip);
    // The same call before it grew into a conference is still recorded.
    assert_eq!(decided(&policy, &internal()), Record);

    let only_three_way = rules(&[("three_way", true)]);
    assert_eq!(decided(&only_three_way, &three_way), Record);
    assert_eq!(decided(&only_three_way, &internal()), Inherit);
}

/// The node that owns a cluster call already records it; an adopted child
/// leg can be kept out of the generic recording without touching the rules
/// for calls this node owns. Whether the owning node records the call is
/// not for the scope to guess: the dispatching node says so (see
/// `OwnerRecordsCall`), and only then does the adopted leg yield.
#[test]
fn a_cluster_child_leg_can_be_excluded_from_the_generic_recording() {
    let policy = rules(&[("whole_call", true), ("cluster_child_leg", false)]);
    let mut child = plain(CallBaseShape::Inbound);
    child.cluster_child_leg = true;
    assert_eq!(decided(&policy, &child), Skip);
    assert_eq!(decided(&policy, &plain(CallBaseShape::Inbound)), Record);

    let inverted = rules(&[("whole_call", false), ("cluster_child_leg", true)]);
    assert_eq!(decided(&inverted, &child), Record);
    assert_eq!(decided(&inverted, &plain(CallBaseShape::Inbound)), Skip);

    // With nothing said about adopted legs, the rules of this node apply.
    let policy = rules(&[("whole_call", true)]);
    assert_eq!(decided(&policy, &child), Record);
}

#[test]
fn an_addon_scope_is_stored_by_name() {
    let policy: RecordingPolicy = toml::from_str(
        "enabled = true\n\n[scopes]\nagent_leg = true\nthree_way = false\n",
    )
    .expect("policy with an addon scope");
    assert_eq!(
        policy.scope_decision(&RecordingScope::Other("agent_leg".into())),
        Record
    );
    let mut three_way = plain(CallBaseShape::Outbound);
    three_way.mark_three_way();
    assert_eq!(decided(&policy, &three_way), Skip);
    // Core scopes the operator did not name stay untouched.
    assert_eq!(policy.scope_decision(&WholeCall), Inherit);
}

#[test]
fn merging_a_policy_overrides_scopes_per_key() {
    let base = rules(&[("whole_call", true), ("extension_to_extension", false)]);
    let override_ = rules(&[("extension_to_extension", true), ("three_way", false)]);
    let merged = base.merge_with(&override_);
    assert_eq!(merged.scope_decision(&WholeCall), Record);
    assert_eq!(merged.scope_decision(&ExtensionToExtension), Record);
    assert_eq!(merged.scope_decision(&ThreeWay), Skip);
}

#[test]
fn a_policy_without_scopes_serializes_as_before() {
    let json = serde_json::to_string(&RecordingPolicy::default()).unwrap();
    assert!(!json.contains("scopes"), "{json}");
}

// ─────────────────────────────────────────────────────────────────────────────
// Through the dialplan: tagging and the policy application
// ─────────────────────────────────────────────────────────────────────────────

struct PolicyRouteInvite(Option<RecordingPolicy>);

#[async_trait]
impl RouteInvite for PolicyRouteInvite {
    async fn route_invite(
        &self,
        option: rsipstack::dialog::invitation::InviteOption,
        _origin: &rsipstack::sip::Request,
        _direction: &DialDirection,
        _cookie: &TransactionCookie,
    ) -> Result<crate::config::RouteResult> {
        let mut hints = crate::config::DialplanHints::default();
        hints.recording = self.0.clone();
        Ok(crate::config::RouteResult::Forward(vec![
            crate::config::RouteTarget::new(option, Some(hints)),
        ]))
    }
}

const REALM: &str = "rustpbx.com";

async fn server() -> (Arc<crate::proxy::server::SipServerInner>, Arc<ProxyConfig>) {
    let (server, config) = create_test_server_with_config(ProxyConfig::default()).await;
    // A registered local user, so a call to it classifies as internal.
    server
        .locator
        .register(
            "bob",
            Some(REALM),
            Location {
                aor: "sip:bob@phone.invalid".parse().unwrap(),
                registered_aor: Some(format!("sip:bob@{REALM}").parse().unwrap()),
                destination: Some(rsipstack::transport::SipAddr {
                    r#type: Some(rsipstack::sip::Transport::Udp),
                    addr: rsipstack::sip::HostWithPort {
                        host: "127.0.0.1".parse().unwrap(),
                        port: Some(40000.into()),
                    },
                }),
                expires: 3600,
                ..Default::default()
            },
        )
        .await
        .expect("callee registration");
    (server, config)
}

fn caller() -> SipUser {
    SipUser {
        username: "alice".to_string(),
        realm: Some(REALM.to_string()),
        ..Default::default()
    }
}

/// Build the plan for alice → `callee` with `hint` as the route's recording
/// policy (`None` = the route carries none), the policy not yet applied.
async fn plan_with(
    server: &Arc<crate::proxy::server::SipServerInner>,
    config: &Arc<ProxyConfig>,
    hint: Option<&RecordingPolicy>,
    callee: &str,
    callee_realm: &str,
) -> crate::call::Dialplan {
    let module = CallModule::new(config.clone(), server.clone());
    let mut request = create_test_request(
        rsipstack::sip::Method::Invite,
        "alice",
        None,
        REALM,
        None,
    );
    request.uri = format!("sip:{callee}@{callee_realm}").parse().unwrap();
    request
        .headers
        .retain(|header| !matches!(header, rsipstack::sip::Header::To(_)));
    request.headers.push(
        rsipstack::sip::typed::To {
            display_name: None,
            uri: format!("sip:{callee}@{callee_realm}").parse().unwrap(),
            params: vec![],
        }
        .into(),
    );
    module
        .default_resolve(
            &request,
            Box::new(PolicyRouteInvite(hint.cloned())),
            &caller(),
            &TransactionCookie::default(),
        )
        .await
        .expect("the plan must be built")
}

/// Build the plan for alice → `callee` under `policy`, the policy not yet
/// applied.
async fn plan(
    server: &Arc<crate::proxy::server::SipServerInner>,
    config: &Arc<ProxyConfig>,
    policy: &RecordingPolicy,
    callee: &str,
    callee_realm: &str,
) -> crate::call::Dialplan {
    plan_with(server, config, Some(policy), callee, callee_realm).await
}

async fn records(plan: crate::call::Dialplan, server: &Arc<crate::proxy::server::SipServerInner>, config: &Arc<ProxyConfig>) -> bool {
    CallModule::new(config.clone(), server.clone())
        .apply_recording_policy(plan, &caller())
        .recording
        .enabled
}

/// A plan as the node that dispatched this leg left it: saying it has the
/// call's full-call recorder running.
fn owner_records(mut plan: crate::call::Dialplan) -> crate::call::Dialplan {
    plan.extensions.insert(crate::call::cookie::OwnerRecordsCall);
    plan
}

/// One whole-call recording per call, made by the session that owns it.
/// When the node that dispatched a leg has the call's recorder running and
/// says so, the leg makes no second file of the call; the addons still
/// learn that the call is recorded — only this leg's own recorder is off.
#[tokio::test]
async fn a_leg_whose_owner_records_the_call_is_not_recorded_again() {
    let (server, config) = server().await;
    let module = CallModule::new(config.clone(), server.clone());
    // Nothing said: this node's rules apply, as they always did.
    assert!(records(plan(&server, &config, &rules(&[]), "bob", REALM).await, &server, &config).await);

    let applied = module.apply_recording_policy(
        owner_records(plan(&server, &config, &rules(&[]), "bob", REALM).await),
        &caller(),
    );
    assert!(!applied.recording.enabled, "the owner records the call");
    let in_force = applied
        .extensions
        .get::<crate::call::EffectiveRecordingPolicy>()
        .expect("the policy is still stamped for addons");
    assert!(in_force.full_call_auto, "the call is recorded — by its owner");
    assert_eq!(in_force.policy.enabled, Some(true));

    // A route that came with its recorder already built does not get past it.
    let prebuilt = owner_records(plan(&server, &config, &rules(&[("cluster_child_leg", false)]), "bob", REALM).await);
    assert!(prebuilt.recording.enabled, "the hint preset it");
    assert!(!records(prebuilt, &server, &config).await);

    // Asked for a copy of its own, the node records the leg.
    let asked = owner_records(
        plan(&server, &config, &rules(&[("cluster_child_leg", true)]), "bob", REALM).await,
    );
    assert!(records(asked, &server, &config).await);
}

/// The dispatcher's word is read behind the cluster-peer seam: an external
/// INVITE with the parameter planted on its From is not believed.
#[tokio::test]
async fn the_owner_records_fact_comes_from_a_cluster_peer_only() {
    let (mut server, config) = server().await;
    let peer: std::net::IpAddr = "192.0.2.44".parse().unwrap();
    Arc::get_mut(&mut server).expect("server not shared yet").cluster_peer_ips = vec![peer];
    let module = CallModule::new(config.clone(), server.clone());

    fn request(markers: usize) -> rsipstack::sip::Request {
        use rsipstack::sip::{Header, Param, ToTypedHeader};
        let mut request = create_test_request(
            rsipstack::sip::Method::Invite,
            "alice",
            None,
            REALM,
            None,
        );
        request.uri = format!("sip:bob@{REALM}").parse().unwrap();
        request
            .headers
            .retain(|header| !matches!(header, rsipstack::sip::Header::To(_)));
        request.headers.push(
            rsipstack::sip::typed::To {
                display_name: None,
                uri: format!("sip:bob@{REALM}").parse().unwrap(),
                params: vec![],
            }
            .into(),
        );
        for header in request.headers.iter_mut() {
            if let Header::From(from) = header {
                let mut from = from.typed().unwrap();
                from.params.extend((0..markers).map(|_| {
                    Param::Other(
                        crate::call::session_id::OWNER_RECORDS_FROM_PARAM.into(),
                        None,
                    )
                }));
                *header = from.into();
                break;
            }
        }
        request
    }
    fn cookie_from(ip: &str) -> TransactionCookie {
        let cookie = TransactionCookie::default();
        cookie.insert_extension(crate::call::CallerPeerContext(format!("{ip}:5060")));
        cookie
    }
    async fn owner_said(
        module: &CallModule,
        request: rsipstack::sip::Request,
        cookie: &TransactionCookie,
    ) -> bool {
        module
            .default_resolve(&request, Box::new(PolicyRouteInvite(None)), &caller(), cookie)
            .await
            .expect("the plan must be built")
            .extensions
            .get::<crate::call::cookie::OwnerRecordsCall>()
            .is_some()
    }

    assert!(owner_said(&module, request(1), &cookie_from("192.0.2.44")).await, "a cluster peer's word");
    assert!(!owner_said(&module, request(1), &cookie_from("192.0.2.99")).await, "not a cluster peer");
    assert!(!owner_said(&module, request(0), &cookie_from("192.0.2.44")).await, "the peer said nothing");
    assert!(!owner_said(&module, request(2), &cookie_from("192.0.2.44")).await, "not a generated From");
}

#[tokio::test]
async fn the_shape_is_tagged_when_the_plan_is_built() {
    let (server, config) = server().await;
    let policy = rules(&[]);
    let internal_plan = plan(&server, &config, &policy, "bob", REALM).await;
    assert_eq!(internal_plan.direction, DialDirection::Internal);
    assert_eq!(internal_plan.call_shape(), internal());

    let external = plan(&server, &config, &policy, "12025550100", "example.net").await;
    assert_eq!(external.direction, DialDirection::Outbound);
    assert_eq!(external.call_shape(), plain(CallBaseShape::Outbound));
}

#[tokio::test]
async fn internal_calls_follow_the_extension_to_extension_scope() {
    let (server, config) = server().await;

    // Today's behaviour: an enabled policy with no selectors records.
    let plain_policy = rules(&[]);
    assert!(records(plan(&server, &config, &plain_policy, "bob", REALM).await, &server, &config).await);

    let off = rules(&[("extension_to_extension", false)]);
    assert!(!records(plan(&server, &config, &off, "bob", REALM).await, &server, &config).await);

    let on = rules(&[("extension_to_extension", true)]);
    assert!(records(plan(&server, &config, &on, "bob", REALM).await, &server, &config).await);
}

#[tokio::test]
async fn other_calls_are_not_affected_by_the_extension_to_extension_scope() {
    let (server, config) = server().await;

    let no_internal = rules(&[("extension_to_extension", false)]);
    assert!(records(plan(&server, &config, &no_internal, "12025550100", "example.net").await, &server, &config).await);

    let nothing = rules(&[("whole_call", false)]);
    assert!(!records(plan(&server, &config, &nothing, "12025550100", "example.net").await, &server, &config).await);
}

/// The selectors are evaluated on the path where the policy is not carried
/// by the route (here: the server-wide policy) — a route hint and the
/// config-file policy pre-enable recording on the plan, which skips them.
#[tokio::test]
async fn a_scope_rule_decides_over_the_selectors() {
    use crate::config::RecordingDirection;
    let (server, config) = server().await;

    // The direction selector would exclude the internal call; the scope rule
    // records it anyway.
    let mut record_internal = rules(&[("extension_to_extension", true)]);
    record_internal.directions = vec![RecordingDirection::Outbound];
    server
        .recording_policy
        .store(Arc::new(Some(record_internal)));
    let internal_call = plan_with(&server, &config, None, "bob", REALM).await;
    assert!(records(internal_call, &server, &config).await);

    // ... and the other way round.
    let mut skip_internal = rules(&[("extension_to_extension", false)]);
    skip_internal.directions = vec![RecordingDirection::Internal];
    server
        .recording_policy
        .store(Arc::new(Some(skip_internal)));
    let internal_call = plan_with(&server, &config, None, "bob", REALM).await;
    assert!(!records(internal_call, &server, &config).await);

    // Without scope rules the selector decides.
    let mut only_outbound = rules(&[]);
    only_outbound.directions = vec![RecordingDirection::Outbound];
    server
        .recording_policy
        .store(Arc::new(Some(only_outbound)));
    let internal_call = plan_with(&server, &config, None, "bob", REALM).await;
    assert!(!records(internal_call, &server, &config).await);
}

/// A route hint (like the config-file policy) pre-enables recording on the
/// plan. The direction and allow/deny selectors must still refuse calls the
/// operator excluded — the historical gate (`!enabled`) let preset plans
/// bypass them and record everything.
#[tokio::test]
async fn selectors_apply_to_a_preset_plan() {
    use crate::config::RecordingDirection;
    let (server, config) = server().await;

    let mut outbound_only = rules(&[]);
    outbound_only.directions = vec![RecordingDirection::Outbound];
    let preset = plan(&server, &config, &outbound_only, "bob", REALM).await;
    assert!(
        preset.recording.enabled && preset.recording.option.is_none(),
        "the hint pre-enabled recording on the plan"
    );
    assert!(
        !records(preset, &server, &config).await,
        "an internal call excluded by the direction selector must not record"
    );

    // The same preset plan without a restriction records.
    let preset = plan(&server, &config, &rules(&[]), "bob", REALM).await;
    assert!(records(preset, &server, &config).await);

    // caller_deny refuses a pre-enabled plan the same way.
    let mut deny_caller = rules(&[]);
    deny_caller.caller_deny = vec!["*".to_string()];
    let preset = plan(&server, &config, &deny_caller, "bob", REALM).await;
    assert!(!records(preset, &server, &config).await);
}

/// Joining a conference applies the `three_way` rule to a session's own
/// recording: `false` ends it for everyone, `true` keeps exactly the file of
/// the session that created the room, no rule changes nothing.
fn child_leg() -> CallShape {
    let mut child = plain(CallBaseShape::Inbound);
    child.cluster_child_leg = true;
    child
}

#[test]
fn a_conference_join_ends_the_own_recording_per_the_three_way_rule() {
    let mut conference = internal();
    conference.mark_three_way();

    let untouched = rules(&[]);
    assert!(!untouched.conference_join_stops_session_recording(&conference, true));
    assert!(!untouched.conference_join_stops_session_recording(&conference, false));

    let never = rules(&[("three_way", false)]);
    assert!(never.conference_join_stops_session_recording(&conference, true));
    assert!(never.conference_join_stops_session_recording(&conference, false));

    let single_file = rules(&[("three_way", true)]);
    assert!(!single_file.conference_join_stops_session_recording(&conference, true));
    assert!(single_file.conference_join_stops_session_recording(&conference, false));

    // A whole_call refusal covers conferences too. A whole_call record rule
    // means the conference is recorded — again as the owner's single file,
    // so it does end the other participants' recordings.
    let all_off = rules(&[("whole_call", false)]);
    assert!(all_off.conference_join_stops_session_recording(&conference, true));
    let all_on = rules(&[("whole_call", true)]);
    assert!(!all_on.conference_join_stops_session_recording(&conference, true));
    assert!(all_on.conference_join_stops_session_recording(&conference, false));

    // The rule is about conferences: the same two-party call is untouched.
    assert!(!never.conference_join_stops_session_recording(&internal(), false));
}

/// `apply_recording_policy` leaves the policy in force on the plan for
/// addons deciding their own recording scopes — also when a scope rule
/// refused the call (the addon's scope may still be set), but not when
/// recording is disabled altogether.
#[tokio::test]
async fn the_plan_carries_the_policy_in_force_for_addons() {
    use crate::call::EffectiveRecordingPolicy;
    let (server, config) = server().await;
    let apply = |plan: crate::call::Dialplan| {
        let server = server.clone();
        let config = config.clone();
        async move {
            CallModule::new(config, server)
                .apply_recording_policy(plan, &caller())
        }
    };

    // Recorded: the full-call auto recorder is configured to run.
    let recorded = plan(&server, &config, &rules(&[("extension_to_extension", true)]), "bob", REALM).await;
    let recorded = apply(recorded).await;
    let stamp = recorded
        .extensions
        .get::<EffectiveRecordingPolicy>()
        .expect("the policy is stamped");
    assert_eq!(stamp.scope_decision(&ExtensionToExtension), Record);
    assert!(stamp.full_call_auto);

    // Refused by a scope rule: the policy stays visible, no full-call recorder.
    let refused = plan(&server, &config, &rules(&[("extension_to_extension", false)]), "bob", REALM).await;
    let refused = apply(refused).await;
    let stamp = refused
        .extensions
        .get::<EffectiveRecordingPolicy>()
        .expect("the policy is stamped");
    assert_eq!(stamp.scope_decision(&ExtensionToExtension), Skip);
    assert!(!stamp.full_call_auto);

    // An addon scope the operator named is readable as it was written.
    let with_addon = plan(&server, &config, &rules(&[("agent_leg", true)]), "bob", REALM).await;
    let with_addon = apply(with_addon).await;
    let stamp = with_addon.extensions.get::<EffectiveRecordingPolicy>().unwrap();
    assert_eq!(
        stamp.scope_decision(&RecordingScope::Other("agent_leg".into())),
        Record
    );

    // Recording disabled altogether: nothing is stamped.
    let mut disabled = rules(&[]);
    disabled.enabled = Some(false);
    let off = plan(&server, &config, &disabled, "bob", REALM).await;
    let off = apply(off).await;
    assert!(off.extensions.get::<EffectiveRecordingPolicy>().is_none());
}

/// The installer's auto-start decision and the plan's `full_call_auto` stamp
/// come from ONE resolution (the server's `effective_recording_policy`), so a
/// route that overrides `[recording].auto_start_except` moves both together.
/// Before this they could disagree: the stamp read the merged policy, the
/// installer read the server-wide one — addons were told the full-call
/// recorder would run while the installer skipped it.
#[tokio::test]
async fn route_override_of_auto_start_except_moves_stamp_and_installer_together() {
    use crate::call::EffectiveRecordingPolicy;
    use crate::proxy::proxy_call::sip_session::{SipSession, SipSessionHandle};

    let (server, config) = server().await;
    // Server-wide: recording on, auto start on, the queue app exempted.
    let server_policy = RecordingPolicy {
        enabled: Some(true),
        auto_start: Some(true),
        auto_start_except: vec!["queue".into()],
        ..Default::default()
    };
    server.recording_policy.store(Arc::new(Some(server_policy)));

    let queue_flow = |route: Option<&RecordingPolicy>| {
        let mut plan = crate::call::Dialplan::new(
            "auto-start-sync".into(),
            create_test_request(
                rsipstack::sip::Method::Invite,
                "alice",
                None,
                REALM,
                None,
            ),
            DialDirection::Internal,
        );
        plan.flow = crate::call::DialplanFlow::Application {
            app_name: "queue".into(),
            app_params: None,
            auto_answer: false,
        };
        plan.recording_policy = route.cloned();
        plan
    };

    // (a) No route override: the queue app is exempt — both agree on "off".
    let plan = queue_flow(None);
    let plan = CallModule::new(config.clone(), server.clone())
        .apply_recording_policy(plan, &caller());
    let stamp = plan.extensions.get::<EffectiveRecordingPolicy>().unwrap();
    assert!(!stamp.full_call_auto, "queue is exempt server-wide");
    let (session, _handle): (SipSession, SipSessionHandle) = session_on(server.clone(), plan).await;
    assert!(session.auto_recorder_exempted(), "installer: exempt");

    // (b) A route that re-scopes the exemption list to another app: the
    //     merged policy covers the queue — stamp and installer both flip.
    let route = RecordingPolicy {
        auto_start_except: vec!["ivr".into()],
        ..Default::default()
    };
    let plan = queue_flow(Some(&route));
    let plan = CallModule::new(config.clone(), server.clone())
        .apply_recording_policy(plan, &caller());
    let stamp = plan.extensions.get::<EffectiveRecordingPolicy>().unwrap();
    assert!(stamp.full_call_auto, "the route un-exempts the queue app");
    let (session, _handle): (SipSession, SipSessionHandle) = session_on(server.clone(), plan).await;
    assert!(!session.auto_recorder_exempted(), "installer: records");

    // (c) The same route exempting the queue itself — both "off" again.
    let route = RecordingPolicy {
        auto_start_except: vec!["queue".into()],
        ..Default::default()
    };
    let plan = queue_flow(Some(&route));
    let plan = CallModule::new(config.clone(), server.clone())
        .apply_recording_policy(plan, &caller());
    let stamp = plan.extensions.get::<EffectiveRecordingPolicy>().unwrap();
    assert!(!stamp.full_call_auto);
    let (session, _handle): (SipSession, SipSessionHandle) = session_on(server, plan).await;
    assert!(session.auto_recorder_exempted());
}

/// A bare session over `plan` on `server` (no media, no dialog) — enough to
/// evaluate the installer's policy decision.
async fn session_on(
    server: Arc<crate::proxy::server::SipServerInner>,
    plan: crate::call::Dialplan,
) -> (crate::proxy::proxy_call::sip_session::SipSession, crate::proxy::proxy_call::sip_session::SipSessionHandle) {
    use crate::call::TransactionCookie;
    use crate::proxy::proxy_call::state::CallContext;
    use crate::proxy::tests::common::{create_transaction, create_test_request};
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "alice",
        None,
        "rustpbx.com",
        None,
    );
    let (tx, _rx) = create_transaction(request).await;
    let (state_tx, _state_rx) = tokio::sync::mpsc::unbounded_channel();
    let dialog = server
        .dialog_layer
        .get_or_create_server_invite(&tx, state_tx, None, None)
        .expect("server dialog");
    let context = CallContext {
        session_id: plan.session_id.clone().unwrap_or_else(|| "auto-start-sync".to_string()),
        dialplan: Arc::new(plan),
        cookie: TransactionCookie::default(),
        start_time: std::time::Instant::now(),
        original_caller: "sip:alice@rustpbx.com".to_string(),
        original_callee: "sip:queue@rustpbx.com".to_string(),
        max_forwards: 70,
        created_at: chrono::Utc::now().to_rfc3339(),
        metadata: None,
    };
    let (session, handle, _rx) = crate::proxy::proxy_call::sip_session::SipSession::new(
        server,
        tokio_util::sync::CancellationToken::new(),
        None,
        context,
        dialog,
        false,
    );
    (session, handle)
}
