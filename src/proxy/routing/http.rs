use crate::call::cookie::SpamResult;
use crate::call::{
    DialAttempt, DialDirection, DialStrategy, Dialplan, Location, RouteInvite, SipUser, TransactionCookie,
    TrunkContext, build_sip_uri,
};
use crate::config::{
    DialplanHints, HttpRouterConfig, MediaProxyMode, RecordingAutoStartAt, RtpConfig,
};
use crate::proxy::call::{CallRouter, RouteError, apply_allowed_codecs};
use crate::proxy::data::ProxyDataContext;
use crate::proxy::routing::TrunkConfig;
use super::RetryPolicy;
use anyhow::{Result, anyhow};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use rsipstack::sip::prelude::*;
use rsipstack::transport::SipConnection;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

pub struct HttpCallRouter {
    pub config: HttpRouterConfig,
    pub rtp_config: ArcSwap<RtpConfig>,
    pub default_media_proxy_mode: ArcSwap<MediaProxyMode>,
    pub enable_latching: bool,
    pub probation_max_packets: Option<u8>,
    pub client: reqwest::Client,
    /// Trunk registry, so a target can name a trunk to dial through.
    pub data_context: Arc<ProxyDataContext>,
}

impl HttpCallRouter {
    pub fn new(
        config: HttpRouterConfig,
        rtp_config: ArcSwap<RtpConfig>,
        default_media_proxy_mode: ArcSwap<MediaProxyMode>,
        enable_latching: bool,
        probation_max_packets: Option<u8>,
        data_context: Arc<ProxyDataContext>,
    ) -> Self {
        let mut builder = reqwest::Client::builder();
        builder = builder
            .tcp_keepalive(Duration::from_secs(60))
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(8);
        if let Some(timeout) = config.timeout_ms {
            builder = builder.timeout(Duration::from_millis(timeout));
        } else {
            builder = builder.timeout(Duration::from_secs(5));
        }
        Self {
            config,
            rtp_config,
            default_media_proxy_mode,
            enable_latching,
            probation_max_packets,
            client: builder.build().unwrap_or_default(),
            data_context,
        }
    }

    /// Dial attempt for a target that names a trunk. The trunk is stamped
    /// exactly as a statically routed one (`matcher::stamp_trunk`), so its
    /// destination, credentials, rewrites, media hints, ring time and CDR
    /// attribution all come from the trunk config. The target's retry policy
    /// falls back to the trunk's; with neither, the attempt never advances,
    /// like any other routed trunk target. A bare-user callee (default: the
    /// dialed user) is qualified with the trunk's destination host. Unknown or
    /// disabled trunks fail the call. `hints` (the arrival trunk's) are the
    /// base the trunk is stamped over, so the target trunk's settings win.
    #[allow(clippy::too_many_arguments)]
    fn trunk_attempt(
        &self,
        hints: Option<DialplanHints>,
        trunk_name: &str,
        callee: Option<&str>,
        retry_policy: Option<RetryPolicy>,
        original: &rsipstack::sip::Request,
        caller: rsipstack::sip::Uri,
        headers: Option<Vec<rsipstack::sip::Header>>,
    ) -> Result<DialAttempt> {
        let trunk = self
            .data_context
            .get_trunk(trunk_name)
            .ok_or_else(|| anyhow!("unknown trunk '{trunk_name}'"))?;
        if trunk.disabled.unwrap_or(false) {
            return Err(anyhow!("trunk '{trunk_name}' is disabled"));
        }
        let dest = super::parse_trunk_uri(&trunk.dest)
            .map_err(|e| anyhow!("trunk '{trunk_name}' has invalid destination: {e}"))?;
        let callee = match callee.map(str::trim).filter(|value| !value.is_empty()) {
            Some(callee) => callee.to_string(),
            None => original
                .uri
                .user()
                .map(str::to_string)
                .ok_or_else(|| anyhow!("request URI has no user to dial through trunk '{trunk_name}'"))?,
        };
        let callee = rsipstack::sip::Uri::try_from(build_sip_uri(&callee, &dest.host_with_port.to_string()))
            .map_err(|e| anyhow!("invalid callee {callee:?}: {e}"))?;

        let mut option = rsipstack::dialog::invitation::InviteOption {
            callee,
            caller,
            headers,
            ..Default::default()
        };
        let mut hints = hints;
        crate::proxy::routing::matcher::stamp_trunk(&mut option, &mut hints, trunk_name, &trunk)?;
        Ok(crate::config::RouteTarget {
            option,
            hints,
            retry_policy: retry_policy.or(trunk.retry_policy),
        }
        .into())
    }
}

