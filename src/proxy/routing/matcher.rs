use anyhow::{Result, anyhow};
use async_trait::async_trait;
use regex::Regex;
use rsipstack::{
    dialog::{authenticate::Credential, invitation::InviteOption},
    transport::SipAddr,
};
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::Arc,
};
use tracing::info;

use crate::{
    call::{
        DialDirection, RoutingState, concurrent_call_limiter::ConcurrentCallLease,
        policy::PolicyCheckStatus,
    },
    config::{DialplanHints, MediaProxyMode, RouteResult},
    proxy::routing::{
        ActionType, MediaMode, RouteQueueConfig, RouteRule, SourceTrunk, TrunkConfig,
    },
};

// Debug routes are now stored in ProxyDataContext.debug_routes
// and checked upstream in call.rs before calling match_invite.

#[derive(Debug, Default, Clone)]
pub struct RouteTrace {
    pub matched_rule: Option<String>,
    pub selected_trunk: Option<String>,
    pub used_default_route: bool,
    pub rewrite_operations: Vec<String>,
    pub abort: Option<RouteAbortTrace>,
}

#[derive(Debug, Clone)]
pub struct RouteAbortTrace {
    pub code: u16,
    pub reason: Option<String>,
}

#[async_trait]
pub trait RouteResourceLookup: Send + Sync {
    async fn load_queue(&self, path: &str) -> Result<Option<RouteQueueConfig>>;
}

/// Main routing function
///
/// Routes INVITE requests based on configured routing rules and trunk configurations:
/// 1. Match routing rules by priority
/// 2. Apply rewrite rules
/// 3. Select target trunk
/// 4. Set destination, headers and credentials
#[derive(Clone, Copy, PartialEq, Eq)]
enum MatchMode {
    Execute,
    Inspect,
}