/// Call-wide media hints from the trunk the call arrived on (currently only
/// `ice_lite`). Per-leg network settings (`network_profile_id`, `external_ip`,
/// `bind_ip`) belong strictly to `Dialplan::caller_media_network` (A-leg),
/// mirroring the static matcher (`matcher.rs`), so they never leak onto B-leg
/// targets.
fn arrival_hints(trunk: Option<&TrunkConfig>) -> Option<DialplanHints> {
    let trunk = trunk?;
    let mut hints = None;
    crate::proxy::routing::matcher::merge_trunk_media_hints(&mut hints, trunk);
    let all = hints?;
    all.ice_lite.map(|ice_lite| DialplanHints {
        ice_lite: Some(ice_lite),
        ..Default::default()
    })
}

#[derive(Serialize)]
struct HttpRequestPayload {
    pub call_id: String,
    /// Global session id (RFC 7989) resolved for this call, same value that
    /// RustPBX uses in the dialplan / RWI events. Letting the HTTP router
    /// know it lets it correlate route-time artifacts (e.g. X-cid) with
    /// RWI call events by exact session id instead of guessing.
    pub session_id: String,
    pub from: String,
    pub to: String,
    pub source_addr: Option<String>,
    /// Trunk the call arrived on (inbound calls only).
    pub source_trunk: Option<String>,
    pub direction: String,
    pub method: String,
    pub uri: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
enum HttpRouteAction {
    Forward,
    /// Route the call straight into a call application instead of dialing
    /// targets: `app` names the builtin app (`park`, `ivr`, `voicemail`, …)
    /// and `app_params` is handed verbatim to the app factory. This is the
    /// only runtime path that can reach an app whose parameters (e.g. park's
    /// correlation key) differ per call, so it must not depend on static
    /// dialplan rules.
    Application,
    Reject,
    Abort,
    NotHandled,
    Spam,
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
enum HttpRouteStrategy {
    Sequential,
    Parallel,
}

/// String targets remain compatible with existing routing services.
#[derive(Deserialize)]
#[serde(untagged)]
enum HttpRouteTarget {
    Uri(String),
    Trunk(HttpTrunkTarget),
    Config {
        uri: String,
        retry_policy: Option<RetryPolicy>,
        /// Only here to reject a target that names both a URI and a trunk.
        trunk: Option<serde::de::IgnoredAny>,
    },
}

/// Dial through a configured trunk, which supplies everything else.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpTrunkTarget {
    trunk: String,
    callee: Option<String>,
    retry_policy: Option<RetryPolicy>,
}

/// Partial call-level overrides; omitted values inherit the server configuration.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpRtpConfig {
    bind_ip: Option<IpAddr>,
    external_ip: Option<IpAddr>,
}

#[derive(Deserialize)]
struct HttpResponsePayload {
    pub action: HttpRouteAction,
    pub targets: Option<Vec<HttpRouteTarget>>,
    /// Builtin app to start when `action` is `application`; ignored otherwise.
    /// Missing or empty is a hard error (the call fails with 500) rather than a
    /// silent fall-through, so a broken router cannot park nothing and leave
    /// the caller ringing into the void.
    pub app: Option<String>,
    /// Opaque params for the app factory, forwarded verbatim. For park the
    /// shape is `{"target": "pocket?key=pk-…&agent=…"}`.
    pub app_params: Option<serde_json::Value>,
    /// Answer the caller leg before the app starts. Defaults to `false` so
    /// apps that negotiate their own early media (park answers 183 and plays
    /// ringback/hold) keep control of call setup.
    pub auto_answer: Option<bool>,
    pub rtp_config: Option<HttpRtpConfig>,
    pub strategy: Option<HttpRouteStrategy>,
    pub status: Option<u16>,
    pub reason: Option<String>,
    pub record: Option<bool>,
    /// Per-call override for when automatic recording starts. When omitted,
    /// the global recording policy is inherited.
    pub record_start_at: Option<RecordingAutoStartAt>,
    /// Maximum call duration (in seconds)
    pub timeout: Option<u32>,
    /// Max ring time for call setup/ringback phase (in seconds)
    pub max_ring_time: Option<u32>,
    /// RTP timeout per direction in seconds — if no audio is received for this
    /// duration on either direction, the call is terminated. Overrides proxy-level
    /// `rtp_timeout`. Set to 0 to explicitly disable.
    pub rtp_timeout: Option<u32>,
    pub media_proxy: Option<MediaProxyMode>,
    pub headers: Option<HashMap<String, String>>,
    /// When set, overrides the custom-header passthrough for this route, in
    /// both directions (caller INVITE -> callee INVITE, callee 18x/200 ->
    /// caller). `true` copies all custom headers (equivalent to
    /// `header_passthrough.mode = "all"`); `false` copies none.
    /// When omitted, the internal-vs-trunk resolution applies (internal
    /// destinations copy everything, external trunks per their
    /// `header_passthrough` config, default none).
    pub with_original_headers: Option<bool>,
    pub extensions: Option<HashMap<String, String>>,
    /// Allowed audio codecs. If set, restricts the audio codecs used for this call.
    /// Values are codec names like "pcma", "pcmu", "g722", "opus", "g729".
    pub allow_codecs: Option<Vec<String>>,
    /// Caller override for the callee leg (From header). Accepts a full SIP
    /// URI ("sip:88888888@pbx.example.com"), a "user@host" shorthand, or a
    /// bare user which is qualified with the caller's realm. When omitted the
    /// authenticated caller is kept. An unparseable value fails the call
    /// immediately with 500 Server Internal Error.
    pub caller: Option<String>,
    /// Network profile id to apply for this call. Applies to targets that
    /// resolve no trunk (e.g. passive gateways returning pure-URI targets),
    /// where it replaces the arrival trunk's profile; trunk targets keep
    /// their own `trunk.profile`. An unknown id falls back to the default
    /// profile at dial time, as an unknown trunk profile does. When any
    /// trunk-less target is routed, the call dials sequentially (parallel
    /// dialing carries no per-attempt hints).
    pub network_profile_id: Option<String>,
}