#[allow(clippy::too_many_arguments)]
pub async fn match_invite(
    trunks: Option<&HashMap<String, TrunkConfig>>,
    routes: Option<&Vec<RouteRule>>,
    resource_lookup: Option<&dyn RouteResourceLookup>,
    option: InviteOption,
    origin: &rsipstack::sip::Request,
    source_trunk: Option<&SourceTrunk>,
    routing_state: Arc<RoutingState>,
    direction: &DialDirection,
) -> Result<RouteResult> {
    match_invite_impl(
        trunks,
        routes,
        resource_lookup,
        option,
        origin,
        source_trunk,
        routing_state,
        direction,
        MatchMode::Execute,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn match_invite_with_trace(
    trunks: Option<&HashMap<String, TrunkConfig>>,
    routes: Option<&Vec<RouteRule>>,
    resource_lookup: Option<&dyn RouteResourceLookup>,
    option: InviteOption,
    origin: &rsipstack::sip::Request,
    source_trunk: Option<&SourceTrunk>,
    routing_state: Arc<RoutingState>,
    direction: &DialDirection,
    trace: &mut RouteTrace,
) -> Result<RouteResult> {
    match_invite_impl(
        trunks,
        routes,
        resource_lookup,
        option,
        origin,
        source_trunk,
        routing_state,
        direction,
        MatchMode::Execute,
        Some(trace),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn inspect_invite(
    trunks: Option<&HashMap<String, TrunkConfig>>,
    routes: Option<&Vec<RouteRule>>,
    resource_lookup: Option<&dyn RouteResourceLookup>,
    option: InviteOption,
    origin: &rsipstack::sip::Request,
    source_trunk: Option<&SourceTrunk>,
    routing_state: Arc<RoutingState>,
    direction: &DialDirection,
) -> Result<RouteResult> {
    match_invite_impl(
        trunks,
        routes,
        resource_lookup,
        option,
        origin,
        source_trunk,
        routing_state,
        direction,
        MatchMode::Inspect,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn match_invite_impl(
    trunks: Option<&HashMap<String, TrunkConfig>>,
    routes: Option<&Vec<RouteRule>>,
    resource_lookup: Option<&dyn RouteResourceLookup>,
    option: InviteOption,
    origin: &rsipstack::sip::Request,
    source_trunk: Option<&SourceTrunk>,
    routing_state: Arc<RoutingState>,
    direction: &DialDirection,
    mode: MatchMode,
    mut trace: Option<&mut RouteTrace>,
) -> Result<RouteResult> {
    let mut option = option;
    let mut source_hints = None;
    // Concurrency slots acquired by policy checks for this match attempt. They
    // are attached to the successful RouteResult (so the session can release
    // them on hangup) and released inline if the match aborts after acquisition.
    let mut concurrency_holds: Vec<crate::call::policy::ConcurrencyHold> = Vec::new();
    // All concurrent-call permits acquired during this match.
    // Tenant/carrier integrations can use the same lease without adding fields.
    let mut concurrent_call_lease = ConcurrentCallLease::default();

    // ── Source (inbound) trunk CPS / concurrent enforcement ────────────────
    //
    // Enforce the `max_cps` / `max_concurrent` columns of the SIP trunk the
    // INVITE arrived on, before any routing decision is made. A reject here
    // returns 503 for either CPS or concurrent-call capacity.
    if let Some(source) = source_trunk
        && let Some(trunk) = trunks.and_then(|trunks| trunks.get(&source.name))
    {
        if let Some(limiter) = &trunk.cps_limiter {
            if let Err(reason) = limiter.try_acquire() {
                let status_code = 503;
                let code = rsipstack::sip::StatusCode::from(status_code);
                let phrase = reason.to_string();
                info!(
                    trunk = %source.name,
                    reason = %phrase,
                    "Source trunk CPS limit exceeded, rejecting call"
                );
                if let Some(trace) = &mut trace {
                    trace.abort = Some(RouteAbortTrace {
                        code: status_code,
                        reason: Some(phrase.clone()),
                    });
                }
                return Ok(RouteResult::Abort(code, Some(phrase)));
            }
        }

        if let Some(limiter) = &trunk.concurrent_call_limiter {
            match limiter.try_acquire() {
                Ok(permit) => concurrent_call_lease.push(permit),
                Err(reason) => {
                    let status_code = 503;
                    let code = rsipstack::sip::StatusCode::from(status_code);
                    let phrase = reason.to_string();
                    info!(
                        trunk = %source.name,
                        reason = %phrase,
                        "Source trunk concurrent-call limit exceeded, rejecting call"
                    );
                    if let Some(trace) = &mut trace {
                        trace.abort = Some(RouteAbortTrace {
                            code: status_code,
                            reason: Some(phrase.clone()),
                        });
                    }
                    return Ok(RouteResult::Abort(code, Some(phrase)));
                }
            }
        }
    }

    if let Some(trunk) =
        source_trunk.and_then(|source| trunks.and_then(|trunks| trunks.get(&source.name)))
    {
        merge_trunk_media_hints(&mut source_hints, trunk);
        if let Some(hints) = source_hints.as_mut() {
            // Source-trunk media network and outbound-signaling settings belong
            // to the caller leg / destination trunk, not the callee leg.
            hints.network_profile_id = None;
            hints.external_ip = None;
            hints.bind_ip = None;
            hints.support_prack = None;
        }
    }

    let routes = match routes {
        Some(routes) => routes,
        None => {
            // No routing rules configured; hand the source-trunk slot back to
            // the caller via hints so the session can release it on teardown.
            attach_concurrent_call_lease(
                &mut source_hints,
                std::mem::take(&mut concurrent_call_lease),
            );
            return Ok(RouteResult::NotHandled(option, source_hints));
        }
    };

    // Extract URI information early to avoid borrowing conflicts
    let caller_user = option.caller.user().unwrap_or_default().to_string();
    let caller_host = option.caller.host().clone();
    let callee_user = option.callee.user().unwrap_or_default().to_string();
    let callee_host = option.callee.host().clone();
    let request_user = origin.uri.user().unwrap_or_default().to_string();
    let request_host = origin.uri.host().clone();

    info!(
        "Matching {:?} caller={}@{}, callee={}@{}, request={}@{}",
        direction, caller_user, caller_host, callee_user, callee_host, request_user, request_host
    );

    // Traverse routing rules by priority
    for rule in routes {
        if let Some(true) = rule.disabled {
            continue;
        }

        // A rule restricted to one call direction never matches the others
        // (an internal call only matches `Any` rules). This is the engine
        // finally enforcing the `direction` column the console has always
        // shown.
        if !rule.direction.matches(direction) {
            continue;
        }

        if !rule.source_trunks.is_empty() {
            match source_trunk {
                Some(trunk)
                    if rule
                        .source_trunks
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(&trunk.name)) => {}
                Some(_) => continue,
                None => continue,
            }
        }

        if !rule.source_trunk_ids.is_empty() {
            match source_trunk.and_then(|t| t.id) {
                Some(id) if rule.source_trunk_ids.contains(&id) => {}
                _ => continue,
            }
        }

        // Check matching conditions
        let ctx = MatchContext {
            origin,
            caller_user: &caller_user,
            caller_host: &caller_host,
            callee_user: &callee_user,
            callee_host: &callee_host,
            request_user: &request_user,
            request_host: &request_host,
        };
        let rule_matched = matches_rule(rule, &ctx)?;

        if !rule_matched {
            continue;
        }

        // Resolve source trunk country
        let origin_country = if let Some(source) = source_trunk {
            trunks
                .and_then(|t| t.get(&source.name))
                .and_then(|c| c.country.as_deref())
        } else {
            None
        };

        let captures = collect_match_captures(rule, &ctx)?;

        if let Some(trace) = &mut trace {
            trace.matched_rule = Some(rule.name.clone());
        }

        // Apply rewrite rules
        let rewrites = if let Some(rewrite) = &rule.rewrite {
            if let Some(trace) = &mut trace {
                trace
                    .rewrite_operations
                    .extend(describe_rewrite_ops(rewrite));
            }
            apply_rewrite_rules(&mut option, rewrite, origin, &captures)?
        } else {
            HashMap::new()
        };

        info!(
            "Matched rule: {:?} action:{:?} rewrites:{:?}",
            rule.name, rule.action, rewrites
        );

        // Check Route Policy (using rewritten numbers)
        if let Some(policy) = &rule.policy
            && let Some(guard) = &routing_state.policy_guard
        {
            let current_caller = option.caller.user().unwrap_or_default();
            let current_callee = option.callee.user().unwrap_or_default();

            let outcome = guard
                .check_policy(
                    &rule.name,
                    policy,
                    current_caller,
                    current_callee,
                    origin_country,
                )
                .await?;
            concurrency_holds.extend(outcome.concurrency_holds);
            if let PolicyCheckStatus::Rejected(rejection) = outcome.status {
                let reason = rejection.to_string();
                info!(
                    "Call rejected by route policy: {} reason: {}",
                    rule.name, reason
                );
                if let Some(trace) = &mut trace {
                    trace.abort = Some(RouteAbortTrace {
                        code: rsipstack::sip::StatusCode::Forbidden.into(),
                        reason: Some(reason.clone()),
                    });
                }
                // Rule policy rejection never acquires a slot, but release any
                // holds defensively (none expected at this point).
                release_holds(&routing_state, &mut concurrency_holds).await;
                concurrent_call_lease.release_all();
                return Ok(RouteResult::Abort(
                    rsipstack::sip::StatusCode::Forbidden,
                    Some(reason),
                ));
            }
        }

        let mut hints = source_hints.take();
        if rule.disable_ice_servers.is_some() {
            let hints = hints.get_or_insert_with(DialplanHints::default);
            hints.disable_ice_servers = rule.disable_ice_servers;
        }
        if let Some(max_ring_time) = rule.max_ring_time {
            let hints = hints.get_or_insert_with(DialplanHints::default);
            hints.call_max_ring_time =
                (max_ring_time > 0).then(|| std::time::Duration::from_secs(max_ring_time as u64));
        }
        if let Some(busy_wait) = rule.action.busy_wait.as_ref().filter(|bw| bw.enabled) {
            let hints = hints.get_or_insert_with(DialplanHints::default);
            hints.busy_wait = Some(busy_wait.clone());
        }
        // Remember which route matched so the CDR reporter can attribute the
        // call to it (route id/name ride the dialplan extensions).
        {
            let hints = hints.get_or_insert_with(DialplanHints::default);
            hints.extensions.insert(crate::call::MatchedRoute {
                id: rule.id,
                name: rule.name.clone(),
            });
        }

        // Handle based on action type
        match rule.action.get_action_type() {
            ActionType::Reject => {
                if let Some(reject_config) = &rule.action.reject {
                    let reason = reject_config.reason.clone();
                    info!(
                        "Rejecting call with code {} and reason: {:?}",
                        reject_config.code, reason
                    );
                    if let Some(trace) = &mut trace {
                        trace.abort = Some(RouteAbortTrace {
                            code: reject_config.code,
                            reason: reason.clone(),
                        });
                    }
                    concurrent_call_lease.release_all();
                    return Ok(RouteResult::Abort(reject_config.code.into(), reason));
                } else {
                    if let Some(trace) = &mut trace {
                        trace.abort = Some(RouteAbortTrace {
                            code: rsipstack::sip::StatusCode::Forbidden.into(),
                            reason: None,
                        });
                    }
                    concurrent_call_lease.release_all();
                    return Ok(RouteResult::Abort(
                        rsipstack::sip::StatusCode::Forbidden,
                        None,
                    ));
                }
            }
            ActionType::Busy => {
                if let Some(trace) = &mut trace {
                    trace.abort = Some(RouteAbortTrace {
                        code: rsipstack::sip::StatusCode::BusyHere.into(),
                        reason: None,
                    });
                }
                concurrent_call_lease.release_all();
                return Ok(RouteResult::Abort(
                    rsipstack::sip::StatusCode::BusyHere,
                    None,
                ));
            }
            ActionType::Forward => {
                if let Some(dest_config) = &rule.action.dest
                    && mode == MatchMode::Execute
                {
                    let selected_trunk = select_trunk(
                        dest_config,
                        &rule.action.select,
                        &rule.action.hash_key,
                        &option,
                        routing_state.clone(),
                        trunks,
                    )?;

                    if let Some(trace) = &mut trace {
                        trace.selected_trunk = Some(selected_trunk.clone());
                    }

                    if let Some(trunk_config) = trunks
                        .as_ref()
                        .and_then(|trunks| trunks.get(&selected_trunk))
                    {
                        // ── Destination (outbound) trunk CPS / concurrent check ──
                        // Enforce the selected outbound trunk's `max_cps` /
                        // `max_concurrent` before any further processing. On
                        // reject, release everything acquired so far (source
                        // trunk slot, policy holds).
                        if let Some(limiter) = &trunk_config.cps_limiter {
                            if let Err(reason) = limiter.try_acquire() {
                                let status_code = 503;
                                let code = rsipstack::sip::StatusCode::from(status_code);
                                let phrase = reason.to_string();
                                info!(
                                    trunk = %selected_trunk,
                                    reason = %phrase,
                                    "Destination trunk CPS limit exceeded, rejecting call"
                                );
                                if let Some(trace) = &mut trace {
                                    trace.abort = Some(RouteAbortTrace {
                                        code: status_code,
                                        reason: Some(phrase.clone()),
                                    });
                                }
                                release_holds(&routing_state, &mut concurrency_holds).await;
                                concurrent_call_lease.release_all();
                                return Ok(RouteResult::Abort(code, Some(phrase)));
                            }
                        }

                        if let Some(limiter) = &trunk_config.concurrent_call_limiter {
                            match limiter.try_acquire() {
                                Ok(permit) => concurrent_call_lease.push(permit),
                                Err(reason) => {
                                    let status_code = 503;
                                    let code = rsipstack::sip::StatusCode::from(status_code);
                                    let phrase = reason.to_string();
                                    info!(
                                        trunk = %selected_trunk,
                                        reason = %phrase,
                                        "Destination trunk concurrent-call limit exceeded, rejecting call"
                                    );
                                    if let Some(trace) = &mut trace {
                                        trace.abort = Some(RouteAbortTrace {
                                            code: status_code,
                                            reason: Some(phrase.clone()),
                                        });
                                    }
                                    release_holds(&routing_state, &mut concurrency_holds).await;
                                    concurrent_call_lease.release_all();
                                    return Ok(RouteResult::Abort(code, Some(phrase)));
                                }
                            }
                        }

                        // Check Trunk Policy
                        if let Some(policy) = &trunk_config.policy
                            && let Some(guard) = &routing_state.policy_guard
                        {
                            let current_caller = option.caller.user().unwrap_or_default();
                            let current_callee = option.callee.user().unwrap_or_default();

                            let outcome = guard
                                .check_policy(
                                    &format!("trunk:{}", selected_trunk),
                                    policy,
                                    current_caller,
                                    current_callee,
                                    origin_country,
                                )
                                .await?;
                            concurrency_holds.extend(outcome.concurrency_holds);
                            if let PolicyCheckStatus::Rejected(rejection) = outcome.status {
                                let reason = rejection.to_string();
                                info!(
                                    "Call rejected by trunk policy: {} reason: {}",
                                    selected_trunk, reason
                                );
                                if let Some(trace) = &mut trace {
                                    trace.abort = Some(RouteAbortTrace {
                                        code: rsipstack::sip::StatusCode::Forbidden.into(),
                                        reason: Some(reason.clone()),
                                    });
                                }
                                // Trunk policy rejected AFTER rule policy may
                                // have acquired a slot: release everything.
                                release_holds(&routing_state, &mut concurrency_holds).await;
                                concurrent_call_lease.release_all();
                                return Ok(RouteResult::Abort(
                                    rsipstack::sip::StatusCode::Forbidden,
                                    Some(reason),
                                ));
                            }
                        }

                        stamp_trunk(&mut option, &mut hints, &selected_trunk, trunk_config)?;
                        info!(
                            "Selected trunk: {} for destination: {}",
                            selected_trunk, trunk_config.dest
                        );
                    } else {
                        info!("Trunk '{}' not found in configuration", selected_trunk);
                    }
                }
                if !rule.codecs.is_empty() {
                    hints
                        .get_or_insert_with(DialplanHints::default)
                        .allow_codecs = Some(rule.codecs.clone());
                }
                // A caller rewrite (from.user / from.host) yields the URI the
                // dial should present; transfer legs re-dial through the
                // matched route and must keep it instead of the original.
                if (rewrites.contains_key("from.user") || rewrites.contains_key("from.host"))
                    && let Some(hints) = hints.as_mut()
                {
                    hints.rewritten_caller = Some(option.caller.clone());
                }
                attach_holds(&mut hints, std::mem::take(&mut concurrency_holds));
                attach_concurrent_call_lease(
                    &mut hints,
                    std::mem::take(&mut concurrent_call_lease),
                );
                return Ok(RouteResult::Forward(vec![crate::config::RouteTarget::new(option, hints)]));
            }
            ActionType::Queue => {
                let queue_ref = rule
                    .action
                    .queue
                    .as_ref()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| anyhow!("queue action requires a 'queue' reference"))?;

                let lookup = resource_lookup.ok_or_else(|| {
                    anyhow!(
                        "queue action cannot resolve '{}' without resource lookup",
                        queue_ref
                    )
                })?;

                // Try to resolve as ID if it looks like one (e.g. "123")
                // Or if it is prefixed with "queue:" which is stripped before calling this?
                // Actually, `rule.action.queue` comes from the route rule config.
                // If it's a file path, `load_queue` handles it.
                // If it's an ID, we need to handle it.

                // If the reference is just digits, treat it as a DB ID reference "db-<id>"
                let lookup_ref = if queue_ref.chars().all(|c| c.is_ascii_digit()) {
                    format!("db-{}", queue_ref)
                } else {
                    queue_ref.clone()
                };

                let queue_cfg = lookup
                    .load_queue(lookup_ref.as_str())
                    .await?
                    .ok_or_else(|| anyhow!("queue '{}' not found", queue_ref))?;
                let mut queue_plan = queue_cfg.to_queue_plan()?;
                if queue_plan.label.is_none() {
                    queue_plan.label = Some(queue_ref.clone());
                }
                // The queue file keeps `name` at the top level (outside the
                // `[queue]` section), so `QueueConfig.name` is empty and the
                // plan's queue_name would be lost. Fill it from the route ref
                // so downstream consumers (CC queue-location enricher → UUI
                // short codes) see the real queue id.
                if queue_plan.queue_name.is_empty() {
                    queue_plan.queue_name = queue_ref.clone();
                }
                let needs_trunk = queue_plan.dial_strategy.is_none();
                if needs_trunk {
                    let dest_config = rule.action.dest.as_ref().ok_or_else(|| {
                        anyhow!("queue action requires 'dest' or inline queue targets")
                    })?;

                    if mode == MatchMode::Execute {
                        let selected_trunk = select_trunk(
                            dest_config,
                            &rule.action.select,
                            &rule.action.hash_key,
                            &option,
                            routing_state.clone(),
                            trunks,
                        )?;

                        if let Some(trace) = &mut trace {
                            trace.selected_trunk = Some(selected_trunk.clone());
                        }

                        if let Some(trunk_config) = trunks
                            .as_ref()
                            .and_then(|trunks| trunks.get(&selected_trunk))
                        {
                            // ── Destination trunk CPS / concurrent check (Queue path) ──
                            if let Some(limiter) = &trunk_config.cps_limiter {
                                if let Err(reason) = limiter.try_acquire() {
                                    let status_code = 503;
                                    let code = rsipstack::sip::StatusCode::from(status_code);
                                    let phrase = reason.to_string();
                                    info!(
                                        trunk = %selected_trunk,
                                        reason = %phrase,
                                        "Destination trunk CPS limit exceeded (queue path), rejecting call"
                                    );
                                    if let Some(trace) = &mut trace {
                                        trace.abort = Some(RouteAbortTrace {
                                            code: status_code,
                                            reason: Some(phrase.clone()),
                                        });
                                    }
                                    release_holds(&routing_state, &mut concurrency_holds).await;
                                    concurrent_call_lease.release_all();
                                    return Ok(RouteResult::Abort(code, Some(phrase)));
                                }
                            }

                            if let Some(limiter) = &trunk_config.concurrent_call_limiter {
                                match limiter.try_acquire() {
                                    Ok(permit) => concurrent_call_lease.push(permit),
                                    Err(reason) => {
                                        let status_code = 503;
                                        let code = rsipstack::sip::StatusCode::from(status_code);
                                        let phrase = reason.to_string();
                                        info!(
                                            trunk = %selected_trunk,
                                            reason = %phrase,
                                            "Destination trunk concurrent-call limit exceeded (queue path), rejecting call"
                                        );
                                        if let Some(trace) = &mut trace {
                                            trace.abort = Some(RouteAbortTrace {
                                                code: status_code,
                                                reason: Some(phrase.clone()),
                                            });
                                        }
                                        release_holds(&routing_state, &mut concurrency_holds).await;
                                        concurrent_call_lease.release_all();
                                        return Ok(RouteResult::Abort(code, Some(phrase)));
                                    }
                                }
                            }

                            // Check Trunk Policy
                            if let Some(policy) = &trunk_config.policy
                                && let Some(guard) = &routing_state.policy_guard
                            {
                                let current_caller = option.caller.user().unwrap_or_default();
                                let current_callee = option.callee.user().unwrap_or_default();

                                let outcome = guard
                                    .check_policy(
                                        &format!("trunk:{}", selected_trunk),
                                        policy,
                                        current_caller,
                                        current_callee,
                                        origin_country,
                                    )
                                    .await?;
                                concurrency_holds.extend(outcome.concurrency_holds);
                                if let PolicyCheckStatus::Rejected(rejection) = outcome.status {
                                    let reason = rejection.to_string();
                                    info!(
                                        "Call rejected by trunk policy: {} reason: {}",
                                        selected_trunk, reason
                                    );
                                    if let Some(trace) = &mut trace {
                                        trace.abort = Some(RouteAbortTrace {
                                            code: rsipstack::sip::StatusCode::Forbidden.into(),
                                            reason: Some(reason.clone()),
                                        });
                                    }
                                    release_holds(&routing_state, &mut concurrency_holds).await;
                                    concurrent_call_lease.release_all();
                                    return Ok(RouteResult::Abort(
                                        rsipstack::sip::StatusCode::Forbidden,
                                        Some(reason),
                                    ));
                                }
                            }
                            stamp_trunk(&mut option, &mut hints, &selected_trunk, trunk_config)?;
                        }
                    }
                }

                if !rule.codecs.is_empty() {
                    hints
                        .get_or_insert_with(DialplanHints::default)
                        .allow_codecs = Some(rule.codecs.clone());
                }
                attach_holds(&mut hints, std::mem::take(&mut concurrency_holds));
                attach_concurrent_call_lease(
                    &mut hints,
                    std::mem::take(&mut concurrent_call_lease),
                );
                return Ok(RouteResult::Queue {
                    option,
                    queue: queue_plan,
                    hints,
                });
            }
            ActionType::Application => {
                let app_name = rule
                    .action
                    .app
                    .as_ref()
                    .ok_or_else(|| anyhow!("application action requires 'app' field"))?;

                // Reuse `hints` (already seeded from the source trunk's media
                // hints — ringback, codecs, etc.) so application routes inherit
                // them just like forward/queue routes do. Previously a fresh
                // `app_hints = None` dropped the source trunk's ringback, so a
                // 5xx reject-with-tone (e.g. IVR config missing) played no cue.
                attach_holds(&mut hints, std::mem::take(&mut concurrency_holds));
                attach_concurrent_call_lease(
                    &mut hints,
                    std::mem::take(&mut concurrent_call_lease),
                );
                return Ok(RouteResult::Application {
                    option,
                    app_name: app_name.clone(),
                    app_params: rule.action.app_params.clone(),
                    auto_answer: rule.action.auto_answer,
                    hints,
                });
            }
        }
    }

    attach_holds(&mut source_hints, std::mem::take(&mut concurrency_holds));
    attach_concurrent_call_lease(
        &mut source_hints,
        std::mem::take(&mut concurrent_call_lease),
    );
    Ok(RouteResult::NotHandled(option, source_hints))
}

/// Release all accumulated concurrency holds against the routing state's
/// limiter. Used when a match aborts after acquiring slots.
async fn release_holds(
    routing_state: &Arc<RoutingState>,
    holds: &mut Vec<crate::call::policy::ConcurrencyHold>,
) {
    if holds.is_empty() {
        return;
    }
    if let Some(guard) = routing_state.policy_guard.as_ref() {
        let snapshot = std::mem::take(holds);
        let limiter = guard.limiter().clone();
        for hold in &snapshot {
            let _ = limiter
                .release_concurrency(&hold.policy_id, &hold.scope, &hold.scope_value)
                .await;
        }
    } else {
        holds.clear();
    }
}

/// Attach concurrency holds to dialplan hints so they flow into the session
/// and can be released on call teardown.
fn attach_holds(
    hints: &mut Option<DialplanHints>,
    holds: Vec<crate::call::policy::ConcurrencyHold>,
) {
    if holds.is_empty() {
        return;
    }
    hints
        .get_or_insert_with(DialplanHints::default)
        .concurrency_holds = holds;
}

/// Attach all concurrent-call permits to dialplan hints.
fn attach_concurrent_call_lease(hints: &mut Option<DialplanHints>, lease: ConcurrentCallLease) {
    if lease.is_empty() {
        return;
    }
    let h = hints.get_or_insert_with(DialplanHints::default);
    h.concurrent_call_lease = lease;
}

/// Context for rule matching to reduce function arguments
struct MatchContext<'a> {
    origin: &'a rsipstack::sip::Request,
    caller_user: &'a str,
    caller_host: &'a rsipstack::sip::Host,
    callee_user: &'a str,
    callee_host: &'a rsipstack::sip::Host,
    request_user: &'a str,
    request_host: &'a rsipstack::sip::Host,
}

/// Check if routing rule matches
fn matches_rule(rule: &crate::proxy::routing::RouteRule, ctx: &MatchContext) -> Result<bool> {
    let conditions = &rule.match_conditions;

    // Check from.user
    if let Some(pattern) = &conditions.from_user
        && !matches_pattern(pattern, ctx.caller_user)?
    {
        return Ok(false);
    }

    // Check from.host
    if let Some(pattern) = &conditions.from_host
        && !matches_pattern(pattern, &ctx.caller_host.to_string())?
    {
        return Ok(false);
    }

    // Check to.user
    if let Some(pattern) = &conditions.to_user
        && !matches_pattern(pattern, ctx.callee_user)?
    {
        return Ok(false);
    }

    // Check to.user_prefix: a literal prefix of the callee user — compared
    // as a string, never compiled as a regex (so `+86` is a prefix here,
    // where as a `to.user` pattern it would be a regex error).
    if let Some(prefix) = conditions.to_user_prefix.as_deref()
        && !prefix.is_empty()
        && !ctx.callee_user.starts_with(prefix)
    {
        return Ok(false);
    }

    // Check to.host
    if let Some(pattern) = &conditions.to_host
        && !matches_pattern(pattern, &ctx.callee_host.to_string())?
    {
        return Ok(false);
    }

    // Check request_uri.user
    if let Some(pattern) = &conditions.request_uri_user
        && !matches_pattern(pattern, ctx.request_user)?
    {
        return Ok(false);
    }

    // Check request_uri.host
    if let Some(pattern) = &conditions.request_uri_host
        && !matches_pattern(pattern, &ctx.request_host.to_string())?
    {
        return Ok(false);
    }

    // Check compatibility fields
    if let Some(pattern) = &conditions.caller {
        let caller_full = format!("{}@{}", ctx.caller_user, ctx.caller_host);
        if !matches_pattern(pattern, &caller_full)? {
            return Ok(false);
        }
    }

    if let Some(pattern) = &conditions.callee {
        let callee_full = format!("{}@{}", ctx.callee_user, ctx.callee_host);
        if !matches_pattern(pattern, &callee_full)? {
            return Ok(false);
        }
    }

    // Check headers
    for (header_key, pattern) in &conditions.headers {
        if let Some(header_name) = header_key.strip_prefix("header.") {
            // Remove "header." prefix
            if let Some(header_value) = get_header_value(ctx.origin, header_name) {
                if !matches_pattern(pattern, &header_value)? {
                    return Ok(false);
                }
            } else {
                return Ok(false); // header not exist
            }
        }
    }

    Ok(true)
}

/// Collect capture groups from matched conditions to support rewrite templates
fn collect_match_captures(
    rule: &crate::proxy::routing::RouteRule,
    ctx: &MatchContext,
) -> Result<HashMap<String, Vec<String>>> {
    let mut captures = HashMap::new();
    let conditions = &rule.match_conditions;

    collect_field_capture(
        &mut captures,
        "from.user",
        conditions.from_user.as_deref(),
        ctx.caller_user,
    )?;

    let caller_host = ctx.caller_host.to_string();
    collect_field_capture(
        &mut captures,
        "from.host",
        conditions.from_host.as_deref(),
        &caller_host,
    )?;

    collect_field_capture(
        &mut captures,
        "to.user",
        conditions.to_user.as_deref(),
        ctx.callee_user,
    )?;
    // A matched prefix exposes what follows it as capture group 1 (group 0
    // is the whole number, as with a regex): `to.user = "{1}"` strips the
    // prefix. A regex `to.user` on the same rule keeps its own groups.
    if let Some(prefix) = conditions.to_user_prefix.as_deref()
        && !prefix.is_empty()
        && let Some(rest) = ctx.callee_user.strip_prefix(prefix)
        && !captures.contains_key("to.user")
    {
        captures.insert(
            "to.user".to_string(),
            vec![ctx.callee_user.to_string(), rest.to_string()],
        );
    }

    let callee_host = ctx.callee_host.to_string();
    collect_field_capture(
        &mut captures,
        "to.host",
        conditions.to_host.as_deref(),
        &callee_host,
    )?;

    collect_field_capture(
        &mut captures,
        "request_uri.user",
        conditions.request_uri_user.as_deref(),
        ctx.request_user,
    )?;

    let request_host = ctx.request_host.to_string();
    collect_field_capture(
        &mut captures,
        "request_uri.host",
        conditions.request_uri_host.as_deref(),
        &request_host,
    )?;

    if let Some(pattern) = &conditions.caller {
        let caller_full = format!("{}@{}", ctx.caller_user, ctx.caller_host);
        collect_field_capture(
            &mut captures,
            "caller",
            Some(pattern.as_str()),
            &caller_full,
        )?;
    }

    if let Some(pattern) = &conditions.callee {
        let callee_full = format!("{}@{}", ctx.callee_user, ctx.callee_host);
        collect_field_capture(
            &mut captures,
            "callee",
            Some(pattern.as_str()),
            &callee_full,
        )?;
    }

    for (header_key, pattern) in &conditions.headers {
        if let Some(header_name) = header_key.strip_prefix("header.")
            && let Some(value) = get_header_value(ctx.origin, header_name)
        {
            collect_field_capture(&mut captures, header_key, Some(pattern.as_str()), &value)?;
        }
    }

    Ok(captures)
}

fn collect_field_capture(
    captures: &mut HashMap<String, Vec<String>>,
    key: &str,
    pattern: Option<&str>,
    value: &str,
) -> Result<()> {
    if let Some(pattern) = pattern
        && let Some(groups) = extract_regex_captures(pattern, value)?
    {
        captures.insert(key.to_string(), groups);
    }
    Ok(())
}

fn extract_regex_captures(pattern: &str, value: &str) -> Result<Option<Vec<String>>> {
    if pattern.is_empty() {
        return Ok(None);
    }

    let regex =
        Regex::new(pattern).map_err(|e| anyhow!("Invalid regex pattern '{}': {}", pattern, e))?;
    if let Some(captures) = regex.captures(value) {
        let mut groups = Vec::new();
        for index in 0..captures.len() {
            groups.push(
                captures
                    .get(index)
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default(),
            );
        }
        return Ok(Some(groups));
    }

    Ok(None)
}

/// Compiled-regex cache for `matches_pattern` — routing rules reuse the same
/// handful of patterns across every call, so compiling per match is waste.
static REGEX_CACHE: once_cell::sync::Lazy<dashmap::DashMap<String, regex::Regex>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);

/// Match pattern (supports regex)
pub(crate) fn matches_pattern(pattern: &str, value: &str) -> Result<bool> {
    // If pattern doesn't contain regex special characters, use exact match
    if !pattern.contains('^')
        && !pattern.contains('$')
        && !pattern.contains('*')
        && !pattern.contains('+')
        && !pattern.contains('?')
        && !pattern.contains('[')
        && !pattern.contains('(')
        && !pattern.contains('\\')
    {
        return Ok(pattern == value);
    }

    let regex = if let Some(regex) = REGEX_CACHE.get(pattern) {
        regex
    } else {
        let compiled = Regex::new(pattern)
            .map_err(|e| anyhow!("Invalid regex pattern '{}': {}", pattern, e))?;
        REGEX_CACHE
            .entry(pattern.to_string())
            .or_insert(compiled)
            .downgrade()
    };
    Ok(regex.is_match(value))
}

/// Get header value
fn get_header_value(request: &rsipstack::sip::Request, header_name: &str) -> Option<String> {
    for header in request.headers.iter() {
        match header {
            rsipstack::sip::Header::Other(name, value)
                if name.to_lowercase() == header_name.to_lowercase() =>
            {
                return Some(value.clone());
            }
            rsipstack::sip::Header::UserAgent(value)
                if header_name.to_lowercase() == "user-agent" =>
            {
                return Some(value.to_string());
            }
            rsipstack::sip::Header::Contact(contact) if header_name.to_lowercase() == "contact" => {
                return Some(contact.to_string());
            }
            // Add other standard header handling
            _ => continue,
        }
    }
    None
}

/// Apply rewrite rules
fn apply_rewrite_rules(
    option: &mut InviteOption,
    rewrite: &crate::proxy::routing::RewriteRules,
    origin: &rsipstack::sip::Request,
    captures: &HashMap<String, Vec<String>>,
) -> Result<HashMap<String, String>> {
    let mut rewrites = HashMap::new();

    // Rewrite caller
    if let Some(pattern) = &rewrite.from_user {
        let new_user = apply_rewrite_pattern_with_match(
            pattern,
            option.caller.user().unwrap_or_default(),
            captures.get("from.user"),
        )?;
        option.caller = update_uri_user(&option.caller, &new_user)?;
        rewrites.insert("from.user".to_string(), new_user);
    }

    if let Some(pattern) = &rewrite.from_host {
        let current_host = option.caller.host().to_string();
        let new_host =
            apply_rewrite_pattern_with_match(pattern, &current_host, captures.get("from.host"))?;
        option.caller = update_uri_host(&option.caller, &new_host)?;
        rewrites.insert("from.host".to_string(), new_host);
    }

    // Rewrite callee
    if let Some(pattern) = &rewrite.to_user {
        let new_user = apply_rewrite_pattern_with_match(
            pattern,
            option.callee.user().unwrap_or_default(),
            captures.get("to.user"),
        )?;
        option.callee = update_uri_user(&option.callee, &new_user)?;
        rewrites.insert("to.user".to_string(), new_user);
    }

    if let Some(pattern) = &rewrite.to_host {
        let current_host = option.callee.host().to_string();
        let new_host =
            apply_rewrite_pattern_with_match(pattern, &current_host, captures.get("to.host"))?;
        option.callee = update_uri_host(&option.callee, &new_host)?;
        rewrites.insert("to.host".to_string(), new_host);
    }

    // Add or modify headers
    for (header_key, pattern) in &rewrite.headers {
        if let Some(header_name) = header_key.strip_prefix("header.") {
            let new_value = apply_rewrite_pattern(pattern, "", origin)?;

            let new_header = rsipstack::sip::Header::Other(header_name.to_string(), new_value);

            if option.headers.is_none() {
                option.headers = Some(Vec::new());
            }
            option.headers.as_mut().unwrap().push(new_header);
        }
    }

    Ok(rewrites)
}

fn describe_rewrite_ops(rewrite: &crate::proxy::routing::RewriteRules) -> Vec<String> {
    let mut ops = Vec::new();

    let mut push = |label: &str, value: &Option<String>| {
        if value.as_ref().map(|v| !v.is_empty()).unwrap_or(false) {
            ops.push(label.to_string());
        }
    };

    push("from.user", &rewrite.from_user);
    push("from.host", &rewrite.from_host);
    push("to.user", &rewrite.to_user);
    push("to.host", &rewrite.to_host);
    push("to.port", &rewrite.to_port);
    push("request_uri.user", &rewrite.request_uri_user);
    push("request_uri.host", &rewrite.request_uri_host);
    push("request_uri.port", &rewrite.request_uri_port);

    // HashMap iteration order is randomized per process; sort so that
    // cluster consistency checks and UI display get a stable order.
    let mut header_keys: Vec<&String> = rewrite.headers.keys().collect();
    header_keys.sort();
    for header in header_keys {
        ops.push(header.to_string());
    }

    ops
}

/// Apply rewrite pattern (supports capture groups)
fn apply_rewrite_pattern_with_match(
    pattern: &str,
    original: &str,
    capture_groups: Option<&Vec<String>>,
) -> Result<String> {
    if !pattern.contains('{') {
        return Ok(pattern.to_string());
    }

    let mut result = String::new();
    let mut chars = pattern.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '{' {
            let mut index_buffer = String::new();
            let mut found_closing = false;

            while let Some(&next) = chars.peek() {
                chars.next();
                if next == '}' {
                    found_closing = true;
                    break;
                }
                index_buffer.push(next);
            }

            if !found_closing {
                return Err(anyhow!(
                    "Unclosed capture group placeholder in rewrite pattern '{}'",
                    pattern
                ));
            }

            if index_buffer.is_empty() {
                return Err(anyhow!(
                    "Empty capture group placeholder in rewrite pattern '{}'",
                    pattern
                ));
            }

            let index_value = index_buffer.parse::<usize>().map_err(|e| {
                anyhow!(
                    "Invalid capture group index '{}' in rewrite pattern '{}': {}",
                    index_buffer,
                    pattern,
                    e
                )
            })?;

            let replacement = capture_groups
                .and_then(|groups| groups.get(index_value).cloned())
                .or_else(|| {
                    if index_value == 0 {
                        Some(original.to_string())
                    } else {
                        extract_capture_group(original, index_value)
                    }
                })
                .unwrap_or_else(|| original.to_string());

            result.push_str(&replacement);
        } else {
            result.push(ch);
        }
    }

    Ok(result)
}

/// Extract capture group from common patterns
fn extract_capture_group(original: &str, group_num: usize) -> Option<String> {
    if group_num == 0 {
        return Some(original.to_string());
    }

    // Common regex patterns we support
    let patterns = [
        // (\d+) - any digits
        (r"^(\d+)$", vec![0]), // Group 1 is the entire string if all digits
        // prefix(\d+)suffix
        (r"^[^\d]*(\d+)[^\d]*$", vec![]), // Will be computed dynamically
    ];

    for (pattern_str, positions) in &patterns {
        if let Ok(regex) = Regex::new(pattern_str)
            && let Some(captures) = regex.captures(original)
        {
            if group_num <= captures.len()
                && group_num > 0
                && let Some(capture) = captures.get(group_num)
            {
                return Some(capture.as_str().to_string());
            }
            // Fallback for simple position-based extraction
            if !positions.is_empty() && group_num == 1 {
                let start_pos = positions[0];
                if original.len() > start_pos {
                    // Extract digits from this position onward
                    let substr = &original[start_pos..];
                    let digits: String =
                        substr.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if !digits.is_empty() {
                        return Some(digits);
                    }
                }
            }
        }
    }

    None
}

/// Apply rewrite pattern
fn apply_rewrite_pattern(
    pattern: &str,
    original: &str,
    _origin: &rsipstack::sip::Request,
) -> Result<String> {
    // Support simple replacement patterns like "96123{1}" where {1} is capture group
    if pattern.contains('{') && pattern.contains('}') {
        // This is a pattern with capture groups, need to extract from original value
        // Simplified implementation: assume pattern is "prefix{1}suffix" format
        let start = pattern.find('{').unwrap();
        let end = pattern.find('}').unwrap();
        let prefix = &pattern[..start];
        let suffix = &pattern[end + 1..];
        let _group_num: usize = pattern[start + 1..end].parse().unwrap_or(1);

        // Should use previously matched capture groups here, simplified implementation returns original value
        Ok(format!("{}{}{}", prefix, original, suffix))
    } else {
        // Direct replacement
        Ok(pattern.to_string())
    }
}

/// Update URI user part
fn update_uri_user(uri: &rsipstack::sip::Uri, new_user: &str) -> Result<rsipstack::sip::Uri> {
    let mut new_uri = uri.clone();
    new_uri.auth = Some(rsipstack::sip::Auth {
        user: new_user.to_string(),
        password: uri.auth.as_ref().and_then(|a| a.password.clone()),
    });
    Ok(new_uri)
}

/// Update URI host part
fn update_uri_host(uri: &rsipstack::sip::Uri, new_host: &str) -> Result<rsipstack::sip::Uri> {
    let mut new_uri = uri.clone();
    new_uri.host_with_port = new_host
        .try_into()
        .map_err(|e| anyhow!("Invalid host '{}': {:?}", new_host, e))?;
    Ok(new_uri)
}

/// Select trunk
fn select_trunk(
    dest_config: &crate::proxy::routing::DestConfig,
    select_method: &str,
    hash_key: &Option<String>,
    option: &InviteOption,
    routing_state: Arc<RoutingState>,
    trunks_config: Option<&std::collections::HashMap<String, crate::proxy::routing::TrunkConfig>>,
) -> Result<String> {
    let trunks = match dest_config {
        crate::proxy::routing::DestConfig::Single(trunk) => vec![trunk.clone()],
        crate::proxy::routing::DestConfig::Multiple(trunk_list) => trunk_list.clone(),
    };

    if trunks.is_empty() {
        return Err(anyhow!("No trunks configured"));
    }

    if trunks.len() == 1 {
        return Ok(trunks[0].clone());
    }

    match select_method {
        "random" => {
            use rand::RngExt;
            let index = rand::rng().random_range(0..trunks.len());
            Ok(trunks[index].clone())
        }
        "hash" => {
            let hash_value = if let Some(key) = hash_key {
                match key.as_str() {
                    "from.user" => option.caller.user().unwrap_or_default().to_string(),
                    "to.user" => option.callee.user().unwrap_or_default().to_string(),
                    "call-id" => "default".to_string(), // Simplified implementation
                    _ => key.clone(),
                }
            } else {
                option.caller.to_string()
            };

            let mut hasher = DefaultHasher::new();
            hash_value.hash(&mut hasher);
            let index = (hasher.finish() as usize) % trunks.len();
            Ok(trunks[index].clone())
        }
        "rr" => {
            // Real round-robin implementation with state
            let destination_key = format!("{:?}", dest_config);
            let index = routing_state.next_round_robin_index(&destination_key, trunks.len());
            Ok(trunks[index].clone())
        }
        "weighted" => {
            // Weighted random selection based on trunk weights
            select_trunk_weighted(&trunks, trunks_config)
        }
        _ => {
            // Default to round-robin for unknown selection methods
            let destination_key = format!("{:?}", dest_config);
            let index = routing_state.next_round_robin_index(&destination_key, trunks.len());
            Ok(trunks[index].clone())
        }
    }
}

/// Weighted random trunk selection
/// Uses trunk weight configuration (default: 100 if not specified)
fn select_trunk_weighted(
    trunks: &[String],
    trunks_config: Option<&std::collections::HashMap<String, crate::proxy::routing::TrunkConfig>>,
) -> Result<String> {
    use rand::RngExt;

    if trunks.is_empty() {
        return Err(anyhow!("No trunks for weighted selection"));
    }

    if trunks.len() == 1 {
        return Ok(trunks[0].clone());
    }

    // Collect weights for each trunk
    let mut weights: Vec<u32> = Vec::with_capacity(trunks.len());
    let mut total_weight: u32 = 0;

    for trunk_name in trunks {
        let weight = trunks_config
            .and_then(|configs| configs.get(trunk_name))
            .and_then(|config| config.weight)
            .unwrap_or(100); // Default weight: 100

        weights.push(weight);
        total_weight = total_weight.saturating_add(weight);
    }

    if total_weight == 0 {
        // Fall back to uniform random if all weights are 0
        let index = rand::rng().random_range(0..trunks.len());
        return Ok(trunks[index].clone());
    }

    // Generate random value between 0 and total_weight
    let mut rng = rand::rng();
    let random_val = rng.random_range(0..total_weight);

    // Find the trunk corresponding to the random value
    let mut cumulative_weight: u32 = 0;
    for (idx, weight) in weights.iter().enumerate() {
        cumulative_weight = cumulative_weight.saturating_add(*weight);
        if random_val < cumulative_weight {
            return Ok(trunks[idx].clone());
        }
    }

    // Fallback to last trunk (shouldn't reach here)
    Ok(trunks[trunks.len() - 1].clone())
}

/// Dial through `trunk`: its next hop, credentials and rewrites on the
/// INVITE, plus its media hints, ring time and CDR attribution. Every path
/// that routes a call to a trunk (static rules, HTTP router targets) stamps
/// it here so they treat the trunk the same way.
pub fn stamp_trunk(
    option: &mut InviteOption,
    hints: &mut Option<DialplanHints>,
    trunk_name: &str,
    trunk: &TrunkConfig,
) -> Result<()> {
    apply_trunk_config(option, trunk)?;
    merge_trunk_media_hints(hints, trunk);
    attach_outbound_trunk_metadata(hints, trunk_name, trunk, option.destination.as_ref());
    Ok(())
}

fn attach_outbound_trunk_metadata(
    hints: &mut Option<DialplanHints>,
    trunk_name: &str,
    trunk: &TrunkConfig,
    destination: Option<&SipAddr>,
) {
    let hints = hints.get_or_insert_with(DialplanHints::default);
    hints.extensions.insert(crate::call::OutboundTrunkContext {
        id: trunk.id,
        name: trunk_name.to_string(),
        dest: destination.map(|address| address.addr.to_string()),
        tenant_id: None,
    });
}

/// Apply trunk configuration
pub fn apply_trunk_config(option: &mut InviteOption, trunk: &TrunkConfig) -> Result<()> {
    let dest_uri = super::parse_trunk_uri(&trunk.dest)
        .map_err(|e| anyhow!("Invalid trunk destination '{}': {e}", trunk.dest))?;

    let transport = trunk
        .transport
        .as_deref()
        .and_then(super::resolve_transport_from_str);

    // Send through the outbound proxy when one is configured; `dest` stays
    // the Request-URI/From/To host via `rewrite_hostport` below.
    let next_hop = match trunk
        .outbound_proxy
        .as_deref()
        .map(str::trim)
        .filter(|proxy| !proxy.is_empty())
    {
        Some(proxy) => super::parse_trunk_uri(proxy)
            .map_err(|e| anyhow!("Invalid trunk outbound proxy '{}': {}", proxy, e))?,
        None => dest_uri.clone(),
    };
    option.destination = Some(SipAddr {
        r#type: transport,
        addr: next_hop.host_with_port,
    });

    // Preserve the legacy asserted identity from before trunk host rewriting.
    let original_caller = option.caller.clone();

    if trunk.rewrite_hostport {
        option.callee.host_with_port = dest_uri.host_with_port.clone();
        option.caller.host_with_port = dest_uri.host_with_port.clone();
    }

    // Set authentication info
    if let (Some(username), Some(password)) = (&trunk.username, &trunk.password) {
        option.credential = Some(Credential {
            username: username.clone(),
            auth_username: trunk.auth_username.clone(),
            password: password.clone(),
            realm: dest_uri.host().to_string().into(),
        });
    }

    if trunk.send_p_asserted_identity.unwrap_or(false) {
        option.headers.get_or_insert_with(Vec::new).push(rsipstack::sip::Header::Other(
            "P-Asserted-Identity".to_string(),
            format!("<{}>", original_caller),
        ));
    }

    Ok(())
}

pub fn merge_trunk_media_hints(hints: &mut Option<DialplanHints>, trunk: &TrunkConfig) {
    if trunk.codec.is_empty()
        && trunk.media_mode.is_none()
        && trunk.video_policy.is_none()
        && trunk.recording.is_none()
        && trunk.ringback.is_none()
        && trunk.max_ring_time.is_none()
        && trunk.max_call_duration.is_none()
        && trunk.external_ip.is_none()
        && trunk.bind_ip.is_none()
        && trunk.ice_lite.is_none()
        && trunk.passthrough_custom_sdp_attrs.is_none()
        && trunk.profile.is_none()
        && trunk.diversion_headers.is_none()
        && trunk.history_info.is_none()
        && trunk.support_prack.is_none()
        && trunk.t38_relay.is_none()
    {
        return;
    }

    let hints = hints.get_or_insert_with(DialplanHints::default);
    if trunk.profile.is_some() {
        hints.network_profile_id = trunk.profile.clone();
    }
    if let Some(v) = trunk.support_prack {
        hints.support_prack = Some(v);
    }
    if let Some(v) = trunk.t38_relay {
        hints.t38_relay = Some(v);
    }
    if trunk.diversion_headers.is_some() || trunk.history_info.is_some() {
        let policy = hints
            .diversion_policy
            .get_or_insert_with(crate::proxy::routing::DiversionPolicy::default);
        if let Some(v) = trunk.diversion_headers {
            policy.diversion_headers = v;
        }
        if let Some(v) = trunk.history_info {
            policy.history_info = v;
        }
    }
    if !trunk.codec.is_empty() {
        hints.allow_codecs = Some(trunk.codec.clone());
    }
    if let Some(media_mode) = trunk.media_mode.clone() {
        hints.media_mode = Some(trunk_media_mode_to_proxy_mode(media_mode));
    }
    if let Some(video_policy) = trunk.video_policy.clone() {
        hints.video_policy = Some(video_policy);
    }
    if let Some(t38_relay) = trunk.t38_relay {
        hints.t38_relay = Some(t38_relay);
    }
    if let Some(recording) = trunk.recording.clone() {
        hints.recording = Some(recording);
    }
    if let Some(ringback) = &trunk.ringback {
        hints.ringback = Some(ringback.clone());
    }
    if let Some(secs) = trunk.max_call_duration.filter(|secs| *secs > 0) {
        // Source and destination trunks both merge here: the shorter wins.
        let limit = std::time::Duration::from_secs(secs as u64);
        hints.max_duration = Some(hints.max_duration.map_or(limit, |cur| cur.min(limit)));
    }
    if let Some(max_ring_time) = trunk.max_ring_time {
        hints.max_ring_time =
            (max_ring_time > 0).then(|| std::time::Duration::from_secs(max_ring_time as u64));
    }
    if let Some(external_ip) = trunk.external_ip.clone() {
        hints.external_ip = Some(external_ip);
    }
    if let Some(bind_ip) = trunk.bind_ip.clone() {
        hints.bind_ip = Some(bind_ip);
    }
    if let Some(ice_lite) = trunk.ice_lite {
        hints.ice_lite = Some(ice_lite);
    }
    // Custom SDP attribute pass-through: source and destination trunks both
    // merge here, so the semantics are AND — a single disabled trunk strips
    // custom attributes for the whole call. `None` means "default" (enabled).
    if let Some(passthrough) = trunk.passthrough_custom_sdp_attrs {
        hints.passthrough_custom_sdp_attrs =
            Some(hints.passthrough_custom_sdp_attrs.unwrap_or(true) && passthrough);
    }
}

fn trunk_media_mode_to_proxy_mode(mode: MediaMode) -> MediaProxyMode {
    match mode {
        MediaMode::None => MediaProxyMode::None,
        MediaMode::Bypass => MediaProxyMode::Bypass,
        MediaMode::Auto => MediaProxyMode::Auto,
        MediaMode::ForceTranscode => MediaProxyMode::All,
    }
}

#[cfg(test)]
mod ice_lite_hint_tests {
    use super::*;

    fn trunk_with(ice_lite: Option<bool>) -> TrunkConfig {
        TrunkConfig {
            dest: "sip:carrier.example.com".to_string(),
            ice_lite,
            ..Default::default()
        }
    }

    /// A per-trunk `ice_lite` override must ride the routing hints so the
    /// session applies it to `dialplan.media.ice_lite`.
    #[test]
    fn trunk_ice_lite_true_propagates_to_hints() {
        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &trunk_with(Some(true)));
        assert_eq!(hints.as_ref().and_then(|h| h.ice_lite), Some(true));
    }

    #[test]
    fn trunk_ice_lite_false_propagates_to_hints() {
        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &trunk_with(Some(false)));
        assert_eq!(hints.as_ref().and_then(|h| h.ice_lite), Some(false));
    }

    /// Source and destination trunks both merge their limit; the shorter
    /// one is the call's, and 0 means no limit.
    #[test]
    fn trunk_max_call_duration_keeps_the_shorter_limit() {
        let trunk = |secs| TrunkConfig {
            max_call_duration: Some(secs),
            ..trunk_with(None)
        };
        let max_duration =
            |hints: &Option<DialplanHints>| hints.as_ref().and_then(|h| h.max_duration);
        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &trunk(600));
        assert_eq!(
            max_duration(&hints),
            Some(std::time::Duration::from_secs(600))
        );
        merge_trunk_media_hints(&mut hints, &trunk(60));
        merge_trunk_media_hints(&mut hints, &trunk(0));
        merge_trunk_media_hints(&mut hints, &trunk(120));
        assert_eq!(
            max_duration(&hints),
            Some(std::time::Duration::from_secs(60))
        );
    }

    /// Absent per-trunk flag: no hint is produced, so the global default and
    /// the per-extension detection stay in effect.
    #[test]
    fn trunk_without_ice_lite_leaves_hints_untouched() {
        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &trunk_with(None));
        assert!(
            hints.is_none(),
            "no other media fields set: hints stay None"
        );
    }

    fn trunk_with_diversion(diversion: Option<bool>, history: Option<bool>) -> TrunkConfig {
        TrunkConfig {
            dest: "sip:carrier.example.com".to_string(),
            diversion_headers: diversion,
            history_info: history,
            ..Default::default()
        }
    }

    #[test]
    fn trunk_diversion_flags_propagate_to_hints() {
        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &trunk_with_diversion(Some(true), Some(true)));
        let policy = hints
            .as_ref()
            .and_then(|h| h.diversion_policy)
            .expect("policy");
        assert!(policy.diversion_headers);
        assert!(policy.history_info);
    }

    #[test]
    fn trunk_history_info_only_propagates() {
        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &trunk_with_diversion(None, Some(true)));
        let policy = hints
            .as_ref()
            .and_then(|h| h.diversion_policy)
            .expect("policy");
        assert!(!policy.diversion_headers);
        assert!(policy.history_info);
    }

    #[test]
    fn trunk_without_diversion_flags_leaves_hints_untouched() {
        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &trunk_with_diversion(None, None));
        assert!(
            hints.is_none(),
            "no other media fields set: hints stay None"
        );
    }

    #[test]
    fn diversion_policy_resolve_prefers_trunk_override() {
        let policy = crate::proxy::routing::DiversionPolicy::resolve(
            true,
            false,
            Some(crate::proxy::routing::DiversionPolicy {
                diversion_headers: false,
                history_info: true,
            }),
        );
        assert!(!policy.diversion_headers);
        assert!(policy.history_info);

        let fallback = crate::proxy::routing::DiversionPolicy::resolve(true, false, None);
        assert!(fallback.diversion_headers);
        assert!(!fallback.history_info);
    }

    /// Destination trunk merges after the source trunk, so an explicit
    /// destination override wins; an absent destination value preserves the
    /// source trunk's override.
    #[test]
    fn destination_trunk_overrides_source_trunk_ice_lite() {
        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &trunk_with(Some(true)));
        merge_trunk_media_hints(&mut hints, &trunk_with(Some(false)));
        assert_eq!(hints.as_ref().and_then(|h| h.ice_lite), Some(false));

        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &trunk_with(Some(true)));
        merge_trunk_media_hints(&mut hints, &trunk_with(None));
        assert_eq!(hints.as_ref().and_then(|h| h.ice_lite), Some(true));
    }
}