#[async_trait]
impl CallRouter for HttpCallRouter {
    async fn resolve(
        &self,
        original: &rsipstack::sip::Request,
        _route_invite: Box<dyn RouteInvite>,
        caller: &SipUser,
        cookie: &TransactionCookie,
    ) -> Result<Dialplan, RouteError> {
        let source_trunk = cookie.get_extension::<TrunkContext>().map(|ctx| ctx.name.clone());
        let direction = if source_trunk.is_some() {
            DialDirection::Inbound
        } else {
            DialDirection::Internal
        };

        let call_id = original
            .call_id_header()
            .map(|h| h.value().to_string())
            .unwrap_or_default();
        // Global session id: HTTP-routed calls always participate — an
        // upstream Session-ID, else the id-shaped Call-ID (honouring
        // `session_id_inherit_callid`), else a fresh id. Resolved once so the
        // decision request and the dialplan carry the same id; resolving twice
        // would generate two for a Call-ID that is not id-shaped.
        let session_id = crate::call::session_id::extract_inherited(original)
            .unwrap_or_else(|| crate::call::session_id::derive_from_call_id(&call_id));
        let from = original
            .from_header()
            .map(|h| h.value().to_string())
            .unwrap_or_default();
        let to = original
            .to_header()
            .map(|h| h.value().to_string())
            .unwrap_or_default();

        let mut headers = HashMap::new();
        for header in original.headers.iter() {
            let h_str = header.to_string();
            if let Some((name, value)) = h_str.split_once(':') {
                headers.insert(name.trim().to_string(), value.trim().to_string());
            }
        }

        let body = String::from_utf8_lossy(&original.body).to_string();
        let source_addr = if let Ok(via) = original.via_header() {
            if let Ok((_, target)) = SipConnection::parse_target_from_via(via) {
                Some(target.to_string())
            } else {
                None
            }
        } else {
            None
        };

        let payload = HttpRequestPayload {
            call_id: call_id.clone(),
            session_id: session_id.clone(),
            from,
            to,
            source_addr,
            source_trunk: source_trunk.clone(),
            direction: direction.to_string(),
            method: original.method.to_string(),
            uri: original.uri.to_string(),
            headers,
            body,
        };

        let req = self.client.post(&self.config.url).json(&payload);
        let config_headers = self.config.headers.clone().unwrap_or_default();

        let start = Instant::now();
        let response = match crate::http_util::execute_request(req, &config_headers, None).await {
            Ok(resp) => resp,
            Err(e) => {
                let elapsed = start.elapsed();
                let err_str = e.to_string();
                let is_status_error = err_str.contains("HTTP returned");
                error!(
                    %call_id,
                    from = %payload.from,
                    to = %payload.to,
                    elapsed_ms = elapsed.as_millis(),
                    "HTTP router error: {}",
                    err_str
                );
                if is_status_error && self.config.fallback_to_static {
                    return Err(RouteError {
                        error: anyhow!("HTTP router returned error"),
                        status: None,
                        extensions: None,
                    }
                    .with_code(&crate::proxy::routing::http_error_catalog::UPSTREAM_ERROR));
                }
                return Err(RouteError {
                    error: anyhow!("HTTP router failed: {}", err_str),
                    status: Some(rsipstack::sip::StatusCode::ServiceUnavailable),
                    extensions: None,
                }
                .with_code(&crate::proxy::routing::http_error_catalog::UPSTREAM_FAILED));
            }
        };

        let elapsed = start.elapsed();
        let result: HttpResponsePayload = response.json().await.map_err(|e| {
            RouteError {
                error: anyhow!("Failed to parse HTTP router response: {}", e),
                status: Some(rsipstack::sip::StatusCode::ServerInternalError),
                extensions: None,
            }
            .with_code(&crate::proxy::routing::http_error_catalog::PARSE_FAILED)
        })?;

        info!(
            %call_id,
            from = %payload.from,
            to = %payload.to,
            elapsed_ms = elapsed.as_millis(),
            action = ?result.action,
            "HTTP router resolved route"
        );

        match result.action {
            HttpRouteAction::Spam => {
                cookie.mark_as_spam(SpamResult::Spam);
                return Err(RouteError {
                    error: anyhow!(
                        result
                            .reason
                            .unwrap_or_else(|| "marked as spam by HTTP router".to_string())
                    ),
                    status: Some(rsipstack::sip::StatusCode::Forbidden),
                    extensions: result.extensions,
                }
                .with_code(&crate::proxy::routing::http_error_catalog::SPAM));
            }
            HttpRouteAction::Reject | HttpRouteAction::Abort => {
                let status = result
                    .status
                    .map(rsipstack::sip::StatusCode::from)
                    .unwrap_or(rsipstack::sip::StatusCode::Forbidden);
                return Err(RouteError {
                    error: anyhow!(
                        result
                            .reason
                            .unwrap_or_else(|| "rejected by HTTP router".to_string())
                    ),
                    status: Some(status),
                    extensions: result.extensions,
                }
                .with_code(&crate::proxy::routing::http_error_catalog::REJECTED));
            }
            HttpRouteAction::NotHandled => {
                return Err(RouteError {
                    error: anyhow!("not handled by HTTP router"),
                    status: None,
                    extensions: result.extensions,
                }
                .with_code(&crate::proxy::routing::http_error_catalog::NOT_HANDLED));
            }
            // `application` shares the whole call-level assembly below (media,
            // recording, headers, timeouts) and only skips targets, so the app
            // inherits exactly the settings a forwarding route would.
            HttpRouteAction::Forward | HttpRouteAction::Application => {
                let parse_error = |error: anyhow::Error| {
                    RouteError {
                        error,
                        status: Some(rsipstack::sip::StatusCode::ServerInternalError),
                        extensions: None,
                    }
                    .with_code(&crate::proxy::routing::http_error_catalog::PARSE_FAILED)
                };
                let is_application = matches!(&result.action, HttpRouteAction::Application);
                let application = if is_application {
                    let app = result
                        .app
                        .as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .ok_or_else(|| {
                            parse_error(anyhow!(
                                "HTTP router application action requires a non-empty 'app' field"
                            ))
                        })?;
                    Some((
                        app.to_string(),
                        result.app_params.clone(),
                        result.auto_answer.unwrap_or(false),
                    ))
                } else {
                    if result.app.is_some() {
                        warn!(
                            %call_id,
                            action = ?result.action,
                            "HTTP router sent 'app' for a non-application action; ignoring it"
                        );
                    }
                    None
                };
                let custom_headers = result.headers.map(|h| {
                    h.iter()
                        .map(|(k, v)| rsipstack::sip::Header::Other(k.clone(), v.clone()))
                        .collect::<Vec<_>>()
                });

                // Resolved before the targets: a trunk target starts its own
                // caller from it, as the static matcher does.
                let mut dialplan_caller = caller.from.clone();
                if let Some(caller_override) = result
                    .caller
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    let realm = caller.realm.clone().unwrap_or_else(|| {
                        caller
                            .from
                            .as_ref()
                            .map(|from| from.host().to_string())
                            .unwrap_or_default()
                    });
                    let uri = rsipstack::sip::Uri::try_from(build_sip_uri(caller_override, &realm))
                        .map_err(|e| {
                            parse_error(anyhow!(
                                "HTTP router returned invalid caller override {:?}: {}",
                                caller_override,
                                e
                            ))
                        })?;
                    dialplan_caller = Some(uri);
                }

                let arrival_trunk = source_trunk
                    .as_deref()
                    .and_then(|name| self.data_context.get_trunk(name));
                // The response's network profile for trunk-less targets.
                let response_profile = result
                    .network_profile_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                let rtp_bind_ip = result.rtp_config.as_ref().and_then(|c| c.bind_ip).map(|ip| ip.to_string());
                let rtp_external_ip =
                    result.rtp_config.as_ref().and_then(|c| c.external_ip).map(|ip| ip.to_string());
                let mut attempts = Vec::new();
                let mut uri_attempt_count = 0usize;
                if is_application && result.targets.is_some() {
                    warn!(
                        %call_id,
                        "HTTP router application action ignores 'targets'; the app owns the call"
                    );
                }
                let targets = if is_application { None } else { result.targets };
                if let Some(targets) = targets {
                    for target in targets {
                        let (uri, retry_policy) = match target {
                            HttpRouteTarget::Uri(uri) => (uri, None),
                            HttpRouteTarget::Config { trunk: Some(_), .. } => {
                                return Err(parse_error(anyhow!(
                                    "HTTP router target names both a uri and a trunk"
                                )));
                            }
                            HttpRouteTarget::Config { uri, retry_policy, .. } =>
                                (uri, retry_policy),
                            HttpRouteTarget::Trunk(HttpTrunkTarget { trunk, callee, retry_policy }) => {
                                if let Some(policy) = &retry_policy {
                                    policy.validate().map_err(parse_error)?;
                                }
                                let attempt = self
                                    .trunk_attempt(
                                        arrival_hints(arrival_trunk.as_ref()),
                                        &trunk,
                                        callee.as_deref(),
                                        retry_policy,
                                        original,
                                        dialplan_caller.clone().unwrap_or_default(),
                                        custom_headers.clone(),
                                    )
                                    .map_err(|e| parse_error(e.context("HTTP router trunk target")))?;
                                attempts.push(attempt);
                                continue;
                            }
                        };
                        if let Some(policy) = &retry_policy {
                            policy.validate().map_err(parse_error)?;
                        }
                        // Preserve legacy HTTP routing: skip malformed target URIs.
                        let Ok(uri) = rsipstack::sip::Uri::try_from(uri) else {
                            continue;
                        };
                        // Trunk-less target: the response's profile replaces
                        // the arrival trunk's — an explicit per-call choice.
                        let mut hints = arrival_hints(arrival_trunk.as_ref());
                        if let Some(profile_id) = response_profile.as_deref() {
                            hints
                                .get_or_insert_with(DialplanHints::default)
                                .network_profile_id = Some(profile_id.to_string());
                        }
                        uri_attempt_count += 1;
                        let hints = hints.map(Arc::new);
                        attempts.push(DialAttempt {
                            retry_policy,
                            hints,
                            // Trunk-less targets carry no per-attempt ring
                            // timeout: arrival_hints excludes it (the arrival
                            // trunk's ring time is call-wide, enforced by the
                            // session), and the call-wide response field lands
                            // in dialplan.max_ring_time below.
                            max_ring_time: None,
                            ..Location {
                                aor: uri,
                                headers: custom_headers.clone(),
                                ..Default::default()
                            }.into()
                        });
                    }
                }

                // Each attempt's hints layer the arrival trunk, then the target
                // trunk, then the response's RTP addresses: explicit hint IPs
                // apply after a hint's network profile, so `rtp_config` wins.
                if rtp_bind_ip.is_some() || rtp_external_ip.is_some() {
                    for attempt in &mut attempts {
                        let hints = attempt.hints.get_or_insert_with(Default::default);
                        // Freshly built here, so never shared yet.
                        if let Some(hints) = Arc::get_mut(hints) {
                            if rtp_bind_ip.is_some() {
                                hints.bind_ip = rtp_bind_ip.clone();
                            }
                            if rtp_external_ip.is_some() {
                                hints.external_ip = rtp_external_ip.clone();
                            }
                        }
                    }
                }

                // Extract trunk-level recording policy from the resolved attempt
                // hints (arrival trunk → target trunk) before `attempts` moves
                // into `strategy`, so HTTP route overrides layer cleanly as
                // `config -> trunk -> dialplan`.
                let trunk_recording_policy = attempts
                    .iter()
                    .find_map(|attempt| {
                        let hints = attempt.hints.as_deref()?;
                        let mut policy = hints.recording.clone();
                        if let Some(enabled) = hints.enable_recording {
                            policy.get_or_insert_with(Default::default).enabled = Some(enabled);
                        }
                        policy
                    })
                    .or_else(|| arrival_trunk.as_ref().and_then(|t| t.recording.clone()));

                // A single timed target can use the sequential dialer's attempt timer.
                let has_single_attempt_timeout = matches!(
                    attempts.as_slice(),
                    [DialAttempt {
                        max_ring_time: Some(_),
                        ..
                    }]
                );
                // A response profile reaches trunk-less targets only via
                // per-attempt hints, which parallel dialing carries none of;
                // dial such calls sequentially instead.
                let profiled_uri_attempt = response_profile.is_some() && uri_attempt_count > 0;
                let strategy = match result.strategy {
                    Some(HttpRouteStrategy::Parallel)
                        if !has_single_attempt_timeout && !profiled_uri_attempt =>
                    {
                        DialStrategy::Parallel(
                            attempts.into_iter().map(|attempt| attempt.location).collect(),
                        )
                    }
                    _ => DialStrategy::Sequential(attempts),
                };

                let mut dialplan = Dialplan::new(session_id, original.clone(), direction)
                    .with_session_id_enabled(true);

                // Start from server defaults (including `default_network_profile`
                // when configured, mirroring `SipServer::default_media_config`),
                // then let HTTP router override individual fields.
                let rtp_cfg = self.rtp_config.load();
                dialplan.media.proxy_mode = **self.default_media_proxy_mode.load();
                dialplan.media.external_ip = rtp_cfg.external_ip.clone();
                dialplan.media.bind_ip = rtp_cfg.bind_ip.clone();
                dialplan.media.rtp_start_port = rtp_cfg.start_port;
                dialplan.media.rtp_end_port = rtp_cfg.end_port;
                dialplan.media.webrtc_port_start = rtp_cfg.webrtc_start_port;
                dialplan.media.webrtc_port_end = rtp_cfg.webrtc_end_port;
                dialplan.media.ice_servers = rtp_cfg.ice_servers.clone();
                dialplan.media.enable_latching = self.enable_latching;
                dialplan.media.probation_max_packets = self.probation_max_packets;
                dialplan.media.ice_lite = rtp_cfg.ice_lite;
                let network_state = self.data_context.trunk_registrar().network_state();
                if let Some((_, default_profile, proxy)) = network_state.as_ref() {
                    dialplan.media.external_ip = default_profile.external_ip.clone();
                    dialplan.media.bind_ip = Some(
                        default_profile
                            .effective_bind_ip(&proxy.addr, rtp_cfg.bind_ip.as_deref())
                            .to_string(),
                    );
                    if let Some(start) = default_profile.rtp_start_port {
                        dialplan.media.rtp_start_port = Some(start);
                    }
                    if let Some(end) = default_profile.rtp_end_port {
                        dialplan.media.rtp_end_port = Some(end);
                    }
                    dialplan.media.sip_contact = Some(default_profile.sip_contact_config());
                }
                // Caller-leg network (toward the arrival carrier), mirroring
                // the static matcher (call.rs): seeded from the global /
                // default-profile baseline, overridden only by the arrival
                // trunk's profile and explicit IPs (isolated from B-leg
                // `rtp_config` / target-trunk overrides).
                dialplan.caller_media_network = {
                    let mut caller_media = dialplan.media.clone();
                    if let Some(trunk) = arrival_trunk.as_ref()
                        && (trunk.profile.is_some()
                            || trunk.external_ip.is_some()
                            || trunk.bind_ip.is_some())
                    {
                        if let Some(id) = trunk.profile.as_deref() {
                            // Same live view the dial-time profile resolution
                            // uses; refreshed on every reload.
                            if let Some((profiles, default_profile, proxy)) = network_state.as_ref()
                            {
                                let profile = profiles
                                    .iter()
                                    .find(|p| p.id == id)
                                    .unwrap_or(default_profile);
                                caller_media.external_ip = profile.external_ip.clone();
                                caller_media.bind_ip = Some(
                                    profile
                                        .effective_bind_ip(&proxy.addr, rtp_cfg.bind_ip.as_deref())
                                        .to_string(),
                                );
                                if let Some(start) = profile.rtp_start_port {
                                    caller_media.rtp_start_port = Some(start);
                                }
                                if let Some(end) = profile.rtp_end_port {
                                    caller_media.rtp_end_port = Some(end);
                                }
                            }
                        }
                        if let Some(ip) = trunk.external_ip.clone() {
                            caller_media.external_ip = Some(ip);
                        }
                        if let Some(ip) = trunk.bind_ip.clone() {
                            caller_media.bind_ip = Some(ip);
                        }
                    }
                    crate::call::MediaNetworkConfig::from(&caller_media)
                };
                // Call-wide B-leg override: parallel dialing carries no per-attempt hints.
                if rtp_bind_ip.is_some() {
                    dialplan.media.bind_ip = rtp_bind_ip;
                }
                if rtp_external_ip.is_some() {
                    dialplan.media.external_ip = rtp_external_ip;
                }

                if let Some(uri) = dialplan_caller {
                    dialplan = dialplan.with_caller(uri);
                }

                // The app owns the call; everything else in the dialplan
                // (media, recording, headers, timers) still applies.
                dialplan = match application {
                    Some((app_name, app_params, auto_answer)) => {
                        dialplan.with_application(app_name, app_params, auto_answer)
                    }
                    None => dialplan.with_targets(strategy),
                };

                if let Some(trunk_policy) = trunk_recording_policy {
                    dialplan.recording = trunk_policy.new_recording_config();
                    dialplan.recording_policy = Some(trunk_policy);
                }

                if result.record.is_some() {
                    if let Some(record) = result.record {
                        dialplan.recording.enabled = record;
                    }
                    let mut policy = dialplan.recording_policy.take().unwrap_or_default();
                    policy.enabled = result.record;
                    if result.record_start_at.is_some() {
                        policy.auto_start_at = result.record_start_at;
                    }
                    dialplan.recording_policy = Some(policy);
                }

                if let Some(mode) = result.media_proxy {
                    dialplan.media.proxy_mode = mode;
                }

                // `with_original_headers` is an explicit per-route override of
                // the original-header passthrough rule. When omitted, the
                // internal-vs-trunk resolution applies at INVITE build time.
                if let Some(with_orig) = result.with_original_headers {
                    dialplan.header_passthrough = Some(if with_orig {
                        crate::proxy::routing::HeaderPassthrough::all()
                    } else {
                        crate::proxy::routing::HeaderPassthrough::none()
                    });
                }

                if let Some(exts) = result.extensions {
                    dialplan = dialplan.with_extension(exts);
                }

                if let Some(timeout) = result.timeout {
                    dialplan.max_call_duration = Some(Duration::from_secs(timeout as u64));
                }

                if let Some(max_ring_time) = result.max_ring_time {
                    dialplan.max_ring_time =
                        (max_ring_time > 0).then(|| Duration::from_secs(max_ring_time as u64));
                }

                if let Some(rtp_timeout) = result.rtp_timeout {
                    if rtp_timeout > 0 {
                        dialplan.rtp_timeout = Some(Duration::from_secs(rtp_timeout as u64));
                    } else {
                        dialplan.rtp_timeout = None;
                    }
                }

                apply_allowed_codecs(&mut dialplan, result.allow_codecs.as_deref(), None);

                Ok(dialplan)
            }
        }
    }
}