#[cfg(test)]
mod apply_trunk_config_tests {
    use super::*;

    fn option() -> InviteOption {
        InviteOption {
            caller: "sip:alice@pbx.local".try_into().unwrap(),
            callee: "sip:+15550100@pbx.local".try_into().unwrap(),
            ..Default::default()
        }
    }

    #[test]
    fn separate_digest_identity_does_not_replace_invite_caller() {
        let trunk: TrunkConfig = toml::from_str(r#"
            dest = "sip:ims.test"
            username = "+12025550123"
            auth_username = "12025550123@ims.test"
            password = "test-password"
        "#).unwrap();
        let mut option = option();
        apply_trunk_config(&mut option, &trunk).unwrap();
        assert_eq!(option.caller.user(), Some("alice"));
        let credential = option.credential.unwrap();
        assert_eq!(credential.username, "+12025550123");
        assert_eq!(credential.digest_username(), "12025550123@ims.test");
    }

    #[test]
    fn sends_to_outbound_proxy_but_keeps_dest_in_uris() {
        let trunk = TrunkConfig {
            dest: "sip:registrar.carrier.example".to_string(),
            outbound_proxy: Some("sbc.carrier.example:5070".to_string()),
            transport: Some("tcp".to_string()),
            ..Default::default()
        };
        let mut option = option();
        let mut hints = None;
        stamp_trunk(&mut option, &mut hints, "carrier", &trunk).unwrap();

        let destination = option.destination.unwrap();
        assert_eq!(destination.addr.to_string(), "sbc.carrier.example:5070");
        assert_eq!(destination.r#type, Some(rsipstack::sip::Transport::Tcp));
        let hints = hints.unwrap();
        let trunk = hints
            .extensions
            .get::<crate::call::OutboundTrunkContext>()
            .unwrap();
        assert_eq!(trunk.dest.as_deref(), Some("sbc.carrier.example:5070"));
        assert_eq!(option.callee.to_string(), "sip:+15550100@registrar.carrier.example");
        assert_eq!(option.caller.to_string(), "sip:alice@registrar.carrier.example");
    }

    #[test]
    fn sends_to_bare_hostname_and_port_without_outbound_proxy() {
        let trunk = TrunkConfig {
            dest: "registrar.carrier.example:5080".to_string(),
            outbound_proxy: Some("  ".to_string()),
            ..Default::default()
        };
        let mut option = option();
        apply_trunk_config(&mut option, &trunk).unwrap();
        assert_eq!(
            option.destination.unwrap().addr.to_string(),
            "registrar.carrier.example:5080"
        );
        assert_eq!(
            option.callee.to_string(),
            "sip:+15550100@registrar.carrier.example:5080"
        );
    }

    #[test]
    fn support_prack_defaults_off_and_propagates_through_hints_and_dial_attempt() {
        let default_trunk = TrunkConfig {
            dest: "sip:carrier.example".to_string(),
            ..Default::default()
        };
        let mut opt = option();
        let mut hints = None;
        stamp_trunk(&mut opt, &mut hints, "default", &default_trunk).unwrap();
        assert_eq!(hints.as_ref().and_then(|h| h.support_prack), None);

        let enabled_trunk: TrunkConfig = toml::from_str(r#"
            dest = "sip:ims.example"
            support_prack = true
        "#).unwrap();
        let mut opt = option();
        let mut hints = None;
        stamp_trunk(&mut opt, &mut hints, "ims", &enabled_trunk).unwrap();
        assert_eq!(hints.as_ref().and_then(|h| h.support_prack), Some(true));

        // Wholesale-style path: `merge_trunk_media_hints` populates `DialplanHints`.
        let mut wholesale_hints = None;
        merge_trunk_media_hints(&mut wholesale_hints, &enabled_trunk);
        let attempt = crate::call::DialAttempt::from(crate::config::RouteTarget::new(
            option(),
            wholesale_hints,
        ));
        assert_eq!(attempt.hints.as_ref().and_then(|h| h.support_prack), Some(true));

        // Explicit trunk disable (`support_prack = false`) must stay
        // `Some(false)` so it overrides a global `proxy.support_prack = true`.
        let disabled_trunk: TrunkConfig = toml::from_str(r#"
            dest = "sip:legacy.example"
            support_prack = false
        "#).unwrap();
        let mut opt = option();
        let mut hints = None;
        stamp_trunk(&mut opt, &mut hints, "legacy", &disabled_trunk).unwrap();
        assert_eq!(hints.as_ref().and_then(|h| h.support_prack), Some(false));
        let attempt = crate::call::DialAttempt::from(crate::config::RouteTarget::new(
            option(),
            hints,
        ));
        assert_eq!(attempt.hints.as_ref().and_then(|h| h.support_prack), Some(false));
    }
}

#[cfg(test)]
mod rewrite_ops_tests {
    use super::*;
    use crate::proxy::routing::RewriteRules;

    /// Header rewrite ops must come out in a deterministic order: the trace
    /// feeds cluster consistency checks that compare the lists verbatim, and
    /// HashMap iteration order varies between processes.
    #[test]
    fn describe_rewrite_ops_sorts_header_keys() {
        let rewrite = RewriteRules {
            from_user: Some("1001".to_string()),
            headers: [
                ("header.x-entry-node-id", "3420000"),
                ("header.x-business-type", "34"),
                ("header.tenantid", "didi"),
                ("header.x-customer-type", "2"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
            ..Default::default()
        };

        let ops = describe_rewrite_ops(&rewrite);
        assert_eq!(
            ops,
            vec![
                "from.user",
                "header.tenantid",
                "header.x-business-type",
                "header.x-customer-type",
                "header.x-entry-node-id",
            ]
        );
    }
}

#[cfg(test)]
mod prefix_match_tests {
    use super::*;
    use crate::proxy::routing::{MatchConditions, RouteRule, RewriteRules, sort_routes_for_match};

    /// A stand-in for the request a rule is matched against.
    struct Call {
        request: rsipstack::sip::Request,
        host: rsipstack::sip::Host,
    }

    impl Call {
        fn new() -> Self {
            let uri: rsipstack::sip::Uri = "sip:0@pbx.example".parse().expect("uri");
            Self {
                request: rsipstack::sip::Request {
                    method: rsipstack::sip::Method::Invite,
                    uri,
                    version: rsipstack::sip::Version::V2,
                    headers: Vec::<rsipstack::sip::Header>::new().into(),
                    body: Vec::new(),
                },
                host: "pbx.example".parse().expect("host"),
            }
        }

        fn context<'a>(&'a self, callee: &'a str) -> MatchContext<'a> {
            MatchContext {
                origin: &self.request,
                caller_user: "1001",
                caller_host: &self.host,
                callee_user: callee,
                callee_host: &self.host,
                request_user: callee,
                request_host: &self.host,
            }
        }
    }

    fn rule(name: &str, priority: i32, conditions: MatchConditions) -> RouteRule {
        RouteRule {
            name: name.into(),
            priority,
            match_conditions: conditions,
            ..Default::default()
        }
    }

    /// The rule the engine would use for `callee`: the first in match order
    /// that matches, exactly as `match_invite` walks the list.
    fn first_match(routes: &mut [RouteRule], callee: &str) -> Option<String> {
        sort_routes_for_match(routes);
        let call = Call::new();
        let ctx = call.context(callee);
        routes
            .iter()
            .find(|rule| matches_rule(rule, &ctx).expect("rule evaluates"))
            .map(|rule| rule.name.clone())
    }

    fn prefix(prefix: &str) -> MatchConditions {
        MatchConditions {
            to_user_prefix: Some(prefix.into()),
            ..Default::default()
        }
    }

    #[test]
    fn the_longest_prefix_decides_and_a_shorter_one_catches_the_rest() {
        // Written shortest-first: the engine's order decides, not this one.
        let mut routes = vec![
            rule("13", 100, prefix("13")),
            rule("138", 100, prefix("138")),
            rule("1380", 100, prefix("1380")),
            rule("139", 100, prefix("139")),
        ];
        assert_eq!(first_match(&mut routes, "13801234567").as_deref(), Some("1380"));
        assert_eq!(first_match(&mut routes, "13812345678").as_deref(), Some("138"));
        assert_eq!(first_match(&mut routes, "13900000000").as_deref(), Some("139"));
        assert_eq!(first_match(&mut routes, "13000000000").as_deref(), Some("13"));
        assert_eq!(first_match(&mut routes, "14000000000"), None, "no prefix, no rule");
    }

    #[test]
    fn an_explicit_priority_overrides_the_longer_prefix() {
        let mut routes = vec![
            rule("1380", 100, prefix("1380")),
            rule("138", 200, prefix("138")),
        ];
        assert_eq!(first_match(&mut routes, "13801234567").as_deref(), Some("138"));
    }

    #[test]
    fn a_prefix_is_a_literal_not_a_regex() {
        let call = Call::new();
        let plus = rule("intl", 100, prefix("+86"));
        assert!(matches_rule(&plus, &call.context("+8613800000000")).unwrap());
        assert!(!matches_rule(&plus, &call.context("8613800000000")).unwrap());

        // The same value as a `to.user` pattern is a regex — and a broken one.
        let as_pattern = rule(
            "intl",
            100,
            MatchConditions {
                to_user: Some("+86".into()),
                ..Default::default()
            },
        );
        assert!(matches_rule(&as_pattern, &call.context("+8613800000000")).is_err());
    }

    #[test]
    fn an_empty_prefix_is_no_condition() {
        let any = rule("any", 100, prefix(""));
        let call = Call::new();
        assert!(matches_rule(&any, &call.context("anything")).unwrap());
        assert!(matches_rule(&any, &call.context("")).unwrap());
    }

    #[test]
    fn the_remainder_is_capture_group_1_so_a_rewrite_can_strip_the_prefix() {
        let outside = rule("outside", 100, prefix("0"));
        let call = Call::new();
        let ctx = call.context("013801234567");
        assert!(matches_rule(&outside, &ctx).unwrap());
        let captures = collect_match_captures(&outside, &ctx).unwrap();
        assert_eq!(
            captures
                .get("to.user")
                .map(|groups| groups.iter().map(String::as_str).collect::<Vec<_>>()),
            Some(vec!["013801234567", "13801234567"])
        );

        for (template, expected) in [("{1}", "13801234567"), ("86{1}", "8613801234567"), ("{0}", "013801234567")] {
            let mut option = InviteOption {
                callee: "sip:013801234567@pbx.example".parse().unwrap(),
                ..Default::default()
            };
            apply_rewrite_rules(
                &mut option,
                &RewriteRules {
                    to_user: Some(template.into()),
                    ..Default::default()
                },
                &call.request,
                &captures,
            )
            .unwrap();
            assert_eq!(option.callee.user(), Some(expected), "template {template}");
        }
    }

    #[test]
    fn a_regex_on_the_same_rule_keeps_its_own_groups() {
        let both = rule(
            "both",
            100,
            MatchConditions {
                to_user: Some(r"^0(138)(\d+)$".into()),
                to_user_prefix: Some("0".into()),
                ..Default::default()
            },
        );
        let call = Call::new();
        let captures = collect_match_captures(&both, &call.context("013801234567")).unwrap();
        let groups = captures.get("to.user").expect("captures");
        assert_eq!(groups.len(), 3, "whole match + 2 regex groups, not the prefix remainder pair");
        assert_eq!(groups[1], "138");
        assert_eq!(groups[2], "01234567");
    }
}

