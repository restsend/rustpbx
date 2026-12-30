use super::{ProxyAction, ProxyModule, server::SipServerRef};
use crate::call::{
    CalleeDisplayName, CalleeOfflineMarker, DialDirection, DialStrategy, Dialplan, DialplanFlow,
    Location, MediaConfig, ReferReplacesContext, RouteInvite, RoutingState, SipUser,
    TransactionCookie, TrunkContext,
};
use crate::config::{ProxyConfig, RecordingPolicy, RouteResult};
use crate::media::recorder::RecorderOption;
use crate::proxy::active_call_registry::ActiveProxyCallStatus;
use crate::proxy::data::ProxyDataContext;
use crate::proxy::proxy_call::CallSessionBuilder;
use crate::proxy::routing::{
    RouteRule, SourceTrunk, TrunkConfig, build_source_trunk,
    matcher::{RouteResourceLookup, match_invite_for_call},
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use audio_codec::CodecType;
use chrono::Utc;
use glob::Pattern;
use rsipstack::dialog::DialogId;
use rsipstack::dialog::dialog::Dialog;
use rsipstack::dialog::dialog_layer::DialogLayer;
use rsipstack::dialog::invitation::InviteOption;
use rsipstack::sip::{Transport, prelude::HeadersExt};
use rsipstack::transaction::key::TransactionRole;
use rsipstack::transaction::transaction::Transaction;
use std::{collections::HashMap, path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Routing context for a SIP conference focus dialog.
#[derive(Clone)]
pub(crate) struct ConferenceFocusContext {
    pub uri: String,
    pub room: crate::call::runtime::ConferenceId,
}

/// Error type returned by [`CallRouter::resolve`] on failure.
#[derive(Debug)]
pub struct RouteError {
    pub error: anyhow::Error,
    pub status: Option<rsipstack::sip::StatusCode>,
    /// Optional metadata extensions carried from the router response (e.g. HTTP router abort/reject).
    pub extensions: Option<HashMap<String, String>>,
}

impl<E: Into<anyhow::Error>> From<(E, Option<rsipstack::sip::StatusCode>)> for RouteError {
    fn from((error, status): (E, Option<rsipstack::sip::StatusCode>)) -> Self {
        Self {
            error: error.into(),
            status,
            extensions: None,
        }
    }
}

impl RouteError {
    /// Attach a standardized error code (from the [`crate::call_errors`]
    /// registry) to this error so the call-record reporter can persist it as
    /// `error_code` metadata.  The code rides the existing `extensions` seam.
    pub fn with_code(mut self, info: &'static crate::call_errors::CallErrInfo) -> Self {
        let mut exts = self.extensions.unwrap_or_default();
        exts.insert("error_code".to_string(), info.code.to_string());
        self.extensions = Some(exts);
        self
    }

    /// Attach a standardized error code plus a dynamic detail string.
    pub fn with_code_detail(
        mut self,
        info: &'static crate::call_errors::CallErrInfo,
        detail: impl Into<String>,
    ) -> Self {
        let mut exts = self.extensions.unwrap_or_default();
        exts.insert("error_code".to_string(), info.code.to_string());
        exts.insert("error_detail".to_string(), detail.into());
        self.extensions = Some(exts);
        self
    }
}

#[async_trait]
pub trait CallRouter: Send + Sync {
    async fn resolve(
        &self,
        original: &rsipstack::sip::Request,
        route_invite: Box<dyn RouteInvite>,
        caller: &SipUser,
        cookie: &TransactionCookie,
    ) -> Result<Dialplan, RouteError>;
}

fn q850_cause_from_status(code: &rsipstack::sip::StatusCode) -> u16 {
    match u16::from(code.clone()) {
        400 | 401 | 402 | 403 | 405 | 406 | 407 | 421 | 603 => 21, // call rejected / not allowed
        404 | 484 | 604 => 1,                                      // unallocated number
        410 => 22,                                                 // number changed
        413 | 414 | 416 | 420 => 127, // interworking / feature not supported
        480 | 408 => 18,              // no user responding / timeout
        486 | 600 => 17,              // user busy
        487 => 31,                    // request terminated / normal unspecified
        488 | 606 => 79,              // service or option not available
        502 | 503 => 38,              // network out of order
        500 | 580 => 41,              // temporary failure
        504 => 34,                    // no circuit / channel available
        500..=599 => 41,
        _ => 16,
    }
}

fn escape_reason_text(text: &str) -> String {
    crate::proxy::routing::escape_sip_quoted(text)
}

/// Decide what to do when routing returned NotHandled (no explicit forward/queue).
/// Returns `Ok(targets)` to proceed with the given locations, or `Err` to reject.
///
/// `parallel_fork` controls how multiple registered devices for the same
/// callee are treated: when `true` (default) all bindings ring simultaneously
/// (first to answer wins); when `false` only the most recently registered
/// device is dialed.
fn resolve_unhandled_targets(
    callee_is_same_realm: bool,
    internal_lookup_empty: bool,
    locs: Vec<Location>,
    parallel_fork: bool,
) -> Result<DialStrategy, RouteError> {
    if callee_is_same_realm && internal_lookup_empty {
        // Return empty targets — the offline check is deferred to build_dialplan
        // so dialplan inspectors (e.g. zhongan inbound, HTTP router) can attempt
        // alternative routing before rejecting.
        Ok(DialStrategy::Sequential(vec![]))
    } else if parallel_fork && locs.len() > 1 {
        // Parallel-fork only when there is something to fork. The fork logic
        // races all registered devices and cancels the losers once the first
        // 200 OK arrives.
        Ok(DialStrategy::Parallel(locs))
    } else {
        // A single target uses the simpler sequential dialer. When parallel
        // forking is disabled and several bindings exist, locs are sorted
        // most-recent first, so dial only the newest registration.
        Ok(DialStrategy::Sequential(locs.into_iter().take(1).collect()))
    }
}

pub fn q850_reason_value(code: &rsipstack::sip::StatusCode, detail: Option<&str>) -> String {
    let fallback = format!("SIP {}", u16::from(code.clone()));
    let text = detail
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or(fallback);
    format!(
        "Q.850;cause={};text=\"{}\"",
        q850_cause_from_status(code),
        escape_reason_text(&text)
    )
}

pub fn route_error_reason(route_err: &RouteError) -> String {
    let code = route_err
        .status
        .clone()
        .unwrap_or(rsipstack::sip::StatusCode::ServerInternalError);
    let reason_text = route_err.error.to_string();
    if reason_text.contains(";cause=") {
        reason_text
    } else {
        q850_reason_value(&code, Some(reason_text.as_str()))
    }
}

/// Verdict returned by a [`DialplanInspector`].
///
/// Allows an inspector to continue the chain, finalize the dialplan
/// (skipping remaining inspectors), or reject the call outright.
pub enum DialplanVerdict {
    /// Pass the (possibly modified) dialplan to the next inspector.
    Continue(Dialplan),
    /// The dialplan is final — skip remaining inspectors.
    Final(Dialplan),
    /// Reject the call with the given error.
    Reject(RouteError),
}

impl From<Dialplan> for DialplanVerdict {
    fn from(dp: Dialplan) -> Self {
        DialplanVerdict::Continue(dp)
    }
}

#[async_trait]
pub trait DialplanInspector: Send + Sync {
    async fn inspect_dialplan(
        &self,
        dialplan: Dialplan,
        cookie: &TransactionCookie,
        original: &rsipstack::sip::Request,
    ) -> DialplanVerdict;

    /// Downcast hook so the server can reach reloadable inspector state during
    /// a hot-reload (e.g. `EmergencyInspector`). Implementors that keep
    /// reloadable state should override this.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}

/// Context passed to [`QueueLocationEnricher::enrich`].
pub struct QueueEnrichContext<'a> {
    /// Proxy session identifier — suitable for CDR / screen-pop lookup.
    pub session_id: &'a str,
    /// Canonical queue key / name.
    pub queue_name: &'a str,
    /// Queue identifier (may equal `queue_name` when the PBX keys queues by
    /// name — the CC addon treats the skill-group id as the queue id).
    pub queue_id: &'a str,
    /// Caller user part (RFC 3261 `From` user) as the desk sees it.
    pub caller: &'a str,
    /// Callee user part (RFC 3261 `To` user).
    pub callee: &'a str,
    /// Call direction ("inbound" | "outbound").
    pub direction: &'a str,
    /// Optional CC skill-group id (overrides `queue_id` for the `sg` UUI key).
    pub skill_group_id: Option<&'a str>,
    /// Optional IVR / flow node id the call entered the queue from (UUI `ivr`).
    pub ivr_node_id: Option<&'a str>,
    /// Raw SIP headers from the *caller's* INVITE (e.g. `X-CRM-*`).
    pub caller_headers: &'a [rsipstack::sip::Header],
}

/// Resolves CC quick-route feature codes (`*81<skill-group-id>` /
/// `*82<ivr-name>` / `*83<room-id>`) into internal transfer targets
/// (`queue:skill-group:<id>` / `ivr:<name>` / `conference:<room>`).
/// Consulted by the inbound-REFER hand-off *before* the route table so the
/// codes reach the ACD / IVR / conference with zero route configuration.
/// Unknown user parts return `None` and fall through to normal routing.
#[async_trait::async_trait]
pub trait QuickRouteResolver: Send + Sync {
    async fn resolve_quick_target(&self, user: &str) -> Option<String>;
}

/// Hook called by the queue executor after agent locations are resolved but
/// *before* dialing begins, allowing addons to inject extra SIP headers
/// (screen-pop context, CRM correlation IDs, etc.) into each target location.
///
/// The cc addon uses this to attach a RFC 7433 `User-to-User` header
/// (`purpose=call-center`, carrying the root session id and queue context)
/// plus any caller-supplied `X-CRM-*` headers so the outbound INVITE to the
/// agent carries full screen-pop metadata.
///
/// # Default behaviour
/// If no enricher is registered the locations are forwarded unchanged.
#[async_trait::async_trait]
pub trait QueueLocationEnricher: Send + Sync {
    async fn enrich(
        &self,
        locations: Vec<crate::call::Location>,
        ctx: &QueueEnrichContext<'_>,
    ) -> Vec<crate::call::Location>;
}

pub struct DefaultRouteInvite {
    pub routing_state: Arc<RoutingState>,
    pub data_context: Arc<ProxyDataContext>,
}

#[async_trait]
impl RouteInvite for DefaultRouteInvite {
    async fn route_invite(
        &self,
        option: InviteOption,
        origin: &rsipstack::sip::Request,
        direction: &DialDirection,
        cookie: &TransactionCookie,
    ) -> Result<RouteResult> {
        let (trunks_snapshot, routes_snapshot, source_trunk) =
            self.build_context(direction, cookie);
        let resource_lookup = self.data_context.as_ref() as &dyn RouteResourceLookup;
        // Check debug routes before standard routing
        if let Some(callee_user) = origin.uri.user() {
            if let Some(entry) = self.data_context.debug_routes.get(callee_user) {
                let (app_name, app_params) = entry.value();
                return Ok(RouteResult::Application {
                    option,
                    app_name: app_name.clone(),
                    app_params: app_params.clone(),
                    auto_answer: true,
                    hints: None,
                });
            }
        }
        match_invite_for_call(
            if trunks_snapshot.is_empty() {
                None
            } else {
                Some(&trunks_snapshot)
            },
            if routes_snapshot.is_empty() {
                None
            } else {
                Some(&routes_snapshot)
            },
            Some(resource_lookup),
            option,
            origin,
            source_trunk.as_ref(),
            self.routing_state.clone(),
            direction,
            cookie
                .get_extension::<crate::call::cookie::AlreadyAdmitted>()
                .is_some(),
        )
        .await
    }
}

/// Try a primary [`RouteInvite`]; on `NotHandled`, delegate to a fallback
/// (typically wholesale → PBX default routes).
pub struct ChainedRouteInvite {
    primary: Box<dyn RouteInvite>,
    fallback: Box<dyn RouteInvite>,
}

impl ChainedRouteInvite {
    pub fn new(primary: Box<dyn RouteInvite>, fallback: Box<dyn RouteInvite>) -> Self {
        Self { primary, fallback }
    }

    async fn dispatch(
        &self,
        option: InviteOption,
        origin: &rsipstack::sip::Request,
        direction: &DialDirection,
        cookie: &TransactionCookie,
    ) -> Result<RouteResult> {
        let primary_result = self
            .primary
            .route_invite(option, origin, direction, cookie)
            .await?;
        match primary_result {
            RouteResult::NotHandled(option, _) => {
                self.fallback
                    .route_invite(option, origin, direction, cookie)
                    .await
            }
            other => Ok(other),
        }
    }
}

#[async_trait]
impl RouteInvite for ChainedRouteInvite {
    async fn route_invite(
        &self,
        option: InviteOption,
        origin: &rsipstack::sip::Request,
        direction: &DialDirection,
        cookie: &TransactionCookie,
    ) -> Result<RouteResult> {
        self.dispatch(option, origin, direction, cookie).await
    }
}

/// Compose every registered [`FnCreateRouteInvite`] factory into one
/// `RouteInvite` chain, with the PBX [`DefaultRouteInvite`] as the final
/// fallback. Factories contribute nodes in registration order; each node is
/// consulted only when the previous one returns `NotHandled`.
///
/// Replaces the previous "first factory wins" behaviour so multiple addons
/// (e.g. wholesale + cc) can each contribute a node to the chain.
pub fn compose_route_invites(
    server: &SipServerRef,
    routing_state: Arc<RoutingState>,
) -> Result<Box<dyn RouteInvite>> {
    let mut chain: Option<Box<dyn RouteInvite>> = None;
    for factory in server.create_route_invites.iter() {
        let invite = factory(
            server.clone(),
            server.proxy_config.load_full(),
            routing_state.clone(),
        )?;
        chain = Some(match chain {
            Some(existing) => {
                Box::new(ChainedRouteInvite::new(existing, invite)) as Box<dyn RouteInvite>
            }
            None => invite,
        });
    }
    let default = Box::new(DefaultRouteInvite {
        routing_state,
        data_context: server.data_context.clone(),
    }) as Box<dyn RouteInvite>;
    Ok(match chain {
        Some(existing) => Box::new(ChainedRouteInvite::new(existing, default)),
        None => default,
    })
}

impl DefaultRouteInvite {
    fn build_context(
        &self,
        direction: &DialDirection,
        cookie: &TransactionCookie,
    ) -> (
        std::collections::HashMap<String, TrunkConfig>,
        Vec<RouteRule>,
        Option<SourceTrunk>,
    ) {
        let trunks_snapshot = self.data_context.trunks_snapshot();
        let routes_snapshot = self.data_context.routes_snapshot();
        let source_trunk = if matches!(direction, DialDirection::Inbound) {
            cookie.get_extension::<TrunkContext>().and_then(|context| {
                trunks_snapshot
                    .get(&context.name)
                    .and_then(|config| build_source_trunk(context.name, config, direction))
            })
        } else {
            None
        };
        (trunks_snapshot, routes_snapshot, source_trunk)
    }
}

fn resolve_callee_uri(origin: &rsipstack::sip::Request) -> Result<rsipstack::sip::Uri> {
    if origin
        .uri
        .user()
        .map(|user| !user.trim().is_empty())
        .unwrap_or(false)
    {
        return Ok(origin.uri.clone());
    }

    origin
        .to_header()
        .map_err(anyhow::Error::from)?
        .uri()
        .map_err(anyhow::Error::from)
}

pub(crate) fn parse_allowed_codecs(codec_names: &[String]) -> Vec<CodecType> {
    let mut allow_codecs = Vec::new();
    for codec_name in codec_names {
        let codec_name = codec_name.trim();
        if codec_name.is_empty() {
            continue;
        }
        match CodecType::try_from(codec_name) {
            Ok(codec) if !allow_codecs.contains(&codec) => allow_codecs.push(codec),
            Ok(_) => {}
            Err(_) => warn!(codec = %codec_name, "Ignoring unsupported audio codec in allow list"),
        }
    }
    allow_codecs
}

pub(crate) fn apply_allowed_codecs(
    dialplan: &mut Dialplan,
    preferred: Option<&[String]>,
    fallback: Option<&[String]>,
) {
    if let Some(codec_names) = preferred {
        let allow_codecs = parse_allowed_codecs(codec_names);
        if !allow_codecs.is_empty() {
            dialplan.allow_codecs = allow_codecs;
            return;
        }
    }

    if let Some(codec_names) = fallback {
        let allow_codecs = parse_allowed_codecs(codec_names);
        if !allow_codecs.is_empty() {
            dialplan.allow_codecs = allow_codecs;
        }
    }
}

#[derive(Clone)]
pub struct CallModuleInner {
    server: SipServerRef,
    pub dialog_layer: Arc<DialogLayer>,
    pub routing_state: Arc<RoutingState>,
}

#[derive(Clone)]
pub struct CallModule {
    pub(crate) inner: Arc<CallModuleInner>,
}

/// Logical trunk identity for an inbound leg whose live root is already owned.
#[derive(Clone)]
pub(crate) struct TrunkReentryCorrelation(pub String);

pub(crate) struct TrunkPrimaryRegistration {
    pub(crate) call_id: String,
    pub(crate) record_id: String,
    pub(crate) owner: parking_lot::Mutex<Option<(
        crate::proxy::active_call_registry::PendingCallId,
        crate::call::runtime::SessionGuard,
    )>>,
}

impl CallModule {
    pub fn create(server: SipServerRef, config: Arc<ProxyConfig>) -> Result<Box<dyn ProxyModule>> {
        let module = CallModule::new(config, server);
        Ok(Box::new(module))
    }

    pub fn new(config: Arc<ProxyConfig>, server: SipServerRef) -> Self {
        let dialog_layer = server.dialog_layer.clone();
        let mut routing_state = RoutingState::new();
        let limiter = server
            .frequency_limiter
            .clone()
            .or_else(|| match config.frequency_limiter.as_deref() {
            Some("db") => {
                if let Some(db) = server.database.clone() {
                    let l = crate::call::policy::DbFrequencyLimiter::new(db);
                    let l_clone = l.clone();
                    let token = server.cancel_token.child_token();
                    crate::utils::spawn(async move {
                        l_clone.run_cleanup_loop(token).await;
                    });
                    Some(l)
                } else {
                    warn!("Frequency limiter configured as 'db' but no database connection available. Falling back to in-memory.");
                    let l = crate::call::policy::InMemoryFrequencyLimiter::new();
                    let l_clone = l.clone();
                    let token = server.cancel_token.child_token();
                    crate::utils::spawn(async move {
                        l_clone.run_cleanup_loop(token).await;
                    });
                    Some(l)
                }
            }
            Some(_) => {
                let l = crate::call::policy::InMemoryFrequencyLimiter::new();
                let l_clone = l.clone();
                let token = server.cancel_token.child_token();
                crate::utils::spawn(async move {
                    l_clone.run_cleanup_loop(token).await;
                });
                Some(l)
            }
            None => None,
        });

        if let Some(limiter) = limiter {
            routing_state.policy_guard =
                Some(Arc::new(crate::call::policy::PolicyGuard::new(limiter)));
        }

        let routing_state = Arc::new(routing_state);
        // Share the routing state with the server so app/transfer/RWI-originated
        // legs routed via `route_outbound_leg` use the same round-robin counters
        // and policy guard as the inbound path.
        *server.routing_state.write() = routing_state.clone();

        let inner = Arc::new(CallModuleInner {
            server,
            dialog_layer,
            routing_state,
        });
        Self { inner }
    }

    /// Session id for an inbound INVITE — the single seam `default_resolve`
    /// resolves every inbound call through.
    ///
    /// Cluster child legs of an existing logical call (queue dispatch,
    /// consult, transfer — including RE-DIAL rounds whose wire Call-ID carries
    /// the `-r{n}` suffix) adopt the root session id their peer declares on
    /// the wire, so the agent-answered session keeps the caller's `call_id`
    /// and every event / CDR of the logical call stays on one id. Everything
    /// else keeps the legacy derivation: reuse the Call-ID when it is
    /// id-shaped (unless `session_id_inherit_callid` is disabled), else a
    /// fresh id; plain P2P internal calls keep the raw Call-ID verbatim.
    pub(crate) async fn resolve_inbound_session_id(
        server: &SipServerRef,
        cookie: &TransactionCookie,
        original: &rsipstack::sip::Request,
        dialog_id: &str,
        session_id_enabled: bool,
    ) -> (String, Option<TrunkReentryCorrelation>) {
        if let Some(root) = Self::inherited_child_session_id(server, cookie, original) {
            return (root, None);
        }
        if !session_id_enabled {
            return (dialog_id.to_string(), None);
        }

        if let Some(root) = Self::trunk_correlation(server, cookie, original) {
            let live_on_node = server.active_call_registry.get(&root).is_some();
            let root_available = !live_on_node
                && matches!(server.session_registry.lookup_owner_checked(&root).await, Ok(None));
            if root_available {
                return (root, None);
            }
            return Self::split_trunk_id(server, root, dialog_id, live_on_node);
        }
        (crate::call::session_id::derive_from_call_id(dialog_id), None)
    }

    fn trunk_correlation(
        server: &SipServerRef,
        cookie: &TransactionCookie,
        request: &rsipstack::sip::Request,
    ) -> Option<String> {
        let trunk = cookie.get_extension::<TrunkContext>()?;
        let name = server.data_context.session_id_header_for(Some(&trunk.name))?;
        crate::call::session_id::extract_from_source_header(request, &name)
    }

    fn split_trunk_id(
        server: &SipServerRef,
        root: String,
        dialog_id: &str,
        live_on_node: bool,
    ) -> (String, Option<TrunkReentryCorrelation>) {
        let adopt = server.proxy_config.load().session_id_live_reentry_adopt;
        let call_id = if adopt {
            crate::call::session_id::generate()
        } else {
            let derived = crate::call::session_id::derive_from_call_id(dialog_id);
            if derived == root {
                crate::call::session_id::generate()
            } else {
                derived
            }
        };
        if adopt {
            let message = if live_on_node {
                "trunk correlation id live on this node; adopting as the same logical call re-entering"
            } else {
                "trunk correlation id could not be claimed; retaining it as the logical session ID"
            };
            info!(%call_id, session_id = %root, "{message}");
            // Explicit re-bind record: root adopted onto a fresh session id.
            info!(
                target: "call.leg",
                event = "leg_rebind",
                session_id = %call_id,
                root = %root,
                "session re-bound to the adopted logical call root"
            );
            (call_id, Some(TrunkReentryCorrelation(root)))
        } else {
            let message = if live_on_node {
                "trunk correlation id already live on this node; keeping a unique session id (session_id_live_reentry_adopt = false)"
            } else {
                "trunk correlation id could not be claimed; keeping a unique session id (session_id_live_reentry_adopt = false)"
            };
            warn!(%call_id, session_id = %call_id, correlation_id = %root, "{message}");
            (call_id, None)
        }
    }

    async fn claim_trunk_primary(
        server: &SipServerRef,
        call_id: &str,
        caller: String,
        callee: String,
        direction: DialDirection,
    ) -> Option<Arc<TrunkPrimaryRegistration>> {
        let local = server.active_call_registry.claim_pending_id(call_id)?;
        let info = crate::call::runtime::SessionInfo {
            call_id: call_id.to_owned(),
            node_id: server
                .cluster_self_addr
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "local".to_string()),
            caller,
            callee,
            direction: direction.to_string(),
            target_session_id: None,
            started_at: chrono::Utc::now(),
        };
        let owner = match crate::call::runtime::SessionGuard::claim(
            server.session_registry.clone(), info,
        )
        .await
        {
            Ok(owner) => owner?,
            Err(error) => {
                warn!(%call_id, session_id = %call_id, %error, "Could not claim inbound trunk session ID");
                return None;
            }
        };
        Some(Arc::new(TrunkPrimaryRegistration {
            call_id: call_id.to_owned(),
            record_id: format!("cdr-{}", uuid::Uuid::new_v4().simple()),
            owner: parking_lot::Mutex::new(Some((local, owner))),
        }))
    }

    /// Root id a CLUSTER PEER declares for a child leg of an existing logical
    /// call: a CC UUI `leg=` intent (`agent` / `consult` / `transfer`) plus
    /// the root id on the `Session-ID` header (UUI data fallback).
    ///
    /// Why: the FIRST agent-facing leg dials with the root id as its wire
    /// Call-ID, so Call-ID derivation lands on it. Every later leg of the
    /// same logical call must NOT reuse a Call-ID the phone may have already
    /// declined — it dials `{root}-r{n}`, which `derive_from_call_id` cannot
    /// normalize, and the child session used to fall back to a fresh id (the
    /// "sessionid changed when the agent picked up" divergence). The
    /// Session-ID header / UUI are explicit correlation channels that survive
    /// the re-dial, so adoption restores one id across the whole logical
    /// call.
    ///
    /// `None` → legacy derivation: non-peer sources (an external PBX planting
    /// the headers must not merge calls), INVITEs without a CC leg intent,
    /// and the parallel-leg case where a live local session already holds the
    /// root id (parallel agent legs on one node must not collapse into one
    /// id; they still correlate through the enriched `session_id`).
    fn inherited_child_session_id(
        server: &SipServerRef,
        cookie: &TransactionCookie,
        original: &rsipstack::sip::Request,
    ) -> Option<String> {
        if !crate::proxy::proxy_call::sip_session::SipSession::from_cluster_peer(server, cookie) {
            return None;
        }
        let cc_uui = crate::call::uui::extract_cc_uui(&original.headers)?;
        // A declared dial intent marks this INVITE as a child leg of an
        // existing logical call — the same trust seam `SipSession::new_inner`
        // uses for `child_leg_role`.
        cc_uui
            .leg
            .as_deref()
            .filter(|leg| crate::call::uui::is_known_leg_role(leg))?;
        let root = crate::call::session_id::extract_inherited(original)
            .or_else(|| crate::call::session_id::normalize_inherited(&cc_uui.session_id))
            // Peer-trusted seam: a peer may dispatch a child leg of a call
            // whose root is a CUSTOM correlation string (trunk-level
            // `session_id_header`) — the bounded charset keeps it wire-safe.
            // The standard `Session-ID` header channel stays hex-gated.
            .or_else(|| crate::call::session_id::normalize_custom(&cc_uui.session_id))?;
        if let Some(logical_root) = crate::call::session_id::extract_peer_reentry_root(original)
            && crate::call::session_id::reentry_marker_means_split(
                cc_uui.leg.as_deref(),
                &root,
                &logical_root,
            )
        {
            return Some(crate::call::session_id::generate());
        }
        if server.active_call_registry.get(&root).is_some() {
            debug!(
                root = %root,
                "child-leg root id already live on this node; keeping a unique session id"
            );
            return None;
        }
        info!(
            root = %root,
            "inbound cluster child leg adopts the root session id"
        );
        Some(root)
    }

    async fn default_resolve(
        &self,
        original: &rsipstack::sip::Request,
        route_invite: Box<dyn RouteInvite>,
        caller: &SipUser,
        cookie: &TransactionCookie,
    ) -> Result<Dialplan, RouteError> {
        let callee_uri = resolve_callee_uri(original).map_err(|e| {
            RouteError::from((e, None)).with_code(&crate::proxy::error_catalog::CALLEE_URI_INVALID)
        })?;
        // dial-time exclusion: a help/consult dial (the INVITE carries the RFC 7433
        // `leg=consult` UUI) to an agent in break (Away) or after-call work (Wrapup)
        // is refused — the helpdesk requires the consult target to be
        // dispatchable (production 2026-11-16: 1001 consulted 1002 while
        // 1002 was in wrapup; the wrapup agent got rung). The INVITE is
        // rejected and the caller's client surfaces the consult failure.
        if let Some(cc_uui) = crate::call::uui::extract_cc_uui(&original.headers)
            && cc_uui.leg.as_deref() == Some("consult")
            && let Some(agent_registry) = self.inner.server.agent_registry.as_ref()
            && let Some(user) = callee_uri.user().map(|u| u.to_string())
            && let Some(agent_id) = agent_registry.unavailable_transfer_target(&user).await
        {
            warn!(callee = %user, target_agent = %agent_id,
                "consult target is on break/after-call work — refusing the consult dial (consulted agents must not be dialed)");
            return Err(RouteError::from((
                anyhow::anyhow!("consult target is on break or after-call work"),
                None,
            ))
            .with_code(&crate::proxy::error_catalog::CALLEE_OFFLINE));
        }
        let callee_realm = callee_uri.host().to_string();

        let dialog_id = original
            .call_id_header()
            .map_err(|e| {
                RouteError::from((anyhow::anyhow!(e), None))
                    .with_code(&crate::proxy::error_catalog::MISSING_CALL_ID)
            })?
            .value();

        let media_config = {
            let rtp = self.inner.server.rtp_config.load();
            let proxy_mode = **self.inner.server.media_proxy.load();
            MediaConfig::new()
                .with_proxy_mode(proxy_mode)
                .with_external_ip(rtp.external_ip.clone())
                .with_bind_ip(rtp.bind_ip.clone())
                .with_rtp_start_port(rtp.start_port)
                .with_rtp_end_port(rtp.end_port)
                .with_webrtc_start_port(rtp.webrtc_start_port)
                .with_webrtc_end_port(rtp.webrtc_end_port)
                .with_ice_servers(rtp.ice_servers.clone())
                .with_enable_latching(self.inner.server.proxy_config.load().enable_latching)
                .with_probation_max_packets(
                    self.inner
                        .server
                        .proxy_config
                        .load()
                        .latching_probation_max_packets,
                )
                .with_comfort_noise(rtp.comfort_noise, rtp.comfort_noise_level_db)
                .with_ice_lite(rtp.ice_lite || caller.ice_lite)
                .with_relay_ready_timeout_secs(rtp.relay_ready_timeout_secs)
                .with_stall_detect_secs(rtp.stall_detect_secs)
                .with_media_trace_interval_secs(rtp.media_trace_interval_secs)
                .with_quality_stats(rtp.quality_stats.clone())
                .with_volume_stats(rtp.volume_stats.clone())
        };

        // Direction classification — 3 clean layers:
        // 1. Authenticated local user -> Internal (callee local/cluster) or Outbound.
        // 2. Recognized trunk         -> Inbound.
        // 3. Unauthenticated fallback -> From/To realms (cluster peers, guests, 403 open-relay).
        let is_from_trunk = cookie.get_extension::<TrunkContext>().is_some();
        let auth_realm = cookie
            .get_user()
            .and_then(|u| u.realm)
            .or_else(|| caller.realm.clone());
        let caller_is_authenticated_user = cookie
            .get_extension::<crate::call::cookie::AuthenticatedSipUser>()
            .is_some()
            && self
                .inner
                .server
                .user_backend
                .get_user(caller.username.as_str(), auth_realm.as_deref(), Some(original))
                .await
                .map(|user| user.is_some_and(|u| u.enabled))
                .unwrap_or(false);
        let caller_is_same_realm = self
            .inner
            .server
            .is_same_realm(caller.realm.as_deref().unwrap_or(""))
            .await;
        let callee_is_same_realm = self.inner.server.is_same_realm(&callee_realm).await;

        let (callee_is_local_user, callee_display) = if caller_is_authenticated_user
            || (!is_from_trunk && caller_is_same_realm && callee_is_same_realm)
        {
            match self
                .inner
                .server
                .user_backend
                .get_user(
                    callee_uri.user().unwrap_or_default(),
                    Some(&callee_realm),
                    Some(original),
                )
                .await
            {
                Ok(Some(user)) => (true, user.display_name),
                Ok(None) | Err(crate::proxy::auth::AuthError::NotFound) => {
                    let in_cluster = matches!(
                        self.inner.server.locator.lookup(&callee_uri).await,
                        Ok(locs) if !locs.is_empty()
                    );
                    (in_cluster, None)
                }
                Err(_) => (true, None),
            }
        } else {
            (false, None)
        };
        let direction = dial_direction_from(
            caller_is_authenticated_user,
            callee_is_local_user,
            caller_is_same_realm,
            callee_is_same_realm,
            is_from_trunk,
        );
        let Some(direction) = direction else {
            warn!(dialog_id, caller_realm = ?caller.realm, callee_realm, "Both caller and callee are external realm, reject");
            return Err(RouteError::from((
                anyhow::anyhow!("Both caller and callee are external realm"),
                Some(rsipstack::sip::StatusCode::Forbidden),
            ))
            .with_code(&crate::proxy::error_catalog::EXTERNAL_REALM_BOTH));
        };
        if let Some(display_name) = callee_display {
            cookie.insert_extension(CalleeDisplayName(display_name));
        }

        let mut locs = vec![Location {
            aor: callee_uri.clone(),
            ..Default::default()
        }];
        let mut internal_lookup_empty = false;

        let callee_forwarding = self
            .resolve_callee_user(original)
            .await
            .ok()
            .flatten()
            .and_then(|callee| callee.forwarding_config());

        let always_forwarding = matches!(
            callee_forwarding.as_ref().map(|cfg| &cfg.mode),
            Some(crate::call::CallForwardingMode::Always)
        );

        let mut forced_forward: Option<InviteOption> = None;
        let mut forced_pending_queue: Option<crate::call::QueuePlan> = None;
        let mut forced_pending_app: Option<(String, Option<serde_json::Value>, bool)> = None;
        let mut forced_route_point: Option<String> = None;

        if let Some(config) = callee_forwarding.as_ref()
            && matches!(config.mode, crate::call::CallForwardingMode::Always)
        {
            match &config.endpoint {
                crate::call::TransferEndpoint::Uri(uri) => {
                    let realm = self.inner.server.proxy_config.load().select_realm("");
                    let normalized = crate::call::build_sip_uri(uri, &realm);
                    let forwarded_uri = rsipstack::sip::Uri::try_from(normalized.as_str())
                        .map_err(|e| {
                            RouteError::from((
                                anyhow!("invalid always-forwarding target '{}': {}", uri, e),
                                Some(rsipstack::sip::StatusCode::ServerInternalError),
                            ))
                            .with_code(&crate::proxy::error_catalog::ALWAYS_FWD_URI_INVALID)
                        })?;
                    forced_forward = Some(InviteOption {
                        callee: forwarded_uri,
                        ..Default::default()
                    });
                }
                crate::call::TransferEndpoint::Queue(queue_ref) => {
                    let reference = queue_ref.trim();
                    if reference.is_empty() {
                        return Err(RouteError::from((
                            anyhow!("always-forwarding queue reference is empty"),
                            Some(rsipstack::sip::StatusCode::ServerInternalError),
                        ))
                        .with_code(&crate::proxy::error_catalog::ALWAYS_FWD_QUEUE_EMPTY));
                    }
                    let lookup_ref = if reference.chars().all(|c| c.is_ascii_digit()) {
                        format!("db-{}", reference)
                    } else {
                        reference.to_string()
                    };
                    let queue_cfg = self
                        .inner
                        .server
                        .data_context
                        .resolve_queue_config(lookup_ref.as_str())
                        .await
                        .map_err(|e| {
                            RouteError::from((
                                anyhow!(
                                    "failed to resolve always-forwarding queue '{}': {}",
                                    reference,
                                    e
                                ),
                                Some(rsipstack::sip::StatusCode::ServerInternalError),
                            ))
                            .with_code(&crate::proxy::error_catalog::ALWAYS_FWD_QUEUE_RESOLVE)
                        })?
                        .ok_or_else(|| {
                            RouteError::from((
                                anyhow!("always-forwarding queue '{}' not found", reference),
                                Some(rsipstack::sip::StatusCode::TemporarilyUnavailable),
                            ))
                            .with_code(&crate::proxy::error_catalog::ALWAYS_FWD_QUEUE_NOT_FOUND)
                        })?;

                    let mut queue_plan = queue_cfg.to_queue_plan().map_err(|e| {
                        RouteError::from((
                            anyhow!(
                                "failed to build always-forwarding queue plan '{}': {}",
                                reference,
                                e
                            ),
                            Some(rsipstack::sip::StatusCode::ServerInternalError),
                        ))
                        .with_code(&crate::proxy::error_catalog::ALWAYS_FWD_QUEUE_BUILD)
                    })?;
                    if queue_plan.label.is_none() {
                        queue_plan.label = Some(reference.to_string());
                    }
                    forced_pending_queue = Some(queue_plan);
                }
                crate::call::TransferEndpoint::RoutePoint(route_point) => {
                    forced_route_point = Some(route_point.clone());
                }
                crate::call::TransferEndpoint::Ivr(ivr_name) => {
                    let name = ivr_name.trim();
                    if name.is_empty() {
                        return Err(RouteError::from((
                            anyhow!("always-forwarding IVR name is empty"),
                            Some(rsipstack::sip::StatusCode::ServerInternalError),
                        ))
                        .with_code(&crate::proxy::error_catalog::ALWAYS_FWD_IVR_EMPTY));
                    }
                    let ivr_file = self.inner.server.data_context.resolve_ivr_file(name).await;
                    forced_pending_app = Some((
                        "ivr".to_string(),
                        Some(serde_json::json!({ "file": ivr_file })),
                        true,
                    ));
                }
                crate::call::TransferEndpoint::Voicemail(ext) => {
                    let extension = ext.trim();
                    if extension.is_empty() {
                        return Err(RouteError::from((
                            anyhow!("always-forwarding voicemail extension is empty"),
                            Some(rsipstack::sip::StatusCode::ServerInternalError),
                        ))
                        .with_code(&crate::proxy::error_catalog::ALWAYS_FWD_VOICEMAIL_EMPTY));
                    }
                    forced_pending_app = Some((
                        "voicemail".to_string(),
                        Some(serde_json::json!({ "extension": extension })),
                        true,
                    ));
                }
                crate::call::TransferEndpoint::Conference(id) => {
                    let conf_id = id.trim();
                    if conf_id.is_empty() {
                        return Err(RouteError::from((
                            anyhow!("always-forwarding conference id is empty"),
                            Some(rsipstack::sip::StatusCode::ServerInternalError),
                        ))
                        .with_code(&crate::proxy::error_catalog::ALWAYS_FWD_CONFERENCE_EMPTY));
                    }
                    forced_pending_app = Some((
                        "conference".to_string(),
                        Some(serde_json::json!({ "id": conf_id })),
                        true,
                    ));
                }
                crate::call::TransferEndpoint::Realtime(preset) => {
                    let preset_name = preset.trim();
                    if preset_name.is_empty() {
                        return Err(RouteError::from((
                            anyhow!("always-forwarding realtime preset name is empty"),
                            Some(rsipstack::sip::StatusCode::ServerInternalError),
                        ))
                        .with_code(&crate::proxy::error_catalog::ALWAYS_FWD_REALTIME_EMPTY));
                    }
                    forced_pending_app = Some((
                        "realtime".to_string(),
                        Some(serde_json::json!({ "preset": preset_name })),
                        true,
                    ));
                }
            }
        }

        if callee_is_same_realm && !always_forwarding {
            let call_id = original
                .call_id_header()
                .map(|h| h.value().to_string())
                .unwrap_or_default();
            match self.inner.server.locator.lookup(&callee_uri).await {
                Ok(mut results) => {
                    // A hop addressed to a registration's home node is terminal:
                    // do not fork shared contacts back to another cluster node.
                    //
                    // But an empty local set must NOT be treated as offline: the
                    // callee may be homed on a peer node (client dials its own
                    // registrar while the callee registered on a sibling). In
                    // that case keep the peer-owned locations so the hop can be
                    // forwarded cross-node instead of 480 "target user offline".
                    if let Some(home) = self.inner.server.cluster_self_addr.as_ref()
                        && callee_uri.host_with_port == home.addr
                    {
                        let local: Vec<_> = results
                            .iter()
                            .filter(|location| {
                                location
                                    .home_proxy
                                    .as_ref()
                                    .is_none_or(|owner| owner.addr == home.addr)
                            })
                            .cloned()
                            .collect();
                        if !local.is_empty() {
                            results = local;
                        }
                    }
                    internal_lookup_empty = results.is_empty();
                    if internal_lookup_empty {
                        // NB: an empty locator result is NOT a failure yet — a
                        // route/dialplan inspector may still handle the call.
                        // The terminal offline decision emits
                        // `proxy.callee_offline` (see CalleeOfflineMarker).
                        locs.clear();
                        warn!(
                            callee_uri = %callee_uri,
                            callee_realm = %callee_realm,
                            caller_realm = ?caller.realm,
                            "locator lookup returned empty results for same-realm callee"
                        );
                    } else {
                        // Keep locator-provided target metadata
                        // (destination/home_proxy/path/etc.) so SipSession can
                        // route cross-node calls via remote home_proxy.
                        locs = results;
                    }
                }
                Err(e) => {
                    crate::call_errors::emit_call_error(
                        self.inner.server.rwi_gateway.as_ref(),
                        &call_id,
                        "locator",
                        &crate::proxy::locator_error_catalog::LOOKUP_FAILED,
                        Some(serde_json::json!({
                            "callee": callee_uri.to_string(),
                            "error": e.to_string(),
                        })),
                    );
                }
            }
        }

        let caller_uri = match caller.from.as_ref() {
            Some(uri) => uri.clone(),
            None => original
                .from_header()
                .map_err(|e| {
                    RouteError::from((anyhow::anyhow!(e), None))
                        .with_code(&crate::proxy::error_catalog::FROM_HEADER_PARSE)
                })?
                .uri()
                .map_err(|e| {
                    RouteError::from((anyhow::anyhow!(e), None))
                        .with_code(&crate::proxy::error_catalog::FROM_HEADER_PARSE)
                })?,
        };

        let mut route_option = InviteOption {
            callee: callee_uri.clone(),
            caller: caller_uri.clone(),
            contact: caller_uri.clone(),
            ..Default::default()
        };
        let mut route_origin = None;
        if let Some(route_point) = forced_route_point.as_deref() {
            let target = crate::call::build_sip_uri(route_point, &callee_realm);
            let target_uri = rsipstack::sip::Uri::try_from(target.as_str()).map_err(|e| {
                RouteError::from((
                    anyhow!(
                        "invalid always-forwarding route point '{}': {}",
                        route_point,
                        e
                    ),
                    Some(rsipstack::sip::StatusCode::ServerInternalError),
                ))
                .with_code(&crate::proxy::error_catalog::ALWAYS_FWD_URI_INVALID)
            })?;
            route_option.callee = target_uri.clone();

            // Route points are new routing identities, so every matcher view must see the target.
            let mut synthetic_origin = original.clone();
            synthetic_origin.uri = target_uri.clone();
            synthetic_origin
                .headers
                .retain(|header| !matches!(header, rsipstack::sip::Header::To(_)));
            synthetic_origin.headers.push(
                rsipstack::sip::typed::To {
                    display_name: None,
                    uri: target_uri,
                    params: vec![],
                }
                .into(),
            );
            route_origin = Some(synthetic_origin);
        }

        let mut routed_headers: Option<Vec<rsipstack::sip::Header>> = None;
        let (routed_forward, pending_queue, pending_app, dialplan_hints) =
            if always_forwarding && forced_route_point.is_none() {
                (
                    forced_forward,
                    forced_pending_queue,
                    forced_pending_app,
                    None,
                )
            } else {
                let mut route_outcome = route_invite
                    .route_invite(
                        route_option,
                        route_origin.as_ref().unwrap_or(original),
                        &direction,
                        cookie,
                    )
                    .await
                    .map_err(|e| {
                        RouteError::from((
                            anyhow::anyhow!(e),
                            Some(rsipstack::sip::StatusCode::ServerInternalError),
                        ))
                        .with_code(&crate::proxy::error_catalog::ROUTE_RESOLUTION_ERROR)
                    })?;

                if forced_route_point.is_some()
                    && !matches!(
                        &route_outcome,
                        RouteResult::Application { .. } | RouteResult::Abort(_, _)
                    )
                {
                    // Rejecting a non-application result must release policy slots acquired by routing.
                    let hints = match &mut route_outcome {
                        RouteResult::Queue { hints, .. }
                        | RouteResult::Forward(_, hints)
                        | RouteResult::NotHandled(_, hints) => hints.as_mut(),
                        _ => None,
                    };
                    if let Some(hints) = hints {
                        if let Some(guard) = self.inner.routing_state.policy_guard.as_ref() {
                            crate::call::policy::PolicyGuard::release_concurrency_holds(
                                &hints.concurrency_holds,
                                guard.limiter().as_ref(),
                            )
                            .await;
                        }
                        hints.concurrency_holds.clear();
                    }
                    return Err(RouteError::from((
                        anyhow!("always-forwarding route point did not resolve to an application"),
                        Some(rsipstack::sip::StatusCode::ServerInternalError),
                    ))
                    .with_code(&crate::proxy::error_catalog::ROUTE_RESOLUTION_ERROR));
                }

                match route_outcome {
                    RouteResult::Queue { queue, hints, .. } => (None, Some(queue), None, hints),
                    RouteResult::Forward(option, hints) => (Some(option), None, None, hints),
                    RouteResult::NotHandled(_, hints) => (None, None, None, hints),
                    RouteResult::Abort(code, reason) => {
                        let err =
                            anyhow::anyhow!(reason.unwrap_or_else(|| "route aborted".to_string()));
                        return Err(RouteError::from((err, Some(code)))
                            .with_code(&crate::proxy::error_catalog::ROUTE_ABORTED));
                    }
                    RouteResult::Application {
                        option,
                        app_name,
                        app_params,
                        auto_answer,
                        hints,
                    } => {
                        routed_headers = option.headers;
                        (None, None, Some((app_name, app_params, auto_answer)), hints)
                    }
                }
            };

        let queue_targets = pending_queue
            .as_ref()
            .and_then(|plan| plan.dial_strategy.clone());
        let targets = if pending_app.is_some() {
            DialStrategy::Sequential(vec![])
        } else if let Some(queue_targets) = queue_targets {
            queue_targets
        } else if let Some(option) = routed_forward.as_ref() {
            let target = Location {
                aor: option.callee.clone(),
                destination: option.destination.clone(),
                credential: option.credential.clone(),
                headers: option.headers.clone(),
                contact_raw: Some(option.callee.to_string()),
                ..Default::default()
            };
            // A dest-less forward route that did not rewrite the callee (e.g.
            // a per-extension route carrying only `[busy_wait]`) targets a
            // same-realm extension. Prefer the locator's registered contacts
            // over the bare AOR so the INVITE goes straight to the endpoint
            // instead of looping back through the proxy.
            let unchanged_callee = option.callee == callee_uri;
            if option.destination.is_none()
                && unchanged_callee
                && callee_is_same_realm
                && !locs.is_empty()
            {
                resolve_unhandled_targets(
                    callee_is_same_realm,
                    false,
                    locs,
                    self.inner.server.proxy_config.load().parallel_fork,
                )?
            } else {
                DialStrategy::Sequential(vec![target])
            }
        } else {
            resolve_unhandled_targets(
                callee_is_same_realm,
                internal_lookup_empty,
                locs,
                self.inner.server.proxy_config.load().parallel_fork,
            )?
        };
        let recording = self
            .inner
            .server
            .proxy_config
            .load()
            .recording
            .as_ref()
            .map(|r| r.new_recording_config())
            .unwrap_or_default();

        // Global session id: use the Call-ID when id-shaped (unless
        // `session_id_inherit_callid` is disabled), else a fresh id. Plain
        // P2P extension dialling keeps the raw Call-ID — no Session-ID is
        // generated or injected for those calls. Cross-node/cross-entity
        // root inheritance happens later in the session constructor via the
        // Session-ID header (UUI fallback), so this leg id stays unique per
        // node (cluster session registry keys on it).
        let session_id_enabled = !(direction == DialDirection::Internal
            && pending_app.is_none()
            && pending_queue.is_none()
            && routed_forward.is_none());
        let (mut session_id, mut correlation) = Self::resolve_inbound_session_id(
            &self.inner.server,
            cookie,
            original,
            &dialog_id,
            session_id_enabled,
        )
        .await;
        let mut primary_registration = None;
        if session_id_enabled
            && correlation.is_none()
            && Self::trunk_correlation(&self.inner.server, cookie, original).as_deref()
                == Some(session_id.as_str())
        {
            primary_registration = Self::claim_trunk_primary(
                &self.inner.server,
                &session_id,
                caller_uri.to_string(),
                callee_uri.to_string(),
                direction,
            )
            .await;
            if primary_registration.is_none() {
                (session_id, correlation) =
                    Self::split_trunk_id(&self.inner.server, session_id, &dialog_id, false);
            }
        }
        let mut dialplan = Dialplan::new(session_id.clone(), original.clone(), direction)
            .with_session_id_enabled(session_id_enabled)
            .with_caller(
                routed_forward
                    .as_ref()
                    .map(|option| option.caller.clone())
                    .unwrap_or(caller_uri),
            )
            .with_media(media_config)
            .with_recording(recording)
            .with_route_invite(route_invite)
            .with_passthrough_failure(self.inner.server.proxy_config.load().passthrough_failure);
        if let Some(correlation) = correlation {
            dialplan.extensions.insert(correlation);
        }
        if let Some(registration) = primary_registration {
            dialplan.extensions.insert(registration);
        }

        // Cluster child legs (the peer declared the root id and this node
        // adopted it) keep their quality inspection on the ROOT session at
        // the dispatching node — see [`crate::call::cookie::ClusterChildLeg`].
        if Self::inherited_child_session_id(&self.inner.server, cookie, original).is_some() {
            dialplan.extensions.insert(crate::call::cookie::ClusterChildLeg);
        }

        // Resolve the original-header passthrough rule for the (direct) callee
        // target(s) before moving `targets` into the dialplan. Internal
        // destinations (same realm / registered / home proxy) always
        // passthrough custom headers; external destinations use the destination
        // trunk's `header_passthrough` config (a trunk without one forwards no
        // custom headers). App/queue flows resolve their targets later inside
        // the session, so those legs rely on the per-target fallback in
        // `build_target_invite_option`.
        let header_passthrough = {
            let locs: Vec<&Location> = match &targets {
                DialStrategy::Sequential(l) | DialStrategy::Parallel(l) => l.iter().collect(),
            };
            let internal = callee_is_same_realm
                || locs
                    .iter()
                    .any(|t| t.registered_aor.is_some() || t.home_proxy.is_some());
            if internal {
                Some(crate::proxy::routing::HeaderPassthrough::all())
            } else if let Some(target) = locs.first().copied() {
                let trunk_dest = dialplan_hints.as_ref().and_then(|h| {
                    h.extensions
                        .get::<crate::call::OutboundTrunkContext>()
                        .and_then(|ctx| ctx.dest.clone())
                });
                self.inner
                    .server
                    .header_passthrough_for(
                        target,
                        false,
                        &original.uri,
                        trunk_dest.as_deref(),
                    )
                    .await
            } else {
                None
            }
        };
        dialplan.header_passthrough = header_passthrough;

        if let Some((app_name, app_params, auto_answer)) = pending_app {
            dialplan = dialplan.with_application(app_name, app_params, auto_answer);
            dialplan.routed_headers = routed_headers;
        } else if let Some(queue) = pending_queue {
            dialplan = dialplan.with_queue(queue);
        } else {
            dialplan = dialplan.with_targets(targets);
        }

        let trunk_codecs = cookie
            .get_extension::<TrunkContext>()
            .and_then(|ctx| {
                self.inner
                    .server
                    .data_context
                    .get_trunk(&ctx.name)
                    .map(|trunk| trunk.codec)
            })
            .filter(|codecs| !codecs.is_empty());
        let fallback_codecs = {
            let cfg = self.inner.server.proxy_config.load();
            trunk_codecs
                .as_ref()
                .cloned()
                .or_else(|| cfg.audio_codecs.clone())
        };

        // Failure-tone audio profile: the global `[proxy.audio_profile]`
        // profile (or built-in tones when the table is absent) is the base for
        // every call. An explicitly declared empty table disables the built-in
        // tones. A per-trunk `ringback` (carried in `hints`) overrides fields.
        let mut audio_profile = self
            .inner
            .server
            .proxy_config
            .load()
            .audio_profile
            .clone()
            .unwrap_or_else(crate::proxy::routing::RingbackAudio::builtin_defaults);

        if let Some(mut hints) = dialplan_hints {
            let mut recording_policy = hints.recording.take();
            if let Some(enabled) = hints.enable_recording {
                recording_policy
                    .get_or_insert_with(RecordingPolicy::default)
                    .enabled = Some(enabled);
            }
            if let Some(policy) = recording_policy {
                dialplan.recording = policy.new_recording_config();
                dialplan.recording_policy = Some(policy);
            }
            if let Some(bypass) = hints.bypass_media
                && bypass
            {
                dialplan.media.proxy_mode = crate::config::MediaProxyMode::Bypass;
            }
            if let Some(media_mode) = hints.media_mode {
                dialplan.media.proxy_mode = media_mode;
            }
            if let Some(video_policy) = hints.video_policy {
                dialplan.media.video_policy = Some(video_policy);
            }
            if let Some(profile_id) = hints.network_profile_id.as_deref() {
                if let Some(profile) = self
                    .inner
                    .server
                    .network_profile(profile_id)
                    .or_else(|| Some(self.inner.server.default_network_profile()))
                {
                    self.inner
                        .server
                        .apply_network_profile_to_media(&profile, &mut dialplan.media);
                }
            }
            // Per-trunk external_ip / bind_ip overrides the profile/global value.
            if let Some(external_ip) = hints.external_ip.take() {
                dialplan.media.external_ip = Some(external_ip);
            }
            if let Some(bind_ip) = hints.bind_ip.take() {
                dialplan.media.bind_ip = Some(bind_ip);
            }
            // Per-trunk ice_lite: Some(true)/Some(false) override both the
            // global default and the per-extension `;+sip.ice` detection
            // (applied earlier, before this hints block).
            if let Some(ice_lite) = hints.ice_lite.take() {
                dialplan.media.ice_lite = ice_lite;
            }
            if let Some(max_duration) = hints.max_duration {
                dialplan.max_call_duration = Some(max_duration);
            }
            if hints.max_ring_time.is_some() {
                dialplan.max_ring_time = hints.max_ring_time;
            }
            if let Some(enable_sipflow) = hints.enable_sipflow {
                dialplan.enable_sipflow = enable_sipflow;
            }
            if hints.disable_ice_servers == Some(true) {
                dialplan.media.ice_servers = None;
            }
            apply_allowed_codecs(
                &mut dialplan,
                hints.allow_codecs.as_deref(),
                fallback_codecs.as_deref(),
            );
            if let Some(ringback) = hints.ringback.take() {
                audio_profile.merge_from(ringback);
            }
            if let Some(busy_wait) = hints.busy_wait.take() {
                dialplan.busy_wait = Some(busy_wait.to_plan());
            }
            dialplan
                .extensions
                .extend(std::mem::take(&mut hints.extensions));
            *dialplan.concurrency_holds.lock() = std::mem::take(&mut hints.concurrency_holds);
            dialplan.concurrent_call_lease = hints.concurrent_call_lease;
        } else {
            apply_allowed_codecs(&mut dialplan, None, fallback_codecs.as_deref());
        }

        dialplan.audio_profile = Some(audio_profile);

        if callee_is_same_realm && internal_lookup_empty {
            dialplan.extensions.insert(CalleeOfflineMarker);
        }

        Ok(dialplan)
    }

    fn apply_recording_policy(&self, mut dialplan: Dialplan, caller: &SipUser) -> Dialplan {
        let policy = match dialplan.recording_policy.as_ref() {
            Some(overrides) => {
                let mut merged = self
                    .inner
                    .server
                    .proxy_config
                    .load()
                    .recording
                    .as_ref()
                    .cloned()
                    .unwrap_or_else(|| overrides.clone());

                if overrides.enabled.is_some() {
                    merged.enabled = overrides.enabled;
                }
                if overrides.recording_type.is_some() {
                    merged.recording_type = overrides.recording_type;
                }
                if !overrides.directions.is_empty() {
                    merged.directions = overrides.directions.clone();
                }
                if !overrides.caller_allow.is_empty() {
                    merged.caller_allow = overrides.caller_allow.clone();
                }
                if !overrides.caller_deny.is_empty() {
                    merged.caller_deny = overrides.caller_deny.clone();
                }
                if !overrides.callee_allow.is_empty() {
                    merged.callee_allow = overrides.callee_allow.clone();
                }
                if !overrides.callee_deny.is_empty() {
                    merged.callee_deny = overrides.callee_deny.clone();
                }
                if overrides.auto_start.is_some() {
                    merged.auto_start = overrides.auto_start;
                }
                if overrides.auto_start_at.is_some() {
                    merged.auto_start_at = overrides.auto_start_at;
                }
                if !overrides.auto_start_except.is_empty() {
                    merged.auto_start_except = overrides.auto_start_except.clone();
                }
                if overrides.filename_pattern.is_some() {
                    merged.filename_pattern = overrides.filename_pattern.clone();
                }
                if overrides.samplerate.is_some() {
                    merged.samplerate = overrides.samplerate;
                }
                if overrides.ptime.is_some() {
                    merged.ptime = overrides.ptime;
                }
                if overrides.stereo_swap.is_some() {
                    merged.stereo_swap = overrides.stereo_swap;
                }
                if overrides.stereo_mode.is_some() {
                    merged.stereo_mode = overrides.stereo_mode;
                }
                if overrides.path.is_some() {
                    merged.path = overrides.path.clone();
                }
                if overrides.url.is_some() {
                    merged.url = overrides.url.clone();
                }
                if overrides.headers.is_some() {
                    merged.headers = overrides.headers.clone();
                }
                if overrides.vendor.is_some() {
                    merged.vendor = overrides.vendor.clone();
                }
                if overrides.bucket.is_some() {
                    merged.bucket = overrides.bucket.clone();
                }
                if overrides.region.is_some() {
                    merged.region = overrides.region.clone();
                }
                if overrides.access_key.is_some() {
                    merged.access_key = overrides.access_key.clone();
                }
                if overrides.secret_key.is_some() {
                    merged.secret_key = overrides.secret_key.clone();
                }
                if overrides.endpoint.is_some() {
                    merged.endpoint = overrides.endpoint.clone();
                }
                if overrides.root.is_some() {
                    merged.root = overrides.root.clone();
                }
                if overrides.recording_type.is_some() {
                    merged.recording_type = overrides.recording_type;
                }
                // force_file is deprecated; still merged so
                // effective_recording_type() can apply the migration hint.
                if overrides.force_file.is_some() {
                    merged.force_file = overrides.force_file;
                }

                merged
            }
            None => match self.inner.server.recording_policy.load().as_ref() {
                Some(policy) => policy.clone(),
                None => return dialplan,
            },
        };
        if !policy.enabled.unwrap_or(false) {
            return dialplan;
        }

        if dialplan.recording.enabled && dialplan.recording.option.is_some() {
            return dialplan;
        }

        if !dialplan.recording.enabled {
            if !policy.directions.is_empty()
                && !policy
                    .directions
                    .iter()
                    .any(|direction| direction.matches(&dialplan.direction))
            {
                return dialplan;
            }

            let caller_identity = Self::caller_identity(caller);
            if Self::matches_any_pattern(&caller_identity, &policy.caller_deny) {
                return dialplan;
            }
            if !policy.caller_allow.is_empty()
                && !Self::matches_any_pattern(&caller_identity, &policy.caller_allow)
            {
                return dialplan;
            }

            let callee_identity = Self::callee_identity(&dialplan).unwrap_or_default();
            if Self::matches_any_pattern(&callee_identity, &policy.callee_deny) {
                return dialplan;
            }
            if !policy.callee_allow.is_empty()
                && !Self::matches_any_pattern(&callee_identity, &policy.callee_allow)
            {
                return dialplan;
            }
        }

        let caller_identity = Self::caller_identity(caller);
        let callee_identity = Self::callee_identity(&dialplan).unwrap_or_default();

        // Media destination is selected by `recording.type`:
        //   local|http|s3 → WAV file (+ [recording] upload)
        //   sipflow       → SipflowRecorder (+ [sipflow.upload].media)
        // SIP signalling always goes to [sipflow] when a backend is present.
        let recording_type = policy.effective_recording_type();
        let has_sipflow_backend = dialplan.enable_sipflow
            && self
                .inner
                .server
                .sip_flow
                .as_ref()
                .and_then(|sf| sf.backend())
                .is_some();

        if recording_type.is_file_media() {
            let recorder_option = match self.build_recorder_option(
                &dialplan,
                &policy,
                &caller_identity,
                &callee_identity,
            ) {
                Some(option) => option,
                None => return dialplan,
            };

            if let Some(existing) = dialplan.recording.option.as_mut() {
                if existing.recorder_file.is_empty() {
                    existing.recorder_file = recorder_option.recorder_file.clone();
                }
                existing.samplerate = existing.samplerate.or(recorder_option.samplerate);
                existing.ptime = existing.ptime.or(recorder_option.ptime);
                existing.stereo_swap = existing.stereo_swap.or(recorder_option.stereo_swap);
                existing.stereo_mode = existing.stereo_mode.or(recorder_option.stereo_mode);
            } else {
                dialplan.recording.option = Some(recorder_option);
            }
        } else if !has_sipflow_backend {
            warn!(
                session_id = dialplan.session_id.as_deref(),
                "recording.type=sipflow but no sipflow backend; media will not be captured"
            );
        }

        debug!(
            session_id = dialplan.session_id.as_deref(),
            caller = %caller_identity,
            callee = %callee_identity,
            ?recording_type,
            has_sipflow_backend,
            "recording policy enabled for dialplan"
        );

        dialplan.recording.enabled = true;
        dialplan.recording.auto_start = policy.auto_start.unwrap_or(true);
        dialplan.recording.auto_start_at = policy.auto_start_at.unwrap_or_default();
        dialplan.recording.recording_type = recording_type;
        dialplan
    }

    /// Resolve the callee's [`SipUser`] from the user backend.
    ///
    /// Returns `None` when the callee realm doesn't belong to this server or
    /// the user is not found.  The result is LRU-cached by the backend so
    /// repeated lookups within the same call leg are cheap.
    async fn resolve_callee_user(
        &self,
        request: &rsipstack::sip::Request,
    ) -> Result<Option<SipUser>> {
        let callee_uri = resolve_callee_uri(request)?;
        let callee_realm = callee_uri.host().to_string();
        if !self.inner.server.is_same_realm(&callee_realm).await {
            return Ok(None);
        }

        let username = callee_uri
            .user()
            .map(|u| u.to_string())
            .unwrap_or_default()
            .trim()
            .to_string();
        if username.is_empty() {
            return Ok(None);
        }

        self.inner
            .server
            .user_backend
            .get_user(username.as_str(), Some(&callee_realm), Some(request))
            .await
            .map_err(Into::into)
    }

    fn matches_any_pattern(value: &str, patterns: &[String]) -> bool {
        patterns
            .iter()
            .any(|pattern| Self::match_pattern(pattern, value))
    }

    fn match_pattern(pattern: &str, value: &str) -> bool {
        if pattern == "*" {
            return true;
        }
        Pattern::new(pattern)
            .map(|compiled| compiled.matches(value))
            .unwrap_or_else(|_| pattern.eq_ignore_ascii_case(value))
    }

    fn caller_identity(caller: &SipUser) -> String {
        caller.to_string()
    }

    fn callee_identity(dialplan: &Dialplan) -> Option<String> {
        dialplan
            .original
            .to_header()
            .ok()
            .and_then(|header| header.uri().ok())
            .map(Self::identity_from_uri)
    }

    fn identity_from_uri(uri: rsipstack::sip::Uri) -> String {
        let user = uri.user().unwrap_or_default().to_string();
        let host = uri.host().to_string();
        if user.is_empty() {
            host
        } else {
            format!("{}@{}", user, host)
        }
    }

    fn build_recorder_option(
        &self,
        dialplan: &Dialplan,
        policy: &crate::config::RecordingPolicy,
        caller: &str,
        callee: &str,
    ) -> Option<RecorderOption> {
        let session_id = dialplan
            .session_id
            .as_ref()
            .cloned()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let root = policy.recorder_path();
        let pattern = policy.filename_pattern.as_deref().unwrap_or("{session_id}");
        let direction = dialplan.direction.to_string();
        let timestamp = Utc::now().format("%Y%m%d-%H%M%S").to_string();
        let rendered =
            Self::render_filename(pattern, &session_id, caller, callee, &direction, &timestamp);
        let sanitized = Self::sanitize_filename_component(&rendered, &session_id);
        let mut path = PathBuf::from(root);
        if sanitized.is_empty() {
            return None;
        }
        if let Some(registration) = dialplan
            .extensions
            .get::<Arc<TrunkPrimaryRegistration>>()
        {
            path.push(format!("{sanitized}_{}.wav", registration.record_id));
        } else {
            path.push(sanitized);
            path.set_extension("wav");
        }

        let option = RecorderOption {
            recorder_file: path.to_string_lossy().into_owned(),
            samplerate: policy.samplerate,
            ptime: policy.ptime,
            stereo_swap: policy.stereo_swap,
            stereo_mode: policy.stereo_mode,
        };
        Some(option)
    }

    fn render_filename(
        pattern: &str,
        session_id: &str,
        caller: &str,
        callee: &str,
        direction: &str,
        timestamp: &str,
    ) -> String {
        let mut rendered = pattern.to_string();
        for (token, value) in [
            ("{session_id}", session_id),
            ("{caller}", caller),
            ("{callee}", callee),
            ("{direction}", direction),
            ("{timestamp}", timestamp),
        ] {
            rendered = rendered.replace(token, value);
        }
        rendered
    }

    fn sanitize_filename_component(value: &str, fallback: &str) -> String {
        let mut sanitized = String::with_capacity(value.len());
        let mut last_was_sep = false;
        for ch in value.chars() {
            let allowed = ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.');
            if allowed {
                sanitized.push(ch);
                last_was_sep = false;
            } else if !last_was_sep {
                sanitized.push('_');
                last_was_sep = true;
            }
            if sanitized.len() >= 120 {
                break;
            }
        }
        let trimmed = sanitized.trim_matches('_').trim_matches('.');
        if trimmed.is_empty() {
            fallback.to_string()
        } else {
            trimmed.to_string()
        }
    }

    async fn reply_route_error(
        &self,
        tx: &mut Transaction,
        cookie: &TransactionCookie,
        route_err: RouteError,
    ) -> Result<()> {
        if cookie.is_spam() {
            return Ok(());
        }
        let reason_value = route_error_reason(&route_err);
        let code = route_err
            .status
            .unwrap_or(rsipstack::sip::StatusCode::ServerInternalError);
        let reason_text = route_err.error.to_string();
        self.report_failure(
            tx,
            cookie,
            code.clone(),
            Some(reason_text),
            route_err.extensions,
        );
        tx.reply_with(
            code,
            vec![rsipstack::sip::Header::Other("Reason".into(), reason_value)],
            None,
        )
        .await
        .map_err(|e| anyhow!("Failed to send reply: {}", e))?;
        Err(route_err.error)
    }

    fn extract_max_forwards(tx: &Transaction) -> u32 {
        tx.original
            .max_forwards_header()
            .ok()
            .and_then(|h| h.value().parse::<u32>().ok())
            .unwrap_or(70)
    }

    /// Build a session cancel token.
    ///
    /// WebSocket signaling can reconnect while the original media and dialog
    /// remain active. Bind those sessions to the server; SipSession::serve
    /// retains flow-loss cancellation until the caller ACK confirms the dialog.
    /// BYE, media inactivity and call timers still perform normal teardown.
    /// Other reliable transports retain their connection-scoped lifetime.
    fn build_session_token(&self, tx: &Transaction) -> CancellationToken {
        if let Some(ref conn) = tx.connection {
            if conn.is_reliable()
                && !matches!(conn.get_addr().r#type, Some(Transport::Ws | Transport::Wss))
            {
                if let Some(transport_token) = conn.cancel_token() {
                    return transport_token.child_token();
                }
            }
        }
        self.inner.server.cancel_token.child_token()
    }

    async fn build_and_serve_dialplan(
        &self,
        tx: &mut Transaction,
        cookie: TransactionCookie,
        dialplan: Dialplan,
    ) -> Result<()> {
        let max_forwards = Self::extract_max_forwards(tx);
        if max_forwards == 0 {
            self.report_failure(
                tx,
                &cookie,
                rsipstack::sip::StatusCode::TooManyHops,
                None,
                None,
            );
            tx.reply(rsipstack::sip::StatusCode::TooManyHops).await?;
            return Ok(());
        }
        let builder = CallSessionBuilder::new(cookie, dialplan, max_forwards - 1)
            .with_call_record_sender(self.inner.server.callrecord_sender.clone())
            .with_cancel_token(self.build_session_token(tx));
        builder.build_and_serve(self.inner.server.clone(), tx).await
    }

    async fn build_dialplan(
        &self,
        tx: &mut Transaction,
        cookie: TransactionCookie,
        caller: &SipUser,
    ) -> Result<Dialplan, RouteError> {
        let route_invite: Box<dyn RouteInvite> =
            compose_route_invites(&self.inner.server, self.inner.routing_state.clone()).map_err(
                |e| {
                    RouteError {
                        error: e,
                        status: None,
                        extensions: None,
                    }
                    .with_code(&crate::proxy::error_catalog::CREATE_ROUTE_INVITE_FAILED)
                },
            )?;

        let dialplan = if let Some(resolver) = self.inner.server.call_router.as_ref() {
            resolver
                .resolve(&tx.original, route_invite, caller, &cookie)
                .await
        } else {
            self.default_resolve(&tx.original, route_invite, caller, &cookie)
                .await
        }?;

        let mut dialplan = dialplan;

        let inspectors: Vec<Arc<crate::proxy::routing::inspector_stack::OrderedDialplanInspector>> =
            self.inner
                .server
                .dialplan_inspectors
                .read()
                .iter()
                .cloned()
                .collect();
        for entry in inspectors {
            if !entry.enabled {
                continue;
            }
            if matches!(
                entry.eval_mode,
                crate::proxy::routing::stack::EvalMode::PostRoute
            ) && !dialplan.is_empty()
            {
                continue;
            }
            match entry
                .inspector
                .inspect_dialplan(dialplan, &cookie, &tx.original)
                .await
            {
                DialplanVerdict::Continue(dp) => dialplan = dp,
                DialplanVerdict::Final(dp) => {
                    dialplan = dp;
                    break;
                }
                DialplanVerdict::Reject(err) => return Err(err),
            }
        }

        // Standard step for all dialplans: resolve target destinations through
        // the locator for same-realm targets.  After the router has set target
        // AoRs and inspectors have rewritten them, each target's AoR is resolved
        // to the user's actual registered contact.  Without this step, targets
        // with bare AoRs (e.g. from HttpCallRouter or JSON-RPC inspector) would
        // cause INVITEs to hairpin back to the PBX's own IP.
        if let DialplanFlow::Targets(ref mut strategy) = dialplan.flow {
            let targets = match strategy {
                DialStrategy::Parallel(t) | DialStrategy::Sequential(t) => t,
            };
            for target in targets.iter_mut() {
                if target.destination.is_none() {
                    let realm = target.aor.host().to_string();
                    if self.inner.server.is_same_realm(&realm).await {
                        if let Ok(locs) = self.inner.server.locator.lookup(&target.aor).await {
                            if let Some(loc) = locs.first() {
                                if let Some(dest) = loc.destination.clone() {
                                    debug!(
                                        aor = %target.aor,
                                        destination = %dest,
                                        webrtc = loc.supports_webrtc,
                                        "resolved target destination via locator"
                                    );
                                    target.destination = Some(dest);
                                    target.supports_webrtc = loc.supports_webrtc;
                                    if target.transport.is_none() {
                                        target.transport = loc.transport;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // After dialplan inspectors have had a chance to fill in routes,
        // if the callee was deemed offline at resolution time and no
        // inspector provided targets, reject with 480.
        if dialplan.extensions.get::<CalleeOfflineMarker>().is_some() && dialplan.is_empty() {
            return Err(RouteError::from((
                anyhow!("target user is offline"),
                Some(rsipstack::sip::StatusCode::TemporarilyUnavailable),
            ))
            .with_code(&crate::proxy::error_catalog::CALLEE_OFFLINE));
        }

        match self.resolve_callee_user(&tx.original).await {
            Ok(Some(callee)) => {
                if dialplan.call_forwarding.is_none()
                    && let Some(config) = callee.forwarding_config()
                {
                    dialplan = dialplan.with_call_forwarding(Some(config));
                }
                dialplan.voicemail_enabled = !callee.voicemail_disabled;
            }
            Ok(None) => {}
            Err(err) => {
                error!(error = %err, "failed to resolve callee user for forwarding/voicemail");
            }
        }

        let dialplan = self.apply_recording_policy(dialplan, caller);
        Ok(dialplan)
    }

    fn report_failure(
        &self,
        tx: &mut Transaction,
        cookie: &TransactionCookie,
        code: rsipstack::sip::StatusCode,
        reason: Option<String>,
        extensions: Option<HashMap<String, String>>,
    ) {
        let direction = if cookie.get_extension::<TrunkContext>().is_some() {
            DialDirection::Inbound
        } else {
            DialDirection::Internal
        };
        let session_id = tx.original.call_id_header().map_or_else(
            |_| uuid::Uuid::new_v4().to_string(),
            |h| h.value().to_string(),
        );
        let mut dialplan = Dialplan::new(session_id, tx.original.clone(), direction);
        if let Some(exts) = extensions {
            dialplan = dialplan.with_extension(exts);
        }
        let proxy_call = CallSessionBuilder::new(cookie.clone(), dialplan, 70)
            .with_call_record_sender(self.inner.server.callrecord_sender.clone());
        let _ = proxy_call.report_failure(self.inner.server.clone(), code, reason);
    }

    pub(crate) async fn handle_invite(
        &self,
        _cancel_token: CancellationToken,
        tx: &mut Transaction,
        cookie: TransactionCookie,
    ) -> Result<()> {
        let caller = cookie
            .get_user()
            .ok_or_else(|| anyhow::anyhow!("Missing caller user in transaction cookie"))?;

        // A-leg SIP peer (bare ip:port) for the CDR `callerPeer` field: prefer
        // the inbound INVITE's transport connection, fall back to the top-Via
        // address when the connection is unavailable (may be a NAT address).
        // Rides the cookie so early-failure CDRs (no SipSession yet) keep it.
        // NB: `SipAddr::to_string()` prefixes the transport ("UDP ip:port");
        // the bare `addr` (HostWithPort) matches the signaling table's peer
        // format and the plugin's anchored LIKE matching.
        let caller_peer = tx
            .connection
            .as_ref()
            .and_then(|conn| conn.get_remote_addr())
            .map(|addr| addr.addr.to_string())
            .or_else(|| {
                crate::proxy::routing::extract_via_ip(&tx.original).map(|ip| ip.to_string())
            });
        if let Some(peer) = caller_peer {
            cookie.insert_extension(crate::call::CallerPeerContext(peer));
        }

        // Immediately acknowledge the INVITE with 100 Trying BEFORE any routing work.
        // Routing (esp. wholesale route_wholesale) may block on CPS locks, DB lookups or
        // semaphores; without an early 100 the upstream retransmits (Timer A: 500ms..16s)
        // and may give up, inflating observed 408s under load.
        tx.send_trying().await.ok();

        if self.handle_conference_invite(tx, cookie.clone()).await? { return Ok(()); }

        // Check for incoming INVITE with Replaces header (seat replacement scenario)
        if let Some((replaces_call_id, replaces_to_tag, replaces_from_tag)) =
            Self::parse_replaces_header(&tx.original)
        {
            info!(
                call_id = %replaces_call_id,
                to_tag = %replaces_to_tag,
                from_tag = %replaces_from_tag,
                "Incoming INVITE contains Replaces header"
            );

            // The replacement session's Call-ID — captured BEFORE any
            // processing consumes the transaction headers (needed by the
            // background release task; unavailable after build_and_serve).
            let new_session_call_id = tx
                .original
                .call_id_header()
                .map(|h| h.value().to_string())
                .unwrap_or_default();

            // Look up the dialog being replaced in the dialog layer
            let _dialog_layer = self.inner.dialog_layer.clone();
            let registry = self.inner.server.active_call_registry.clone();
            let conference_manager = self.inner.server.conference_manager.clone();

            // The ownership registry uses the replaced dialog's bare Call-ID.
            let mut old_handle = registry.get_handle_by_dialog(&replaces_call_id);

            let server = &self.inner.server;
            let dialog_layer = &self.inner.dialog_layer;

            // A peer that resolved the target-facing dialog sends its exact
            // Replaces triple to the node holding the target's SIP flow.
            // Reverse tags identify our outbound dialog to that endpoint.
            if crate::proxy::proxy_call::sip_session::SipSession::from_cluster_peer(server, &cookie)
                && let Some(dialog) = dialog_layer.get_dialog(&DialogId {
                    call_id: replaces_call_id.clone(),
                    local_tag: replaces_from_tag.clone(),
                    remote_tag: replaces_to_tag.clone(),
                })
                && dialog.state().is_confirmed()
                && let Some(contact) = dialog.remote_contact()
                && let Some(home) = server.cluster_self_addr.as_ref()
            {
                let locations = server.locator.lookup(&contact).await?;
                if let Some(target) = locations.into_iter().find(|location| {
                    location.aor == contact
                        && location.home_proxy.as_ref().is_some_and(|node| node.addr == home.addr)
                        && location.registered_aor.as_ref().and_then(|aor| aor.user())
                            == tx.original.uri().user()
                }) {
                    let mut dialplan = match self.build_dialplan(tx, cookie.clone(), &caller).await {
                        Ok(dialplan) => dialplan,
                        Err(error) => return self.reply_route_error(tx, &cookie, error).await,
                    };
                    dialplan.flow = DialplanFlow::Targets(DialStrategy::Sequential(vec![target]));
                    dialplan.extensions.insert(ReferReplacesContext {
                        header: format!(
                            "{replaces_call_id};to-tag={replaces_to_tag};from-tag={replaces_from_tag}"
                        ),
                        consult_owner: None,
                        target_via_registration_home: false,
                    });
                    return self.build_and_serve_dialplan(tx, cookie, dialplan).await;
                }
            }

            // The lookup key belongs to the consultation, independently of
            // where the target registered.
            let mut delegated_cross_node = false;
            if old_handle.is_none() {
                // The replaced dialog's OTHER face may live here: in a B2BUA
                // cluster the consult dialog has a client face (the UAC node
                // that originated the consult INVITE) and a server face (the
                // node hosting the target's registration). The registry keys
                // the session handle by the dialog's Call-ID only on the
                // SESSION's node; the other node still holds the dialog in
                // its dialog layer. Honor either face: a local dialog means
                // the INVITE (and its Replaces header, transparent to the
                // final UA) can be served from here via normal routing.
                let dialog_face_present = [(
                    replaces_to_tag.clone(),
                    replaces_from_tag.clone(),
                ), (
                    replaces_from_tag.clone(),
                    replaces_to_tag.clone(),
                )]
                .iter()
                .any(|(local, remote)| {
                    self.inner
                        .dialog_layer
                        .get_dialog(&rsipstack::dialog::DialogId {
                            call_id: replaces_call_id.clone(),
                            local_tag: local.clone(),
                            remote_tag: remote.clone(),
                        })
                        .is_some()
                });
                let located = if dialog_face_present {
                    Some(crate::proxy::cluster_forward::OwnerLocation::Found(
                        "local-dialog-face".to_string(),
                    ))
                } else {
                    None
                };
                match located
                    .map(|o| o)
                    .unwrap_or(
                        // Fall back to the shared session registry when the
                        // dialog face is not here either.
                        crate::proxy::cluster_forward::OwnerLocation::Unknown,
                    )
                {
                    crate::proxy::cluster_forward::OwnerLocation::Found(_) => {
                        info!(
                            %replaces_call_id,
                            "Replaces dialog homed on a peer node — delegating via cross-node routing"
                        );
                        // Fall through to NORMAL routing below: the shared
                        // locator carries the INVITE (and its Replaces
                        // header) to the peer, where the dialog-local
                        // takeover branch runs.
                        delegated_cross_node = true;
                    }
                    crate::proxy::cluster_forward::OwnerLocation::Unknown => {
                        // The replaced session may live on a PEER node with
                        // BOTH the transferor and the transfer target homed
                        // there (production 2026-11-15 real call: browser
                        // transferor + target both on the agent node,
                        // transferee here). Delegate: carry the ORIGINAL
                        // Replaces verbatim on the home-proxy hop — the
                        // peer's gate finds the replaced session locally
                        // (Found) and runs the takeover THERE, where the
                        // target's real dialog lives.
                        let owner = crate::proxy::cluster_forward::locate_owner(
                            &self.inner.server.session_registry,
                            &replaces_call_id,
                        )
                        .await;
                        let self_ident = self
                            .inner
                            .server
                            .cluster_self_addr
                            .as_ref()
                            .map(|a| a.to_string())
                            .unwrap_or_default();
                        if let crate::proxy::cluster_forward::OwnerLocation::Found(owner_node) =
                            &owner
                            && !owner_node.is_empty()
                            && Some(owner_node.as_str()) != Some(self_ident.as_str())
                            && owner_node != "local"
                        {
                            info!(
                                %replaces_call_id,
                                owner = %owner_node,
                                "Replaced session homed on a peer — delegating the replacement INVITE (Replaces carried verbatim on the home-proxy hop)"
                            );
                            // The dialplan does not exist yet at this point —
                            // ride the context on the transaction cookie;
                            // build_target_invite_option reads it from there
                            // and keeps the Replaces header on the hop.
                            let sip_addr = owner_node.strip_prefix("UDP ").unwrap_or(owner_node);
                            let Ok(consult_owner) = sip_addr.try_into() else {
                                tx.reply(rsipstack::sip::StatusCode::ServiceUnavailable).await?;
                                return Ok(());
                            };
                            cookie.insert_extension(ReferReplacesContext {
                                header: format!(
                                    "{};to-tag={};from-tag={}",
                                    replaces_call_id, replaces_to_tag, replaces_from_tag
                                ),
                                consult_owner: Some(consult_owner),
                                target_via_registration_home: false,
                            });
                            delegated_cross_node = true;
                        } else {
                        // The TARGET USER's live leg may be homed HERE (the
                        // consult's cluster child holds the transfer target's
                        // confirmed dialog). Run the takeover on THIS node
                        // against that local dialog instead of 481: without
                        // this the replacement INVITE was rejected and the
                        // whole transfer degraded to the conference-room
                        // fallback.
                        let target_user = tx
                            .original
                            .uri()
                            .user()
                            .map(|u| u.to_string())
                            .unwrap_or_default();
                        let mut takeover_handle = None;
                        if !target_user.is_empty() {
                            for handle in self.inner.server.active_call_registry.handles_snapshot() {
                                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                                if handle
                                    .send_command(
                                        crate::call::domain::CallCommand::QueryTransferTargetDialog {
                                            target_user: target_user.clone(),
                                            reply: reply_tx,
                                        },
                                    )
                                    .is_err()
                                {
                                    continue;
                                }
                                if let Ok(Some(_dialog)) = reply_rx.await {
                                    takeover_handle = Some(handle);
                                    break;
                                }
                            }
                        }
                        match takeover_handle {
                            Some(handle) => {
                                info!(
                                    %replaces_call_id,
                                    %target_user,
                                    owner_session = %handle.session_id(),
                                    "Replaced session homed on a peer — target user's leg is local: takeover runs here"
                                );
                                old_handle = Some(handle);
                            }
                            None => {
                                tx.reply(rsipstack::sip::StatusCode::CallTransactionDoesNotExist)
                                    .await?;
                                return Ok(());
                            }
                        }
                        }
                    }
                    crate::proxy::cluster_forward::OwnerLocation::Unavailable(e) => {
                        // Registry outage: retryable, never masquerade as
                        // "not found".
                        warn!(error = %e, "session registry unavailable for Replaces lookup");
                        tx.reply(rsipstack::sip::StatusCode::ServerInternalError).await?;
                        return Ok(());
                    }
                }
            }

            if let Some(ref old_handle) = old_handle {
                let old_session_id = old_handle.session_id().to_string();
                let old_handle_clone = old_handle.clone();
                info!(%old_session_id, "Found session to replace via Replaces header");

                // Check if the old session is in a conference
                let old_leg = crate::call::domain::LegId::new(&old_session_id);
                let conf_id = conference_manager.get_conference_id_for_leg(&old_leg).await;

                // REFER-Replaces chain: a plain confirmed replaced dialog is
                // ALSO a valid takeover — the transferee UA (customer) dialled
                // the target with `Replaces: <consult dialog>`; the replacement
                // session bridges to the target normally (no conference).
                let replaced_confirmed = self
                    .inner
                    .dialog_layer
                    .get_dialog(&rsipstack::dialog::DialogId {
                        call_id: replaces_call_id.clone(),
                        local_tag: replaces_to_tag.clone(),
                        remote_tag: replaces_from_tag.clone(),
                    })
                    .is_some_and(|dialog| dialog.state().is_confirmed());

                if conf_id.is_some() || replaced_confirmed {
                    if conf_id.is_some() {
                        info!(%old_session_id, "Replaces target is in a conference; proceeding with seat replacement");
                    } else {
                        info!(%old_session_id, "Replaces target is a confirmed call — proceeding with REFER-Replaces takeover");
                    }
                    let dialplan = self.build_dialplan(tx, cookie.clone(), &caller).await;
                    let mut dialplan = match dialplan {
                        Ok(d) => d,
                        Err(route_err) => {
                            return self.reply_route_error(tx, &cookie, route_err).await;
                        }
                    };
                    // REFER-Replaces chain: the outbound target-leg INVITE
                    // carries a Replaces header so the target UA auto-answers
                    // it as a replacement of its own dialog (no second ring,
                    // no conference merge). RFC 3891 matching happens at the
                    // TARGET UA: the header must identify the dialog the
                    // target holds with US (the replaced consult session's
                    // target-side leg), not the transferor's A-side dialog.
                    // Refer-To target user (the INVITE's Request-URI user —
                    // the customer dialled the target AOR with the Replaces
                    // query), used to resolve the target-facing dialog.
                    let target_user = tx
                        .original
                        .uri()
                        .user()
                        .map(|u| u.to_string())
                        .unwrap_or_default();
                    let target_dialog_info = {
                        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                        match old_handle
                            .send_command_async(crate::call::domain::CallCommand::QueryTransferTargetDialog {
                                target_user: target_user.clone(),
                                reply: reply_tx,
                            })
                            .await
                        {
                            Ok(()) => reply_rx.await.ok().flatten(),
                            Err(_) => None,
                        }
                    };
                    // The existing leg may end on a cluster hop. Only the
                    // final registration node can supply the UA-facing dialog.
                    let target_via_registration_home = target_dialog_info
                        .as_ref()
                        .is_some_and(|info| info.remote_registered);
                    let peer_dialog = if let Some(hop) = target_dialog_info
                        .as_ref()
                        .filter(|info| info.remote_registered)
                    {
                        let hop_uri = match dialog_layer.get_dialog(&DialogId {
                            call_id: hop.call_id.clone(),
                            local_tag: hop.local_tag.clone(),
                            remote_tag: hop.remote_tag.clone(),
                        }) {
                            Some(Dialog::Invite(dialog)) => {
                                dialog.initial_request().uri().clone()
                            }
                            _ => {
                                tx.reply(rsipstack::sip::StatusCode::ServiceUnavailable).await?;
                                return Ok(());
                            }
                        };
                        // The original INVITE identifies the node that owns the
                        // answered leg, even after a newer registration wins routing.
                        let home = hop_uri.host_with_port.to_string();
                        let peers: Vec<_> = server
                            .cluster_peers
                            .iter()
                            .filter(|peer| home == format!("{}:{}", peer.addr, peer.sip_port))
                            .cloned()
                            .collect();
                        let ami_path = self
                            .inner
                            .server
                            .proxy_config
                            .load()
                            .ami_path
                            .clone()
                            .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());
                        static QUERY_CLIENT: std::sync::OnceLock<reqwest::Client> =
                            std::sync::OnceLock::new();
                        let client = QUERY_CLIENT.get_or_init(|| {
                            crate::http_util::build_keepalive_client(None, None)
                                .unwrap_or_else(|_| reqwest::Client::new())
                        });
                        let self_ident = self
                            .inner
                            .server
                            .cluster_self_addr
                            .as_ref()
                            .map(|a| a.to_string());
                        let peer_dialog =
                            crate::proxy::cluster_forward::query_transfer_target_dialog_on_peers(
                                client,
                                &peers,
                                &ami_path,
                                &hop.root_session_id,
                                &target_user,
                                self_ident.as_deref(),
                                Some(&hop.call_id),
                            )
                            .await;
                        if peer_dialog.is_none() {
                            warn!(
                                session_id = %old_session_id,
                                call_id = %replaces_call_id,
                                "Transfer target dialog unavailable on its registration node"
                            );
                            tx.reply(rsipstack::sip::StatusCode::ServiceUnavailable).await?;
                            return Ok(());
                        }
                        let on_consultation_home = |location: &Location| {
                            location.home_proxy.as_ref().is_some_and(|node| {
                                node.addr == hop_uri.host_with_port
                            })
                        };
                        let mut target = dialplan
                            .get_all_targets()
                            .into_iter()
                            .flatten()
                            .find(|location| on_consultation_home(location))
                            .cloned();
                        if target.is_none() {
                            target = server
                                .locator
                                .lookup(&hop_uri)
                                .await?
                                .into_iter()
                                .find(on_consultation_home);
                        }
                        let Some(target) = target else {
                            tx.reply(rsipstack::sip::StatusCode::ServiceUnavailable).await?;
                            return Ok(());
                        };
                        dialplan.flow = DialplanFlow::Targets(DialStrategy::Sequential(vec![target]));
                        peer_dialog
                    } else {
                        None
                    };
                    let target_dialog_info =
                        crate::proxy::cluster_forward::resolve_transfer_target_stamp(
                            target_dialog_info,
                            peer_dialog,
                        );
                    let replaces_header = match &target_dialog_info {
                        // Target-side dialog resolved (locally or cross-node):
                        // to-tag = the dialog's To tag (the target's tag = our
                        // remote_tag on this UAC dialog), from-tag = our tag.
                        Some(info) => format!(
                            "{};to-tag={};from-tag={}",
                            info.call_id, info.remote_tag, info.local_tag
                        ),
                        None => format!(
                            "{};to-tag={};from-tag={}",
                            replaces_call_id, replaces_to_tag, replaces_from_tag
                        ),
                    };
                    if let Some(info) = &target_dialog_info {
                        info!(
                            %old_session_id,
                            dialog = %info.call_id,
                            cross_node = info.remote_registered,
                            "Replaces header re-stamped for the target-facing dialog (RFC 3891 auto-answer)"
                        );
                    }
                    dialplan.extensions.insert(ReferReplacesContext {
                        header: replaces_header,
                        consult_owner: None,
                        target_via_registration_home,
                    });
                    // Session-id inheritance: the replacement session adopts
                    // the ROOT session id of the logical call (the original
                    // call's id) so the recording/CDR chain and the
                    // Session-ID header stay on the original call's identity.
                    let root_session_id = self
                        .inner
                        .server
                        .rwi_gateway
                        .as_ref()
                        .and_then(|gw| {
                            gw.read()
                                .meta_store
                                .get_sync(&old_session_id)
                                .and_then(|meta| meta.session_id.clone())
                        })
                        .unwrap_or_else(|| old_session_id.clone());
                    // A pending takeover must have its own runtime identity.
                    // Only a confirmed recording handoff can assume the old CDR.
                    if replaced_confirmed && conf_id.is_none() {
                        if dialplan.session_id.as_deref() == Some(old_session_id.as_str())
                            || dialplan.session_id.as_deref() == Some(root_session_id.as_str())
                        {
                            dialplan.session_id = Some(crate::call::session_id::generate());
                        }
                    } else {
                        dialplan.session_id = Some(root_session_id.clone());
                    }
                    let server = self.inner.server.clone();
                    let max_forwards = Self::extract_max_forwards(tx);
                    if max_forwards == 0 {
                        tx.reply(rsipstack::sip::StatusCode::TooManyHops).await?;
                        return Ok(());
                    }
                    if replaced_confirmed && conf_id.is_none() {
                        dialplan.extensions.insert(crate::call::ReplacedSessionRecord {
                            handle: old_handle.clone(),
                            recordings: Default::default(),
                            root_session_id: root_session_id.clone(),
                        });
                    }
                    let builder =
                        CallSessionBuilder::new(cookie.clone(), dialplan, max_forwards - 1)
                            .with_call_record_sender(self.inner.server.callrecord_sender.clone())
                            .with_cancel_token(self.build_session_token(tx));
                    // Capture the replacement session's Call-ID BEFORE the
                    // transaction is consumed by build_and_serve (the header
                    // is unavailable afterwards — the background release task
                    // would silently never spawn).
                    let new_session_id = new_session_call_id.clone();
                    let result = builder.build_and_serve(server.clone(), tx).await;

                    // Spawn background task to perform seat replacement once new call answers
                    if result.is_ok() && (conf_id.is_some() || !replaced_confirmed) && !new_session_id.is_empty() {
                        let reg = registry.clone();
                        // The release wait key: the conference seat
                        // replacement tracks the new session's own call-id;
                        // the REFER-Replaces chain's replacement session
                        // inherits the ROOT session id, so its registry key
                        // is the root.
                        let wait_sid = if replaced_confirmed {
                            root_session_id.clone()
                        } else {
                            new_session_id.clone()
                        };
                        let replacement_instance = reg.get_handle(&wait_sid).map(|handle| handle.instance_token());
                        let sid = new_session_id.clone();
                        crate::utils::spawn(async move {
                            let fired = reg
                                .wait_for_status(
                                    &wait_sid,
                                    ActiveProxyCallStatus::Talking,
                                    std::time::Duration::from_secs(30),
                                )
                                .await;
                            if fired && replacement_instance.is_some() && reg.get_handle(&wait_sid)
                                .is_some_and(|handle| Some(handle.instance_token()) == replacement_instance) {
                                info!(session_id = %wait_sid, "New Replaces call answered; executing conference seat replacement");

                                if let Some(ref conf) = conf_id {
                                    let _ =
                                        conference_manager.remove_participant(conf, &old_leg).await;
                                    let new_leg = crate::call::domain::LegId::new(&sid);
                                    let _ = conference_manager.add_participant(conf, new_leg).await;
                                    info!(%old_session_id, %sid, "Conference seat replacement completed for Replaces");
                                }
                                // (sid convention kept: the seat-replacement
                                // participant id uses the new session id; the
                                // REFER-Replaces chain does not touch the
                                // conference.)
                                let _ = old_handle_clone
                                    .send_command_async(crate::call::domain::CallCommand::Hangup(
                                        crate::call::domain::HangupCommand::local(
                                            "replaced_by_replaces",
                                            Some(
                                                crate::callrecord::CallRecordHangupReason::BySystem,
                                            ),
                                            Some(200),
                                        ),
                                    ))
                                    .await;

                                if let Some(ref gw) = server.rwi_gateway {
                                    let g = gw.read();
                                    g.broadcast(&crate::rwi::ConferenceSeatReplaceSucceeded {
                                        conf_id: conf_id.map(|c| c.0).unwrap_or_default(),
                                        old_call_id: old_session_id.clone(),
                                        new_call_id: sid.clone(),
                                    });
                                }
                            }
                        });
                    }

                    return result;
                } else {
                    info!(%old_session_id, "Replaces target is not in a conference; creating conference for attended transfer");
                    let dialplan = self.build_dialplan(tx, cookie.clone(), &caller).await;
                    let dialplan = match dialplan {
                        Ok(d) => d,
                        Err(route_err) => {
                            return self.reply_route_error(tx, &cookie, route_err).await;
                        }
                    };

                    let server = self.inner.server.clone();
                    let max_forwards = Self::extract_max_forwards(tx);
                    if max_forwards == 0 {
                        tx.reply(rsipstack::sip::StatusCode::TooManyHops).await?;
                        return Ok(());
                    }
                    let builder =
                        CallSessionBuilder::new(cookie.clone(), dialplan, max_forwards - 1)
                            .with_call_record_sender(self.inner.server.callrecord_sender.clone())
                            .with_cancel_token(self.build_session_token(tx));
                    let result = builder.build_and_serve(server.clone(), tx).await;

                    // Spawn background task to perform conference merge once new call answers
                    let new_session_id = tx
                        .original
                        .call_id_header()
                        .map(|h| h.value().to_string())
                        .unwrap_or_default();
                    if !new_session_id.is_empty() {
                        let reg = registry.clone();
                        let merge_sid = new_session_id.clone();
                        crate::utils::spawn(async move {
                            if reg
                                .wait_for_status(
                                    &merge_sid,
                                    ActiveProxyCallStatus::Talking,
                                    std::time::Duration::from_secs(30),
                                )
                                .await
                            {
                                info!(session_id = %merge_sid, "New Replaces call answered; creating conference for attended transfer");

                                let conf_id = crate::call::runtime::ConferenceId::from(
                                    format!("conf-replaces-{}", merge_sid).as_str(),
                                );
                                let _ = conference_manager
                                    .create_conference(conf_id.clone(), None)
                                    .await;

                                let old_leg = crate::call::domain::LegId::new(&old_session_id);
                                let _ = conference_manager
                                    .add_participant(&conf_id, old_leg.clone())
                                    .await;

                                let new_leg = crate::call::domain::LegId::new(&merge_sid);
                                let _ = conference_manager
                                    .add_participant(&conf_id, new_leg.clone())
                                    .await;

                                info!(%old_session_id, %merge_sid, "Conference created for attended transfer");

                                let _ = old_handle_clone
                                    .send_command_async(crate::call::domain::CallCommand::Hangup(
                                        crate::call::domain::HangupCommand::local(
                                            "replaced_by_replaces",
                                            Some(
                                                crate::callrecord::CallRecordHangupReason::BySystem,
                                            ),
                                            Some(200),
                                        )
                                        .with_cascade(
                                            crate::call::domain::HangupCascade::AllExcept(vec![
                                                crate::call::domain::LegId::from("caller"),
                                            ]),
                                        ),
                                    ))
                                    .await;

                                if let Some(ref gw) = server.rwi_gateway {
                                    let g = gw.read();
                                    g.broadcast(&crate::rwi::CallTransferred {
                                        call_id: old_session_id.clone(),
                                        transfer_target: None,
                                        // Replaces takeover — the effective
                                        // target is opaque to this node.
                                        transfer_target_type: None,
                                        transfer_source: g
                                            .meta_store
                                            .get_sync(&old_session_id)
                                            .and_then(|m| m.transfer_source),
                                        direction: g
                                            .meta_store
                                            .get_sync(&old_session_id)
                                            .and_then(|m| m.direction),
                                    });
                                }
                            }
                        });
                    }

                    return result;
                }
            } else if !delegated_cross_node {
                warn!(%replaces_call_id, "Replaces header refers to unknown dialog; returning 481");
                tx.reply(rsipstack::sip::StatusCode::CallTransactionDoesNotExist)
                    .await?;
                return Ok(());
            }
            // delegated_cross_node: fall through to the normal routing below —
            // the INVITE (with its Replaces header) routes to the dialog's
            // home node via the shared locator.
        }

        let dialplan = self.build_dialplan(tx, cookie.clone(), &caller).await;
        let dialplan = match dialplan {
            Ok(d) => d,
            Err(route_err) => {
                let err_text = route_err.error.to_string();
                // Zhongan business rejections (quota / DND / AXB binding) are
                // expected per-policy outcomes, not system faults — keep them
                // visible at WARN without tripping ERROR alerting.
                if err_text.contains("zhongan_invite;cause=") {
                    warn!(key = %tx.key, error = %route_err.error, status = ?route_err.status, reason = %route_error_reason(&route_err), "failed to build dialplan (business rejection)");
                } else {
                    error!(key = %tx.key, error = %route_err.error, status = ?route_err.status, reason = %route_error_reason(&route_err), "failed to build dialplan");
                }
                return self.reply_route_error(tx, &cookie, route_err).await;
            }
        };

        self.build_and_serve_dialplan(tx, cookie, dialplan).await
    }

    /// Conference factory and room routing precede ordinary extension routing.
    async fn handle_conference_invite(&self, tx: &mut Transaction, cookie: TransactionCookie) -> Result<bool> {
        let Some(factory) = self.inner.server.proxy_config.load().conference_factory_uri.clone() else { return Ok(false) };
        let factory = rsipstack::sip::Uri::try_from(factory.as_str())?;
        let requested = &tx.original.uri;
        let is_factory = requested.user() == factory.user() && requested.host_with_port == factory.host_with_port;
        let existing = self.inner.server.conference_server.list_conferences_detail().await.into_iter()
            .find(|room| room.focus_uri.as_deref() == Some(requested.to_string().as_str()));
        if !is_factory && existing.is_none() {
            if requested.host_with_port == factory.host_with_port && requested.user().is_some_and(|user| user.starts_with("room-")) {
                tx.reply(rsipstack::sip::StatusCode::NotFound).await?;
                return Ok(true);
            }
            return Ok(false);
        }
        if Self::parse_replaces_header(&tx.original).is_some() {
            tx.reply(rsipstack::sip::StatusCode::NotImplemented).await?;
            return Ok(true);
        }
        let session_id = tx.original.call_id_header()?.value().to_string();
        let room = if is_factory {
            let id = crate::call::runtime::ConferenceId::from(format!("room-{}", uuid::Uuid::new_v4()));
            self.inner.server.conference_server.create_conference_ex(
                id.clone(), None, Some(crate::call::domain::LegId::from(format!("{session_id}-caller"))), None,
            ).await?;
            let mut uri = factory.clone();
            uri.auth = Some(rsipstack::sip::Auth { user: id.0.clone(), password: None });
            self.inner.server.conference_server.set_focus(&id, uri.to_string())?;
            self.inner.server.conference_server.get_conference(&id).await.unwrap()
        } else { existing.unwrap() };
        info!(conference_id = %room.id.0, %session_id, factory = is_factory, "Routing SIP conference INVITE");
        let focus = ConferenceFocusContext { uri: room.focus_uri.clone().unwrap(), room: room.id.clone() };
        let mut dialplan = Dialplan::new(session_id, tx.original.clone(), DialDirection::Inbound);
        dialplan.media.proxy_mode = crate::config::MediaProxyMode::All;
        dialplan.flow = DialplanFlow::Application {
            app_name: "conference".into(), app_params: Some(serde_json::json!({"id": room.id.0})), auto_answer: true,
        };
        dialplan.extensions.insert(focus);
        let result = self.build_and_serve_dialplan(tx, cookie, dialplan).await;
        if result.is_err() && is_factory { self.inner.server.conference_server.destroy_conference(&room.id).await.ok(); }
        result?;
        Ok(true)
    }

    /// When an in-dialog BYE/INFO arrives on a node that does not own the
    /// dialog (typical after mid-call WS reconnect to another home_proxy),
    /// forward a textual copy to the owner via AMI. Returns `Some(Ok(()))`
    /// when forward succeeded (and a local 200 was already sent to the UA).
    #[cfg(feature = "commerce")]
    async fn try_forward_indialog_to_owner(
        &self,
        tx: &mut Transaction,
        dialog_id: &DialogId,
    ) -> Option<Result<()>> {
        let peers = self.inner.server.cluster_peers.clone();
        if peers.is_empty() {
            return None;
        }
        let call_id = dialog_id.call_id.clone();
        let owner = self
            .inner
            .server
            .session_registry
            .lookup_owner(&call_id)
            .await?;
        let self_id = self
            .inner
            .server
            .cluster_self_addr
            .as_ref()
            .map(|a| a.to_string())
            .unwrap_or_default();
        if owner == self_id || owner == "local" {
            return None;
        }

        let ami_path = self
            .inner
            .server
            .proxy_config
            .load()
            .ami_path
            .clone()
            .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());
        static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
        let client = CLIENT.get_or_init(|| {
            crate::http_util::build_keepalive_client(None, None)
                .unwrap_or_else(|_| reqwest::Client::new())
        });

        // Reconstruct a minimal first-line + Call-ID for the owner handler.
        let sip_text = format!(
            "{} {}\r\nCall-ID: {}\r\n\r\n",
            tx.original.method, tx.original.uri, call_id
        );
        let resp = crate::proxy::cluster_forward::dispatch_indialog_sip(
            &self.inner.server.session_registry,
            &peers,
            &ami_path,
            client,
            &call_id,
            &sip_text,
        )
        .await?;

        if resp.0.is_success() {
            let _ = tx.reply(rsipstack::sip::StatusCode::OK).await;
            info!(%dialog_id, owner = %owner, "Forwarded in-dialog request to call owner");
            Some(Ok(()))
        } else {
            None
        }
    }

    /// A peer that owns an old dialog may reach the phone through its new
    /// registration home. This is terminal delivery, not a request from the
    /// phone to be forwarded back to the dialog owner.
    async fn try_deliver_peer_bye_to_local_ws(
        &self,
        tx: &mut Transaction,
        dialog_id: &DialogId,
    ) -> Result<bool> {
        use rsipstack::sip::{Header, Method, SipMessage, StatusCode, Transport};
        use rsipstack::transaction::key::TransactionKey;

        let server = &self.inner.server;
        if tx.original.method != Method::Bye
            || dialog_id.local_tag.is_empty()
            || dialog_id.remote_tag.is_empty()
        {
            return Ok(false);
        }
        let Some(source) = tx
            .connection
            .as_ref()
            .and_then(|conn| conn.get_remote_addr())
        else {
            return Ok(false);
        };
        if matches!(source.r#type, Some(Transport::Ws | Transport::Wss))
            || !source
                .addr
                .host
                .clone()
                .try_into()
                .ok()
                .is_some_and(|ip: std::net::IpAddr| server.cluster_peer_ips.contains(&ip))
        {
            return Ok(false);
        }
        let Some(home) = server.cluster_self_addr.as_ref() else {
            return Ok(false);
        };
        let location = server
            .locator
            .lookup(&tx.original.uri)
            .await?
            .into_iter()
            .find(|loc| {
                loc.aor == tx.original.uri
                    && loc
                        .home_proxy
                        .as_ref()
                        .is_some_and(|owner| owner.addr == home.addr)
                    && loc.destination.as_ref().is_some_and(|dest| {
                        matches!(dest.r#type, Some(Transport::Ws | Transport::Wss))
                    })
            });
        let Some(destination) = location.and_then(|loc| loc.destination) else {
            return Ok(false);
        };
        // Avoid dialing a client's NAT address when no registered flow is
        // cached. Resolution and sending remain bounded if a close races this check.
        if !server
            .endpoint
            .inner
            .transport_layer
            .get_addrs()
            .contains(&destination)
        {
            tx.reply(StatusCode::TemporarilyUnavailable).await?;
            return Ok(true);
        }
        let original = tx.original.clone();
        let original_vias: Vec<_> = original
            .headers
            .iter()
            .filter(|header| matches!(header, Header::Via(_)))
            .cloned()
            .collect();
        let response = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let (connection, _) = server
                .endpoint
                .inner
                .transport_layer
                .lookup(&destination, None)
                .await?;
            if connection
                .cancel_token()
                .is_some_and(|token| token.is_cancelled())
            {
                return Err(anyhow!("registered WebSocket flow is closed"));
            }
            let mut via_addr = home.clone();
            via_addr.r#type = destination.r#type;
            let via = server.endpoint.inner.get_via(Some(via_addr), None)?;
            let mut request = original;
            request.headers = std::iter::once(Header::from(via))
                .chain(request.headers.iter().cloned())
                .collect::<Vec<_>>()
                .into();
            let key = TransactionKey::from_request(&request, TransactionRole::Client)?;
            let mut relay = Transaction::new_client(
                key,
                request,
                server.endpoint.inner.clone(),
                Some(connection),
            );
            relay.destination = Some(destination);
            relay.send().await?;
            while let Some(message) = relay.receive().await {
                if let SipMessage::Response(mut response) = message
                    && response.status_code.code() >= 200
                {
                    // Remove this hop's Via while retaining the source peer's
                    // transaction routing, including received/rport parameters.
                    response.headers = original_vias
                        .iter()
                        .cloned()
                        .chain(
                            response
                                .headers
                                .iter()
                                .filter(|h| !matches!(h, Header::Via(_)))
                                .cloned(),
                        )
                        .collect::<Vec<_>>()
                        .into();
                    return Ok(response);
                }
            }
            Err(anyhow!(
                "registered WebSocket BYE transaction ended without a response"
            ))
        })
        .await;
        match response {
            Ok(Ok(response)) => tx.respond(response).await?,
            Ok(Err(_)) => tx.reply(StatusCode::ServiceUnavailable).await?,
            Err(_) => tx.reply(StatusCode::from(504_u16)).await?,
        }
        Ok(true)
    }

    /// Relay a re-INVITE from a locally registered replacement WS flow to
    /// the original dialog's SIP listener. Older owners already implement this
    /// listener; no AMI capability or shared-schema upgrade is required.
    async fn try_relay_ws_reinvite_to_owner(
        &self,
        tx: &mut Transaction,
        dialog_id: &DialogId,
    ) -> Result<bool> {
        use rsipstack::sip::{Header, Method, SipMessage, StatusCode, ToTypedHeader};
        use rsipstack::transaction::TransactionTimer;
        use rsipstack::transaction::key::TransactionKey;
        use rsipstack::transaction::transaction::TransactionEvent;
        use rsipstack::transport::SipAddr;

        let server = &self.inner.server;
        if tx.original.method != Method::Invite
            || dialog_id.local_tag.is_empty()
            || dialog_id.remote_tag.is_empty()
        {
            return Ok(false);
        }
        let Some(source) = tx.connection.as_ref().and_then(|c| c.get_remote_addr()) else {
            return Ok(false);
        };
        // Only an endpoint's registered WS flow can initiate a relay. A peer
        // hop never relays again, including stale-directory and delayed events.
        if !matches!(source.r#type, Some(Transport::Ws | Transport::Wss)) {
            return Ok(false);
        }
        // A selected outbound line can replace From with its caller ID.
        // Contact retains the registered binding identity across reconnects.
        let contact = tx.original.contact_header()?.typed()?.uri;
        let locations = match server.locator.lookup(&contact).await {
            Ok(locations) => locations,
            Err(_) => {
                tx.reply(StatusCode::ServiceUnavailable).await?;
                return Ok(true);
            }
        };
        let registered = locations.into_iter().any(|loc| {
            loc.aor == contact
                && loc.registered_aor.is_some()
                && loc.destination.as_ref() == Some(&source)
                && loc.home_proxy.as_ref().is_some_and(|home| {
                    server
                        .cluster_self_addr
                        .as_ref()
                        .is_some_and(|local| local.addr == home.addr)
                })
        });
        if !registered {
            return Ok(false);
        }
        let owner = match server
            .session_registry
            .lookup_owner_checked(&dialog_id.call_id)
            .await
        {
            Ok(owner) => owner,
            Err(_) => {
                tx.reply(StatusCode::ServiceUnavailable).await?;
                return Ok(true);
            }
        };
        // Both current and older owners publish this existing dialog alias
        // before dialing. A missing alias is an explicit failure; never guess
        // an owner from a phone-supplied Request-URI or fan out to peers.
        let Some(owner) = owner else {
            tx.reply(StatusCode::CallTransactionDoesNotExist).await?;
            return Ok(true);
        };
        let destination = server.cluster_peers.iter().find_map(|peer| {
            let addr = rsipstack::sip::HostWithPort::try_from(
                format!("{}:{}", peer.addr, peer.sip_port).as_str(),
            )
            .ok()?;
            let destination = SipAddr {
                r#type: Some(Transport::Udp),
                addr,
            };
            if server
                .cluster_self_addr
                .as_ref()
                .is_some_and(|local| local.addr == destination.addr)
            {
                return None;
            }
            let matches_owner =
                owner == destination.to_string() || owner == destination.addr.to_string();
            matches_owner.then_some(destination)
        });
        let Some(destination) = destination else {
            tx.reply(StatusCode::ServiceUnavailable).await?;
            return Ok(true);
        };
        if Self::extract_max_forwards(tx) <= 1 {
            tx.reply(StatusCode::TooManyHops).await?;
            return Ok(true);
        }
        let Some(home) = server.cluster_self_addr.as_ref() else {
            return Ok(false);
        };
        let (connection, _) = server
            .endpoint
            .inner
            .transport_layer
            .lookup(&destination, None)
            .await?;
        let mut request = tx.original.clone();
        request
            .headers
            .retain(|h| !matches!(h, Header::MaxForwards(_)));
        request.headers.push(Header::MaxForwards(
            (Self::extract_max_forwards(tx) - 1).into(),
        ));
        let via = server.endpoint.inner.get_via(Some(home.clone()), None)?;
        request.headers = std::iter::once(Header::from(via))
            .chain(request.headers.iter().cloned())
            .collect::<Vec<_>>()
            .into();
        let key = TransactionKey::from_request(&request, TransactionRole::Client)?;
        let mut relay = Transaction::new_client(
            key,
            request,
            server.endpoint.inner.clone(),
            Some(connection.clone()),
        );
        relay.destination = Some(destination.clone());
        relay.send().await?;
        info!(call_id = %dialog_id.call_id, leg_id = %dialog_id, owner = %destination,
            "Relaying re-INVITE from replacement WebSocket flow");
        // Keep both transactions until the endpoint's matching ACK. This
        // forwards retransmitted 2xx responses without manufacturing an ACK,
        // and preserves the original dialog's CSeq and negotiation ownership.
        let outcome = async {
            let deadline = tokio::time::sleep(server.endpoint.inner.option.t1x64);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    _ = deadline.as_mut() => return Err(anyhow!("dialog owner re-INVITE or ACK timed out")),
                    event = relay.tu_receiver.recv() => {
                        // rsipstack 0.6 receive() automatically ACKs final
                        // INVITE responses. Consume the registered TU events
                        // directly: only the originating phone owns this ACK.
                        let mut response = match event {
                            Some(TransactionEvent::Received(SipMessage::Response(response), _)) => response,
                            Some(TransactionEvent::Timer(TransactionTimer::TimerA(key, duration))) => {
                                if relay.timer_a.is_none() { continue; }
                                connection.send(SipMessage::Request(relay.original.clone()), Some(&destination)).await?;
                                let next = (duration * 2).min(server.endpoint.inner.option.t1x64);
                                relay.timer_a = Some(server.endpoint.inner.timers.timeout(next,
                                    TransactionTimer::TimerA(key, next)));
                                continue;
                            }
                            Some(TransactionEvent::Timer(TransactionTimer::TimerB(_))) => {
                                if relay.timer_b.is_none() { continue; }
                                return Err(anyhow!("dialog owner re-INVITE timed out"));
                            }
                            None | Some(TransactionEvent::Terminate(_)) => return Ok::<_, anyhow::Error>(()),
                            _ => continue,
                        };
                        if let Some(timer) = relay.timer_a.take() { server.endpoint.inner.timers.cancel(timer); }
                        if let Some(timer) = relay.timer_b.take() { server.endpoint.inner.timers.cancel(timer); }
                        let had_final = relay.last_response.as_ref().is_some_and(|last| last.status_code.code() >= 200);
                        if had_final && response.status_code.code() < 200 { continue; }
                        if !had_final && response.status_code.code() >= 200 {
                            deadline.as_mut().reset(tokio::time::Instant::now() + server.endpoint.inner.option.t1x64);
                        }
                        relay.last_response = Some(response.clone());
                        let rejected = response.status_code.code() >= 300;
                        if rejected {
                            // Non-2xx ACK is hop-by-hop, unlike the phone's
                            // end-to-end 2xx ACK. The stored ACK also absorbs
                            // retransmitted rejection responses after Drop.
                            relay.state = rsipstack::transaction::TransactionState::Completed;
                            relay.send_ack(Some(connection.clone())).await?;
                        }
                        let vias: Vec<_> = tx.original.headers.iter()
                            .filter(|h| matches!(h, Header::Via(_))).cloned().collect();
                        response.headers = vias.into_iter().chain(response.headers.iter()
                            .filter(|h| !matches!(h, Header::Via(_))).cloned()).collect::<Vec<_>>().into();
                        if tx.last_response.as_ref().is_some_and(|last| last.status_code.code() >= 200) {
                            // 0.6 does not permit Completed -> Completed.
                            // A retransmitted final response rides the same WS
                            // flow without transitioning the server again.
                            tx.connection.as_ref().ok_or_else(|| anyhow!("missing registered WS flow"))?
                                .send(SipMessage::Response(response), tx.destination.as_ref()).await?;
                        } else {
                            tx.respond(response).await?;
                        }
                        if rejected { return Ok(()); }
                    }
                    message = tx.receive() => {
                        let Some(SipMessage::Request(mut ack)) = message else { return Ok(()); };
                        if ack.method != Method::Ack { continue; }
                        let via = server.endpoint.inner.get_via(Some(home.clone()), None)?;
                        let forwards = ack.max_forwards_header().ok()
                            .and_then(|h| h.value().parse::<u32>().ok()).unwrap_or(70);
                        ack.headers.retain(|h| !matches!(h, Header::MaxForwards(_)));
                        ack.headers.push(Header::MaxForwards(forwards.saturating_sub(1).into()));
                        ack.headers = std::iter::once(Header::from(via))
                            .chain(ack.headers.iter().cloned()).collect::<Vec<_>>().into();
                        connection.send(SipMessage::Request(ack.clone()), Some(&destination)).await?;
                        relay.last_ack = Some(ack);
                        let cancel = server.cancel_token.clone();
                        let retention = server.endpoint.inner.option.t1x64;
                        // The phone already ACKed: keep only this transaction
                        // alive to replay that exact ACK if its UDP hop was
                        // lost. Do not hold the call actor or resolve the old
                        // Contact again during this bounded protocol window.
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = cancel.cancelled() => {},
                                _ = tokio::time::timeout(retention, async {
                                    while let Some(event) = relay.tu_receiver.recv().await {
                                        if let TransactionEvent::Received(SipMessage::Response(response), _) = event
                                            && (200..300).contains(&response.status_code.code())
                                            && let Some(ack) = relay.last_ack.as_ref()
                                        {
                                            let _ = connection.send(SipMessage::Request(ack.clone()), Some(&destination)).await;
                                        }
                                    }
                                }) => {},
                            }
                            // 0.6's finished-transaction ACK routing re-resolves
                            // Contact. Our fixed-owner window above owns this
                            // replay; do not leave an incorrectly routed cache.
                            relay.last_ack.take();
                        });
                        return Ok(());
                    }
                }
            }
        }.await;
        match outcome {
            Ok(()) => {}
            Err(error) => {
                warn!(call_id = %dialog_id.call_id, leg_id = %dialog_id, %error,
                    "Replacement WebSocket re-INVITE relay failed");
                if tx
                    .last_response
                    .as_ref()
                    .is_none_or(|r| r.status_code.code() < 200)
                {
                    tx.reply(StatusCode::from(504_u16)).await?;
                }
            }
        }
        Ok(true)
    }

    async fn process_message(&self, tx: &mut Transaction) -> Result<()> {
        use crate::call::session_id::ATTENDED_COMMIT_HEADER;

        let dialog_id =
            DialogId::try_from((&tx.original, TransactionRole::Server)).map_err(|e| anyhow!(e))?;
        // The initial INVITE's peer identity is insufficient for an UPDATE.
        // Only the actual transport peer may supply the commit extension.
        let attended_commit = tx.original.headers.iter()
            .any(|h| h.name().eq_ignore_ascii_case(ATTENDED_COMMIT_HEADER));
        if attended_commit
            && (tx.original.method != rsipstack::sip::Method::Update
                || !tx.connection.as_ref()
                    .and_then(|connection| connection.get_remote_addr())
                    .and_then(|source| source.addr.host.clone().try_into().ok())
                    .is_some_and(|ip: std::net::IpAddr| self.inner.server.cluster_peer_ips.contains(&ip)))
        {
            tx.reply(rsipstack::sip::StatusCode::Forbidden).await?;
            return Ok(());
        }
        let mut dialog = match self.inner.dialog_layer.get_dialog(&dialog_id) {
            Some(dialog) => dialog,
            None => {
                if self.try_relay_ws_reinvite_to_owner(tx, &dialog_id).await? {
                    return Ok(());
                }
                if self.try_deliver_peer_bye_to_local_ws(tx, &dialog_id).await? {
                    return Ok(());
                }
                // Cluster: if this node has no dialog, try forwarding in-dialog
                // BYE/INFO to the session owner (agent may have re-registered
                // here after a mid-call WS reconnect).
                #[cfg(feature = "commerce")]
                {
                    if matches!(
                        tx.original.method,
                        rsipstack::sip::Method::Bye | rsipstack::sip::Method::Info
                    ) {
                        if let Some(forwarded) =
                            self.try_forward_indialog_to_owner(tx, &dialog_id).await
                        {
                            return forwarded;
                        }
                    }
                }
                // Peers retransmit BYE if we already tore the dialog down. Answer
                // with 200 so endpoints clear; other methods stay silent at debug.
                // Only do this after cluster lookup failed (or single-node).
                if matches!(tx.original.method, rsipstack::sip::Method::Bye) {
                    info!(%dialog_id, "BYE with no matching dialog; replying 200 so peer clears");
                    let _ = tx.reply(rsipstack::sip::StatusCode::OK).await;
                } else if tx.original.method == rsipstack::sip::Method::Refer || attended_commit {
                    tx.reply(rsipstack::sip::StatusCode::CallTransactionDoesNotExist).await?;
                } else {
                    debug!(%dialog_id, method=%tx.original.method, "dialog not found for message");
                }
                return Ok(());
            }
        };

        dialog.handle(tx).await.map_err(|e| anyhow!(e))
    }

    /// Parse Replaces header from incoming request headers.
    /// Returns (call_id, to_tag, from_tag) if present and well-formed.
    fn parse_replaces_header(
        request: &rsipstack::sip::Request,
    ) -> Option<(String, String, String)> {
        // rsipstack parses `Replaces:` into the TYPED header variant — the
        // untyped Other fallback covers raw/relay paths.
        let replaces_value = request.headers.iter().find_map(|h| match h {
            rsipstack::sip::Header::Replaces(inner) => Some(inner.value().to_string()),
            rsipstack::sip::Header::Other(name, value) if name.eq_ignore_ascii_case("Replaces") => {
                Some(value.to_string())
            }
            _ => None,
        })?;

        let replaces = replaces_value.trim();
        // Format: call-id;to-tag=xxx;from-tag=yyy
        let mut call_id = None;
        let mut to_tag = None;
        let mut from_tag = None;

        for (idx, part) in replaces.split(';').enumerate() {
            if idx == 0 {
                call_id = Some(part.trim().to_string());
            } else if let Some(val) = part.strip_prefix("to-tag=") {
                to_tag = Some(val.trim().to_string());
            } else if let Some(val) = part.strip_prefix("from-tag=") {
                from_tag = Some(val.trim().to_string());
            }
        }

        Some((call_id?, to_tag?, from_tag?))
    }

    /// Handle incoming SIP MESSAGE request from CC Phone.
    /// Supports consult transfer commands via JSON body.
    async fn handle_message(
        &self,
        tx: &mut Transaction,
        _cookie: &TransactionCookie,
    ) -> Result<()> {
        let body = String::from_utf8_lossy(tx.original.body());
        let content_type = tx.original.headers.iter().find_map(|h| match h {
            rsipstack::sip::Header::ContentType(ct) => Some(ct.value().to_string()),
            rsipstack::sip::Header::Other(name, value)
                if name.eq_ignore_ascii_case("Content-Type") =>
            {
                Some(value.to_string())
            }
            _ => None,
        });

        // Admin relays carry client credentials; never include their envelope in logs.
        let logged_body = if content_type.as_deref() == Some(crate::call::sip::ADMIN_CMD_RELAY_CT) {
            "[redacted admin command]"
        } else {
            body.as_ref()
        };
        info!(content_type = ?content_type, body = %logged_body, "Received SIP MESSAGE");
        if content_type.as_deref() == Some(crate::call::sip::ADMIN_CMD_RELAY_CT) {
            // 节点间管理指令中继：peer 节点把 console 指令转给本坐席的
            // home 节点。信任边界与 CALL_LEG_EVENT_CT 相同（cluster peer）。
            let server = &self.inner.server;
            let trusted = tx.connection.as_ref()
                .and_then(|connection| connection.get_remote_addr())
                .and_then(|source| source.addr.host.clone().try_into().ok())
                .is_some_and(|ip: std::net::IpAddr| server.cluster_peer_ips.contains(&ip));
            if !trusted {
                tx.reply(rsipstack::sip::StatusCode::Forbidden).await?;
                return Ok(());
            }
            // 中继信封自带 `agent`（创建节点注入），按它在本节点终端投递。
            // 只做终端（home==self）：locator 中途漂移 → 404（创建侧长轮询
            // 超时收场），中继消息不再二次转发。
            //
            // 应答以**本 RELAY MESSAGE 事务的 200 body** 带回创建节点（坐席
            // 跳同一机制）：home 在 [`ADMIN_CMD_AGENT_WAIT`] 内等坐席 answer，
            // 拿到即 200+body；无本地注册 404；坐席无应答 200+空 body（创建
            // 侧按 timeout 收场）。
            let relay_agent = serde_json::from_slice::<serde_json::Value>(tx.original.body())
                .ok()
                .and_then(|v| v.get("agent").and_then(|a| a.as_str()).map(str::to_string));
            match match relay_agent {
                Some(agent) => {
                    crate::call::sip::deliver_admin_cmd_relayed(server, &agent, tx.original.body())
                        .await
                }
                None => Err(anyhow::anyhow!("admin relay body missing agent")),
            } {
                Ok(crate::call::sip::AdminCmdOutcome::Answered(answer)) => {
                    info!(
                        bytes = answer.body.len(),
                        "admin cmd relay: agent answer relayed via 200 body"
                    );
                    let headers = vec![rsipstack::sip::Header::ContentType(
                        answer
                            .content_type
                            .unwrap_or_else(|| crate::call::sip::ADMIN_CMD_ANSWER_CT.into())
                            .into(),
                    )];
                    tx.reply_with(rsipstack::sip::StatusCode::OK, headers, Some(answer.body))
                        .await?;
                }
                Ok(crate::call::sip::AdminCmdOutcome::NoAnswer) => {
                    // 坐席无应答（离线/崩溃/老版本）：200 + 空 body，创建侧
                    // 按 timeout 收场——不让创建侧空等到自己的超时。
                    info!("admin cmd relay: agent did not answer in time");
                    tx.reply(rsipstack::sip::StatusCode::OK).await?;
                }
                Ok(crate::call::sip::AdminCmdOutcome::NotRegistered) => {
                    // 目标坐席在本节点无本地注册（stale locator / 已注销）。
                    tx.reply(rsipstack::sip::StatusCode::NotFound).await?;
                }
                Err(error) => {
                    warn!(%error, "admin cmd relay terminal delivery failed");
                    tx.reply(rsipstack::sip::StatusCode::ServerInternalError).await?;
                }
            }
            return Ok(());
        }
        if content_type.as_deref() == Some(crate::call::sip::CALL_LEG_EVENT_CT) {
            use rsipstack::sip::ToTypedHeader;
            let server = &self.inner.server;
            let trusted = tx.connection.as_ref()
                .and_then(|connection| connection.get_remote_addr())
                .and_then(|source| source.addr.host.clone().try_into().ok())
                .is_some_and(|ip: std::net::IpAddr| server.cluster_peer_ips.contains(&ip));
            if !trusted {
                tx.reply(rsipstack::sip::StatusCode::Forbidden).await?;
                return Ok(());
            }
            // This is a terminal home hop: a live local registration is required.
            // Never route an expiry back to another home or fall back to URI resolution.
            let locations = server.locator.lookup(&tx.original.uri).await?;
            let location = locations.into_iter().find(|location| {
                location.registered_aor.is_some() && location.destination.is_some()
                    && location.home_proxy.as_ref().is_none_or(|owner| {
                        server.cluster_self_addr.as_ref().is_some_and(|home| home.addr == owner.addr)
                    })
            });
            let Some(location) = location else {
                tx.reply(rsipstack::sip::StatusCode::NotFound).await?;
                return Ok(());
            };
            let offer = Box::new(InviteOption {
                callee: location.aor.clone(),
                caller: tx.original.from_header()?.typed()?.uri,
                contact: server.contact_uri_for_location(&location)
                    .ok_or_else(|| anyhow!("No SIP Contact for ring timeout relay"))?,
                destination: location.destination,
                ..Default::default()
            });
            crate::call::sip::send_call_leg_event(
                &server.dialog_layer, server.endpoint.inner.clone(), offer, tx.original.body.clone(),
            )?;
            tx.reply(rsipstack::sip::StatusCode::OK).await?;
            return Ok(());
        }
        // Default: accept but do nothing
        tx.reply_with(rsipstack::sip::StatusCode::OK, vec![], None)
            .await?;
        Ok(())
    }
}

#[async_trait]
impl ProxyModule for CallModule {
    fn name(&self) -> &str {
        "call"
    }

    fn allow_methods(&self) -> Vec<rsipstack::sip::Method> {
        vec![
            rsipstack::sip::Method::Invite,
            rsipstack::sip::Method::Bye,
            rsipstack::sip::Method::Info,
            rsipstack::sip::Method::Update,
            rsipstack::sip::Method::Ack,
            rsipstack::sip::Method::Cancel,
            rsipstack::sip::Method::Options,
            rsipstack::sip::Method::Refer,
            rsipstack::sip::Method::Notify,
            rsipstack::sip::Method::Message,
        ]
    }

    async fn on_start(&mut self) -> Result<()> {
        debug!("Call module with Dialog-based B2BUA started");
        Ok(())
    }

    async fn on_stop(&self) -> Result<()> {
        debug!("Call module stopped, cleaning up sessions");
        Ok(())
    }

    async fn on_transaction_begin(
        &self,
        token: CancellationToken,
        tx: &mut Transaction,
        cookie: TransactionCookie,
    ) -> Result<ProxyAction> {
        if cookie.get_user().is_none() {
            cookie.set_user(SipUser::try_from(&*tx)?);
        }
        let dialog_id =
            DialogId::try_from((&tx.original, TransactionRole::Server)).map_err(|e| anyhow!(e))?;
        info!(
            call_id = %dialog_id.call_id,
            %dialog_id,
            tx = %tx.key,
            uri = %tx.original.uri,
            caller = %cookie.get_user().as_ref().map(|u|u.to_string()).unwrap_or_default(),
            "call transaction begin",
        );
        if tx.original.method == rsipstack::sip::Method::Options && dialog_id.local_tag.is_empty() {
            let requested = tx.original.uri.to_string();
            let room = self.inner.server.conference_server.list_conferences_detail().await.into_iter()
                .find(|room| room.focus_uri.as_deref() == Some(requested.as_str()));
            let factory = self.inner.server.proxy_config.load().conference_factory_uri.clone();
            if room.is_some() || factory.as_deref() == Some(requested.as_str()) {
                let contact = if room.is_some() { format!("<{}>;isfocus", requested) } else { format!("<{}>", requested) };
                tx.reply_with(rsipstack::sip::StatusCode::OK, vec![
                    rsipstack::sip::Header::Contact(contact.into()),
                    rsipstack::sip::Header::Allow("INVITE, ACK, CANCEL, BYE, OPTIONS, REFER, NOTIFY".into()),
                ], None).await?;
                return Ok(ProxyAction::Abort);
            }
        }
        match tx.original.method {
            rsipstack::sip::Method::Invite => {
                // Check for Re-invite (INVITE within an existing dialog)
                // For server-side dialog, local_tag corresponds to To header tag
                // A Re-INVITE has both From and To tags present
                if !dialog_id.local_tag.is_empty() {
                    debug!(%dialog_id, "Detected Re-invite, processing via dialog layer");
                    if let Err(e) = self.process_message(tx).await {
                        warn!(%dialog_id, "Failed to process Re-invite message: {}", e);
                    }
                    return Ok(ProxyAction::Abort);
                }

                if let Err(e) = self.handle_invite(token, tx, cookie).await
                    && tx.last_response.is_none()
                {
                    let code = rsipstack::sip::StatusCode::ServerInternalError;
                    let reason_text = e.to_string();
                    tx.reply_with(
                        code.clone(),
                        vec![rsipstack::sip::Header::Other(
                            "Reason".into(),
                            q850_reason_value(&code, Some(reason_text.as_str())),
                        )],
                        None,
                    )
                    .await
                    .map_err(|e| anyhow!(e))?;
                }
                Ok(ProxyAction::Abort)
            }
            rsipstack::sip::Method::Options
            | rsipstack::sip::Method::Info
            | rsipstack::sip::Method::Ack
            | rsipstack::sip::Method::Update
            | rsipstack::sip::Method::Cancel
            | rsipstack::sip::Method::Refer
            | rsipstack::sip::Method::Bye => {
                if let Err(e) = self.process_message(tx).await {
                    warn!(%dialog_id, method=%tx.original.method, "error process {}\n{}", e, tx.original.to_string());
                }
                Ok(ProxyAction::Abort)
            }
            rsipstack::sip::Method::Notify => {
                // Handle NOTIFY request (typically from REFER subscription)
                if let Err(e) = self.process_message(tx).await {
                    warn!(%dialog_id, "Failed to process NOTIFY: {}", e);
                }
                Ok(ProxyAction::Abort)
            }
            rsipstack::sip::Method::Message => {
                if let Err(e) = self.handle_message(tx, &cookie).await {
                    warn!(%dialog_id, "Failed to handle MESSAGE: {}", e);
                    let _ = tx
                        .reply_with(
                            rsipstack::sip::StatusCode::ServerInternalError,
                            vec![],
                            None,
                        )
                        .await;
                }
                Ok(ProxyAction::Abort)
            }
            _ => Ok(ProxyAction::Continue),
        }
    }

    async fn on_transaction_end(&self, _tx: &mut Transaction) -> Result<()> {
        Ok(())
    }
}

/// Pure dial-direction decision table (R4 anchor); None = reject (403).
fn dial_direction_from(
    caller_authenticated_user: bool,
    callee_local_user: bool,
    caller_same_realm: bool,
    callee_same_realm: bool,
    is_from_trunk: bool,
) -> Option<DialDirection> {
    if caller_authenticated_user {
        Some(if callee_local_user {
            DialDirection::Internal
        } else {
            DialDirection::Outbound
        })
    } else if is_from_trunk {
        Some(DialDirection::Inbound)
    } else if caller_same_realm && callee_same_realm {
        Some(if callee_local_user {
            DialDirection::Internal
        } else {
            DialDirection::Outbound
        })
    } else if caller_same_realm {
        Some(DialDirection::Outbound)
    } else if callee_same_realm {
        Some(DialDirection::Inbound)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::Location;
    use crate::call::{DialDirection, RouteInvite, SipUser, TransactionCookie};
    use crate::config::RouteResult;
    use crate::proxy::tests::common::{create_test_server, create_test_server_with_config};
    use crate::proxy::proxy_call::sip_session::SipSession;

    #[tokio::test]
    async fn attended_commit_header_requires_actual_cluster_transport() {
        use crate::call::session_id::ATTENDED_COMMIT_HEADER;
        use crate::proxy::tests::common::{create_test_request, create_transaction};
        use rsipstack::sip::{Header, HostWithPort, Method, SipMessage};
        use rsipstack::transport::{SipAddr, TransportEvent, channel::ChannelConnection};

        for (method, peer, status) in [
            (Method::Update, "127.0.0.1", 481),
            (Method::Update, "192.0.2.44", 403),
            (Method::Invite, "127.0.0.1", 403),
        ] {
            let (mut server, config) = create_test_server().await;
            Arc::get_mut(&mut server).unwrap().cluster_peer_ips = vec![peer.parse().unwrap()];
            let module = CallModule::new(config, server);
            let mut request = create_test_request(method, "dispatcher", None, "example.test", None);
            request.headers.push(Header::UserToUser("consult-state=talk".into()));
            request.headers.push(Header::Other(
                ATTENDED_COMMIT_HEADER.into(), "root;consult;inbound;agent-a".into(),
            ));
            let (mut tx, _) = create_transaction(request).await;
            let (_source_tx, source_rx) = tokio::sync::mpsc::unbounded_channel();
            let (response_tx, mut response_rx) = tokio::sync::mpsc::unbounded_channel();
            let source = SipAddr {
                r#type: Some(Transport::Udp),
                addr: HostWithPort {
                    host: "127.0.0.1".parse().unwrap(),
                    port: Some(5060.into()),
                },
            };
            tx.connection = Some(
                ChannelConnection::create_connection(source_rx, response_tx, source, None)
                    .await.unwrap().into(),
            );
            module.process_message(&mut tx).await.unwrap();
            let TransportEvent::Incoming(SipMessage::Response(response), _, _) =
                response_rx.try_recv().expect("a commit must receive a final response")
            else {
                panic!("the commit transaction must send a SIP response");
            };
            assert_eq!(response.status_code.code(), status);
        }
    }
    use async_trait::async_trait;
    use rsipstack::dialog::invitation::InviteOption;

    #[tokio::test]
    async fn websocket_session_survives_transport_loss_but_stops_with_server() {
        use crate::proxy::tests::common::{create_test_request, create_transaction};
        use rsipstack::transport::{SipAddr, channel::ChannelConnection};

        for (transport, cancelled_on_loss) in [
            (Transport::Ws, false),
            (Transport::Wss, false),
            (Transport::Tcp, true),
            (Transport::Tls, true),
        ] {
            let (server, config) = create_test_server().await;
            let request = create_test_request(
                rsipstack::sip::Method::Invite,
                "alice",
                None,
                "rustpbx.com",
                None,
            );
            let (mut transaction, _) = create_transaction(request).await;
            let transport_cancel = CancellationToken::new();
            let (_incoming, incoming_rx) = tokio::sync::mpsc::unbounded_channel();
            let (outgoing, _outgoing_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut addr: SipAddr = "127.0.0.1:5060"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into();
            addr.r#type = Some(transport);
            transaction.connection = Some(
                ChannelConnection::create_connection(
                    incoming_rx,
                    outgoing,
                    addr,
                    Some(transport_cancel.clone()),
                )
                .await
                .unwrap()
                .into(),
            );
            let module = CallModule::new(config, server.clone());
            let session = module.build_session_token(&transaction);

            transport_cancel.cancel();
            assert_eq!(
                session.is_cancelled(),
                cancelled_on_loss,
                "{transport}: call lifetime after signaling loss"
            );
            server.cancel_token.cancel();
            assert!(
                session.is_cancelled(),
                "server shutdown must still cancel the call"
            );
        }
    }

    fn make_loc() -> Vec<Location> {
        vec![Location {
            aor: rsipstack::sip::Uri {
                scheme: Some(rsipstack::sip::Scheme::Sip),
                auth: Some(rsipstack::sip::Auth {
                    user: "test".to_string(),
                    password: None,
                }),
                host_with_port: rsipstack::sip::HostWithPort {
                    host: rsipstack::sip::Host::Domain("example.com".to_string().into()),
                    port: None,
                },
                params: vec![],
                headers: vec![],
            },
            ..Default::default()
        }]
    }

    #[tokio::test]
    async fn peer_ring_timeout_message_reaches_only_a_local_registered_phone() {
        use crate::proxy::tests::common::{create_test_request, create_transaction};
        use rsipstack::sip::{Method, SipMessage};
        use rsipstack::transport::{SipAddr, channel::ChannelConnection, connection::TransportEvent};
        for (trusted, local_home) in [(true, true), (false, true), (true, false)] {
            let (mut server, config) = create_test_server().await;
            let mut local: SipAddr = "sip:127.0.0.1:5060"
                .parse::<rsipstack::sip::Uri>().unwrap().try_into().unwrap();
            let mut remote: SipAddr = "sip:192.0.2.44:5060"
                .parse::<rsipstack::sip::Uri>().unwrap().try_into().unwrap();
            let mut destination: SipAddr = "sip:127.0.0.1:5070"
                .parse::<rsipstack::sip::Uri>().unwrap().try_into().unwrap();
            local.r#type = Some(rsipstack::sip::Transport::Udp);
            remote.r#type = Some(rsipstack::sip::Transport::Udp);
            destination.r#type = Some(rsipstack::sip::Transport::Udp);
            let inner = Arc::get_mut(&mut server).unwrap();
            inner.cluster_peer_ips = if trusted {
                vec!["192.0.2.44".parse().unwrap()]
            } else {
                vec![]
            };
            inner.cluster_self_addr = Some(local.clone());
            for addr in server.endpoint.inner.transport_layer.get_addrs() {
                server.endpoint.inner.transport_layer.del_transport(&addr);
            }
            let (_incoming, incoming_rx) = tokio::sync::mpsc::unbounded_channel();
            let (outgoing, mut outgoing_rx) = tokio::sync::mpsc::unbounded_channel();
            let transport = ChannelConnection::create_connection(
                incoming_rx, outgoing, local.clone(), None,
            ).await.unwrap();
            server.endpoint.inner.transport_layer.add_transport(transport.into());
            let canonical: rsipstack::sip::Uri = "sip:agent@127.0.0.1:5060".parse().unwrap();
            let contact: rsipstack::sip::Uri = "sip:agent@phone.invalid".parse().unwrap();
            server.locator.register("agent", Some("127.0.0.1"), Location {
                aor: contact.clone(),
                registered_aor: Some(canonical),
                home_proxy: Some(if local_home { local.clone() } else { remote.clone() }),
                destination: Some(destination),
                expires: 3600,
                last_modified: Some(std::time::Instant::now()),
                ..Default::default()
            }).await.unwrap();
            let mut request = create_test_request(Method::Message, "caller", None, "example.test", None);
            request.uri = "sip:agent@127.0.0.1:5060".parse().unwrap();
            request.headers.push(rsipstack::sip::Header::ContentType(crate::call::sip::CALL_LEG_EVENT_CT.into()));
            request.body = br#"{"event":"ring_timeout","call_id":"upstream-call","offer":"urn:uuid:offer-a"}"#.to_vec();
            let body = request.body.clone();
            let (mut transaction, _) = create_transaction(request).await;
            let (_source_tx, source_rx) = tokio::sync::mpsc::unbounded_channel();
            let (response_tx, mut response_rx) = tokio::sync::mpsc::unbounded_channel();
            transaction.connection = Some(ChannelConnection::create_connection(
                source_rx, response_tx, remote, None,
            ).await.unwrap().into());
            let module = CallModule::new(config, server);
            module.handle_message(&mut transaction, &TransactionCookie::default())
                .await.unwrap();
            let Some(TransportEvent::Incoming(SipMessage::Response(response), _, _)) =
                response_rx.recv().await
            else { panic!("the peer transaction must receive a response"); };
            if trusted && local_home {
                assert_eq!(response.status_code, rsipstack::sip::StatusCode::OK);
                let received = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                    loop {
                        if let Some(TransportEvent::Incoming(SipMessage::Request(request), _, _)) =
                            outgoing_rx.recv().await
                        {
                            if request.method == Method::Message {
                                break request;
                            }
                        }
                    }
                }).await.expect("the home proxy must deliver expiry to its registered phone");
                assert_eq!(received.uri, contact);
                assert_eq!(received.body, body);
            } else {
                assert!(outgoing_rx.try_recv().is_err(),
                    "untrusted or remote-home events must not relay");
                assert_eq!(
                    response.status_code,
                    if trusted {
                        rsipstack::sip::StatusCode::NotFound
                    } else {
                        rsipstack::sip::StatusCode::Forbidden
                    },
                );
            }
        }
    }

    #[tokio::test]
    async fn peer_admin_cmd_message_reaches_only_the_home_registered_phone() {
        use crate::proxy::tests::common::{create_test_request, create_transaction};
        use std::io::{Read, Seek, SeekFrom};
        use tracing::instrument::WithSubscriber;
        use rsipstack::sip::{Method, SipMessage};
        use rsipstack::transport::{SipAddr, channel::ChannelConnection, connection::TransportEvent};
        for (trusted, local_home) in [(true, true), (false, true), (true, false)] {
            let (mut server, config) = create_test_server().await;
            let mut local: SipAddr = "sip:127.0.0.1:5060"
                .parse::<rsipstack::sip::Uri>().unwrap().try_into().unwrap();
            let mut remote: SipAddr = "sip:192.0.2.44:5060"
                .parse::<rsipstack::sip::Uri>().unwrap().try_into().unwrap();
            let mut destination: SipAddr = "sip:127.0.0.1:5070"
                .parse::<rsipstack::sip::Uri>().unwrap().try_into().unwrap();
            local.r#type = Some(rsipstack::sip::Transport::Udp);
            remote.r#type = Some(rsipstack::sip::Transport::Udp);
            destination.r#type = Some(rsipstack::sip::Transport::Udp);
            let inner = Arc::get_mut(&mut server).unwrap();
            inner.cluster_peer_ips = if trusted {
                vec!["192.0.2.44".parse().unwrap()]
            } else {
                vec![]
            };
            inner.cluster_self_addr = Some(local.clone());
            for addr in server.endpoint.inner.transport_layer.get_addrs() {
                server.endpoint.inner.transport_layer.del_transport(&addr);
            }
            let (_incoming, incoming_rx) = tokio::sync::mpsc::unbounded_channel();
            let (outgoing, mut outgoing_rx) = tokio::sync::mpsc::unbounded_channel();
            let transport = ChannelConnection::create_connection(
                incoming_rx, outgoing, local.clone(), None,
            ).await.unwrap();
            server.endpoint.inner.transport_layer.add_transport(transport.into());
            let canonical: rsipstack::sip::Uri = "sip:agent@127.0.0.1:5060".parse().unwrap();
            let contact: rsipstack::sip::Uri = "sip:agent@phone.invalid".parse().unwrap();
            server.locator.register("agent", Some("127.0.0.1"), Location {
                aor: contact.clone(),
                registered_aor: Some(canonical),
                home_proxy: Some(if local_home { local.clone() } else { remote.clone() }),
                destination: Some(destination),
                expires: 3600,
                last_modified: Some(std::time::Instant::now()),
                ..Default::default()
            }).await.unwrap();
            let mut request = create_test_request(Method::Message, "caller", None, "example.test", None);
            request.uri = "sip:agent@127.0.0.1:5060".parse().unwrap();
            request.headers.push(rsipstack::sip::Header::ContentType(
                crate::call::sip::ADMIN_CMD_RELAY_CT.into()));
            request.body = br#"{"v":1,"cmd":"shot","trans_id":"tx-1","agent":"agent","offer":"v=0","token":"admin-secret-regression"}"#.to_vec();
            let body = request.body.clone();
            let (mut transaction, _) = create_transaction(request).await;
            let (_source_tx, source_rx) = tokio::sync::mpsc::unbounded_channel();
            let (response_tx, mut response_rx) = tokio::sync::mpsc::unbounded_channel();
            transaction.connection = Some(ChannelConnection::create_connection(
                source_rx, response_tx, remote, None,
            ).await.unwrap().into());
            let module = CallModule::new(config, server);
            let mut log_file = tempfile::tempfile().unwrap();
            let writer = log_file.try_clone().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .without_time()
                .with_max_level(tracing::Level::INFO)
                .with_writer(move || writer.try_clone().unwrap())
                .finish();
            module.handle_message(&mut transaction, &TransactionCookie::default())
                .with_subscriber(subscriber)
                .await.unwrap();
            log_file.seek(SeekFrom::Start(0)).unwrap();
            let mut logs = String::new();
            log_file.read_to_string(&mut logs).unwrap();
            assert!(logs.contains("Received SIP MESSAGE"));
            assert!(
                !logs.contains("admin-secret-regression"),
                "admin credentials must not be logged"
            );
            let Some(TransportEvent::Incoming(SipMessage::Response(response), _, _)) =
                response_rx.recv().await
            else { panic!("the peer transaction must receive a response"); };
            if trusted && local_home {
                assert_eq!(response.status_code, rsipstack::sip::StatusCode::OK);
                let received = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                    loop {
                        if let Some(TransportEvent::Incoming(SipMessage::Request(request), _, _)) =
                            outgoing_rx.recv().await
                        {
                            if request.method == Method::Message {
                                break request;
                            }
                        }
                    }
                }).await.expect("the home proxy must deliver the admin cmd to its registered phone");
                assert_eq!(received.uri, contact);
                assert_eq!(received.body, body);
                // 终端投递用客户端信封 CT（不再带 RELAY 标记）。
                assert!(received.headers.iter().any(|h| matches!(h,
                    rsipstack::sip::Header::ContentType(ct)
                        if ct.value() == crate::call::sip::ADMIN_CMD_CT)));
            } else {
                assert!(outgoing_rx.try_recv().is_err(),
                    "untrusted or remote-home admin cmds must not deliver");
                assert_eq!(
                    response.status_code,
                    if trusted {
                        rsipstack::sip::StatusCode::NotFound
                    } else {
                        rsipstack::sip::StatusCode::Forbidden
                    },
                );
            }
        }
    }

    /// AMI 创建入口的跨节点分支：home 在对端 → RELAY CT pager 到对端
    /// destination（不是终端 CT）；home 在本节点 → 终端 CT 直达坐席。
    #[tokio::test]
    async fn admin_cmd_entry_relays_only_when_home_is_remote() {
        use crate::proxy::tests::common::{
            create_register_request, create_test_server, create_transaction,
        };
        use rsipstack::sip::{Method, SipMessage};
        use rsipstack::transport::{SipAddr, channel::ChannelConnection, connection::TransportEvent};
        for (clustered, home_is_remote, want_ct) in [
            (true, true, crate::call::sip::ADMIN_CMD_RELAY_CT),
            (true, false, crate::call::sip::ADMIN_CMD_CT),
            (false, false, crate::call::sip::ADMIN_CMD_CT),
        ] {
            let (mut server, config) = create_test_server().await;
            let mut local: SipAddr = "sip:127.0.0.1:5060"
                .parse::<rsipstack::sip::Uri>().unwrap().try_into().unwrap();
            let mut remote: SipAddr = "sip:192.0.2.44:5060"
                .parse::<rsipstack::sip::Uri>().unwrap().try_into().unwrap();
            let mut destination: SipAddr = "sip:127.0.0.1:5070"
                .parse::<rsipstack::sip::Uri>().unwrap().try_into().unwrap();
            local.r#type = Some(rsipstack::sip::Transport::Udp);
            remote.r#type = Some(rsipstack::sip::Transport::Udp);
            destination.r#type = Some(rsipstack::sip::Transport::Udp);
            let inner = Arc::get_mut(&mut server).unwrap();
            inner.cluster_self_addr = clustered.then(|| local.clone());
            for addr in server.endpoint.inner.transport_layer.get_addrs() {
                server.endpoint.inner.transport_layer.del_transport(&addr);
            }
            let (_incoming, incoming_rx) = tokio::sync::mpsc::unbounded_channel();
            let (outgoing, mut outgoing_rx) = tokio::sync::mpsc::unbounded_channel();
            let transport = ChannelConnection::create_connection(
                incoming_rx, outgoing, local.clone(), None,
            ).await.unwrap();
            server.endpoint.inner.transport_layer.add_transport(transport.into());
            let canonical: rsipstack::sip::Uri = "sip:agent@127.0.0.1:5060".parse().unwrap();
            let contact: rsipstack::sip::Uri = "sip:agent@phone.invalid".parse().unwrap();
            if !clustered {
                // Exercise the registrar's real single-node home_proxy fallback.
                let mut request = create_register_request("agent", "127.0.0.1", Some(3600));
                request.headers.unique_push(rsipstack::sip::Header::Contact(
                    "<sip:agent@phone.invalid>".into(),
                ));
                let (mut transaction, _) = create_transaction(request).await;
                crate::proxy::registrar::RegistrarModule::new(server.clone(), config)
                    .on_transaction_begin(
                        CancellationToken::new(),
                        &mut transaction,
                        TransactionCookie::default(),
                    )
                    .await.unwrap();
                let locations = server.locator.lookup(&canonical).await.unwrap();
                assert_eq!(locations.len(), 1);
                assert!(locations[0].home_proxy.is_some());
            } else {
                server.locator.register("agent", Some("127.0.0.1"), Location {
                    aor: contact.clone(),
                    registered_aor: Some(canonical),
                    home_proxy: Some(if home_is_remote { remote.clone() } else { local.clone() }),
                    destination: Some(destination),
                    expires: 3600,
                    last_modified: Some(std::time::Instant::now()),
                    ..Default::default()
                }).await.unwrap();
            }
            let body = br#"{"v":1,"cmd":"log","trans_id":"tx-2","agent":"agent","days":1}"#.to_vec();
            // 短等待窗口：本 harness 无人应答 MESSAGE——投递即证路由正确，
            // 结果应为 NoAnswer（而非 NotRegistered）。
            let outcome = crate::call::sip::deliver_admin_cmd_with_wait(
                &server,
                "agent",
                &body,
                std::time::Duration::from_millis(300),
            )
            .await
            .expect("delivery attempt must not error");
            assert!(
                matches!(outcome, crate::call::sip::AdminCmdOutcome::NoAnswer),
                "registered agent must be found and paged, got {outcome:?}"
            );
            let received = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    if let Some(TransportEvent::Incoming(SipMessage::Request(request), _, _)) =
                        outgoing_rx.recv().await
                    {
                        if request.method == Method::Message {
                            break request;
                        }
                    }
                }
            }).await.expect("a pager MESSAGE must go out");
            assert_eq!(received.uri, contact);
            assert_eq!(received.body, body);
            assert!(received.headers.iter().any(|h| matches!(h,
                rsipstack::sip::Header::ContentType(ct) if ct.value() == want_ct)),
                "expected CT {want_ct}");
        }
    }

    struct NotHandledRouteInvite;

    #[async_trait]
    impl RouteInvite for NotHandledRouteInvite {
        async fn route_invite(
            &self,
            option: InviteOption,
            _origin: &rsipstack::sip::Request,
            _direction: &DialDirection,
            _cookie: &TransactionCookie,
        ) -> Result<RouteResult> {
            Ok(RouteResult::NotHandled(option, None))
        }
    }

    #[tokio::test]
    async fn chained_route_invite_falls_back_on_not_handled() {
        let chained = ChainedRouteInvite::new(
            Box::new(NotHandledRouteInvite),
            Box::new(ApplicationRouteInvite { headers: None }),
        );
        let request = rsipstack::sip::Request {
            method: rsipstack::sip::Method::Invite,
            uri: rsipstack::sip::Uri::try_from("sip:bob@example.com").unwrap(),
            version: rsipstack::sip::Version::V2,
            headers: vec![
                rsipstack::sip::Header::From("<sip:alice@example.com>".try_into().unwrap()),
                rsipstack::sip::Header::To("<sip:bob@example.com>".into()),
                rsipstack::sip::Header::CallId("chained-test".into()),
                rsipstack::sip::Header::CSeq("1 INVITE".try_into().unwrap()),
            ]
            .into(),
            body: Vec::new(),
        };
        let cookie = TransactionCookie::default();
        let result = chained
            .route_invite(
                InviteOption::default(),
                &request,
                &DialDirection::Outbound,
                &cookie,
            )
            .await
            .expect("chained fallback");
        match result {
            RouteResult::Application { app_name, .. } => assert_eq!(app_name, "ivr"),
            _ => panic!("expected fallback application route"),
        }
    }

    struct ApplicationRouteInvite {
        headers: Option<Vec<rsipstack::sip::Header>>,
    }

    #[async_trait]
    impl RouteInvite for ApplicationRouteInvite {
        async fn route_invite(
            &self,
            option: InviteOption,
            _origin: &rsipstack::sip::Request,
            _direction: &DialDirection,
            _cookie: &TransactionCookie,
        ) -> Result<RouteResult> {
            let mut opt = option;
            opt.headers = self.headers.clone();
            Ok(RouteResult::Application {
                option: opt,
                app_name: "ivr".to_string(),
                app_params: None,
                auto_answer: true,
                hints: None,
            })
        }
    }

    struct RoutePointApplicationRouteInvite;

    #[async_trait]
    impl RouteInvite for RoutePointApplicationRouteInvite {
        async fn route_invite(
            &self,
            mut option: InviteOption,
            origin: &rsipstack::sip::Request,
            _direction: &DialDirection,
            _cookie: &TransactionCookie,
        ) -> Result<RouteResult> {
            assert_eq!(option.callee.user(), Some("39230"));
            assert_eq!(origin.uri.user(), Some("39230"));
            assert_eq!(
                origin
                    .to_header()
                    .expect("route-point To header")
                    .uri()
                    .expect("route-point To URI")
                    .user(),
                Some("39230")
            );
            option.headers = Some(vec![rsipstack::sip::Header::Other(
                "X-Business-Key".into(),
                "driver-spring-festival".into(),
            )]);
            Ok(RouteResult::Application {
                option,
                app_name: "step_ivr".to_string(),
                app_params: Some(serde_json::json!({
                    "businessKey": "driver-spring-festival"
                })),
                auto_answer: true,
                hints: None,
            })
        }
    }

    struct RoutePointNotHandledRouteInvite;

    #[async_trait]
    impl RouteInvite for RoutePointNotHandledRouteInvite {
        async fn route_invite(
            &self,
            option: InviteOption,
            _origin: &rsipstack::sip::Request,
            _direction: &DialDirection,
            _cookie: &TransactionCookie,
        ) -> Result<RouteResult> {
            let mut hints = crate::config::DialplanHints::default();
            hints
                .concurrency_holds
                .push(crate::call::policy::ConcurrencyHold {
                    policy_id: "route-point-policy".to_string(),
                    scope: "caller".to_string(),
                    scope_value: "bp".to_string(),
                });
            Ok(RouteResult::NotHandled(option, Some(hints)))
        }
    }

    struct RewrittenForwardRouteInvite;

    #[async_trait]
    impl RouteInvite for RewrittenForwardRouteInvite {
        async fn route_invite(
            &self,
            mut option: InviteOption,
            _origin: &rsipstack::sip::Request,
            _direction: &DialDirection,
            _cookie: &TransactionCookie,
        ) -> Result<RouteResult> {
            option.caller =
                rsipstack::sip::Uri::try_from("sip:rewritten-caller@source.example.com")?;
            option.callee = rsipstack::sip::Uri::try_from("sip:001234@carrier.example.com:5060")?;
            Ok(RouteResult::Forward(option, Some(Default::default())))
        }
    }

    struct RecordingHintsRouteInvite {
        recording: Option<RecordingPolicy>,
        enable_recording: Option<bool>,
    }

    #[async_trait]
    impl RouteInvite for RecordingHintsRouteInvite {
        async fn route_invite(
            &self,
            option: InviteOption,
            _origin: &rsipstack::sip::Request,
            _direction: &DialDirection,
            _cookie: &TransactionCookie,
        ) -> Result<RouteResult> {
            let mut hints = crate::config::DialplanHints::default();
            hints.recording = self.recording.clone();
            hints.enable_recording = self.enable_recording;
            Ok(RouteResult::Forward(option, Some(hints)))
        }
    }

    /// Emits a per-trunk ICE-lite override, as `merge_trunk_media_hints`
    /// would for `[trunk.<name>] ice_lite`.
    struct IceLiteHintsRouteInvite {
        ice_lite: Option<bool>,
    }

    #[async_trait]
    impl RouteInvite for IceLiteHintsRouteInvite {
        async fn route_invite(
            &self,
            option: InviteOption,
            _origin: &rsipstack::sip::Request,
            _direction: &DialDirection,
            _cookie: &TransactionCookie,
        ) -> Result<RouteResult> {
            let mut hints = crate::config::DialplanHints::default();
            hints.ice_lite = self.ice_lite;
            Ok(RouteResult::Forward(option, Some(hints)))
        }
    }

    fn replace_to_header(request: &mut rsipstack::sip::Request, to_uri: rsipstack::sip::Uri) {
        request
            .headers
            .retain(|header| !matches!(header, rsipstack::sip::Header::To(_)));
        request.headers.push(
            rsipstack::sip::typed::To {
                display_name: None,
                uri: to_uri,
                params: vec![],
            }
            .into(),
        );
    }

    #[test]
    fn loop_guard_same_realm_online_user_passes() {
        let result = resolve_unhandled_targets(true, false, make_loc(), true);
        assert!(
            result.is_ok(),
            "same-realm online user should not be rejected"
        );
    }

    #[test]
    fn loop_guard_same_realm_offline_returns_empty_targets() {
        let result = resolve_unhandled_targets(true, true, make_loc(), true);
        assert!(result.is_ok(), "offline same-realm should not error");
        match result.unwrap() {
            DialStrategy::Sequential(locs) => {
                assert!(
                    locs.is_empty(),
                    "offline same-realm should return empty targets"
                );
            }
            _ => panic!("expected Sequential strategy"),
        }
    }

    #[test]
    fn loop_guard_external_callee_falls_through_to_locs() {
        // external callee with NotHandled should fall through to locs so that
        // dialplan inspectors (e.g. zhongan inviter) can rewrite the target.
        // A single location uses the sequential dialer (upstream change
        // "sequential for 1 location").
        let result = resolve_unhandled_targets(false, false, make_loc(), true);
        assert!(
            result.is_ok(),
            "external callee should fall through to Sequential(locs)"
        );
        let strategy = result.unwrap();
        match strategy {
            DialStrategy::Sequential(locs) => {
                assert!(!locs.is_empty(), "locs should contain the callee URI");
            }
            _ => panic!("expected Sequential strategy for a single target"),
        }
    }

    #[test]
    fn loop_guard_external_callee_falls_through_offline_flag_ignored() {
        // external callee — internal_lookup_empty is set but irrelevant;
        // should still fall through because the offline check only applies to same-realm.
        let result = resolve_unhandled_targets(false, true, make_loc(), true);
        assert!(
            result.is_ok(),
            "external callee should fall through, offline flag is ignored"
        );
    }

    #[tokio::test]
    async fn default_resolve_preserves_rewritten_route_uris_in_dialplan() {
        let (server, config) = create_test_server().await;
        let module = CallModule::new(config, server);
        let request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "original-caller",
            None,
            "rustpbx.com",
            None,
        );
        let caller = SipUser {
            username: "original-caller".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };

        let dialplan = module
            .default_resolve(
                &request,
                Box::new(RewrittenForwardRouteInvite),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("rewritten route should produce a dialplan");

        assert_eq!(
            dialplan.caller.as_ref().map(ToString::to_string).as_deref(),
            Some("sip:rewritten-caller@source.example.com")
        );
        assert_eq!(
            dialplan
                .first_target()
                .map(|target| target.aor.to_string())
                .as_deref(),
            Some("sip:001234@carrier.example.com:5060")
        );
    }

    /// Per-extension ICE-lite detection: a caller whose registration declared
    /// `;+sip.ice` flips `dialplan.media.ice_lite`, which the session applies
    /// to its plain-RTP legs (a=ice-lite answers). Default stays off.
    #[tokio::test]
    async fn default_resolve_caller_ice_lite_sets_media_flag() {
        let (server, config) = create_test_server().await;
        let module = CallModule::new(config, server);
        let request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "original-caller",
            None,
            "rustpbx.com",
            None,
        );
        let caller = SipUser {
            username: "original-caller".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ice_lite: true,
            ..Default::default()
        };

        let dialplan = module
            .default_resolve(
                &request,
                Box::new(RewrittenForwardRouteInvite),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("dialplan");
        assert!(
            dialplan.media.ice_lite,
            "caller with ;+sip.ice must enable ice_lite on the session media"
        );

        let plain_caller = SipUser {
            username: "original-caller".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };
        let dialplan = module
            .default_resolve(
                &request,
                Box::new(RewrittenForwardRouteInvite),
                &plain_caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("dialplan");
        assert!(
            !dialplan.media.ice_lite,
            "callers without the detection must keep ice_lite off"
        );
    }

    /// Trunk override wins over the per-extension detection: an explicit
    /// `ice_lite = false` on the trunk downgrades an ice-detected caller.
    #[tokio::test]
    async fn default_resolve_trunk_ice_lite_hint_overrides_caller_detection() {
        let (server, config) = create_test_server().await;
        let module = CallModule::new(config, server);
        let request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "original-caller",
            None,
            "rustpbx.com",
            None,
        );
        let caller = SipUser {
            username: "original-caller".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ice_lite: true,
            ..Default::default()
        };

        let dialplan = module
            .default_resolve(
                &request,
                Box::new(IceLiteHintsRouteInvite {
                    ice_lite: Some(false),
                }),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("dialplan");
        assert!(
            !dialplan.media.ice_lite,
            "explicit trunk override must beat the caller detection"
        );

        let dialplan = module
            .default_resolve(
                &request,
                Box::new(IceLiteHintsRouteInvite {
                    ice_lite: Some(true),
                }),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("dialplan");
        assert!(dialplan.media.ice_lite);
    }

    // ---------------------------------------------------------------------------
    // New tests: resolve_unhandled_targets + default_resolve + CalleeOfflineMarker
    // ---------------------------------------------------------------------------

    #[test]
    fn resolve_unhandled_targets_same_realm_offline_returns_empty() {
        // same-realm + offline (internal_lookup_empty=true) should return Ok with empty targets,
        // not 480 — the rejection is deferred to build_dialplan.
        let result = resolve_unhandled_targets(true, true, make_loc(), true);
        assert!(result.is_ok());
        match result.unwrap() {
            DialStrategy::Sequential(locs) => assert!(locs.is_empty()),
            _ => panic!("expected Sequential"),
        }
    }

    #[test]
    fn resolve_unhandled_targets_external_callee_retains_locs() {
        // A single external target is retained but uses the simple dialer.
        let locs = make_loc();
        let result = resolve_unhandled_targets(false, false, locs.clone(), true);
        let strategy = result.unwrap();
        match strategy {
            DialStrategy::Sequential(l) => assert_eq!(l.len(), locs.len()),
            _ => panic!("expected Sequential"),
        }
    }

    #[test]
    fn resolve_unhandled_targets_single_registration_does_not_fork() {
        let locs = make_loc();
        let result = resolve_unhandled_targets(true, false, locs.clone(), true);
        let strategy = result.unwrap();
        match strategy {
            DialStrategy::Sequential(l) => assert_eq!(l.len(), 1),
            _ => panic!("one registration must use the sequential dialer"),
        }
    }

    #[test]
    fn resolve_unhandled_targets_parallel_forks_all_locs() {
        // parallel_fork=true: every registered binding is returned so the
        // session can ring them all at once (first to answer wins).
        let mut locs = make_loc();
        locs.push(Location {
            aor: rsipstack::sip::Uri {
                scheme: Some(rsipstack::sip::Scheme::Sip),
                auth: Some(rsipstack::sip::Auth {
                    user: "test2".to_string(),
                    password: None,
                }),
                host_with_port: rsipstack::sip::HostWithPort {
                    host: rsipstack::sip::Host::Domain("example.com".to_string().into()),
                    port: None,
                },
                params: vec![],
                headers: vec![],
            },
            ..Default::default()
        });
        let result = resolve_unhandled_targets(false, false, locs.clone(), true);
        let strategy = result.unwrap();
        match strategy {
            DialStrategy::Parallel(l) => assert_eq!(l.len(), locs.len()),
            _ => panic!("expected Parallel strategy"),
        }
    }

    #[test]
    fn resolve_unhandled_targets_last_alive_dials_only_newest() {
        // parallel_fork=false: legacy "last alive" behavior — only the most
        // recently registered device (first in the recency-sorted list) is dialed.
        let mut locs = make_loc();
        locs.push(Location {
            aor: rsipstack::sip::Uri {
                scheme: Some(rsipstack::sip::Scheme::Sip),
                auth: Some(rsipstack::sip::Auth {
                    user: "test2".to_string(),
                    password: None,
                }),
                host_with_port: rsipstack::sip::HostWithPort {
                    host: rsipstack::sip::Host::Domain("example.com".to_string().into()),
                    port: None,
                },
                params: vec![],
                headers: vec![],
            },
            ..Default::default()
        });
        let result = resolve_unhandled_targets(false, false, locs, false);
        let strategy = result.unwrap();
        match strategy {
            DialStrategy::Sequential(l) => {
                assert_eq!(l.len(), 1, "last-alive mode must dial exactly one device");
            }
            _ => panic!("expected Sequential strategy"),
        }
    }

    #[tokio::test]
    async fn default_resolve_sets_offline_marker_for_empty_locator() {
        let (server, config) = create_test_server().await;
        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "bp",
            None,
            "rustpbx.com",
            None,
        );
        request.uri = rsipstack::sip::Uri::try_from("sip:nobody@rustpbx.com").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:nobody@rustpbx.com").unwrap(),
        );

        let caller = SipUser {
            username: "bp".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };

        let dialplan = module
            .default_resolve(
                &request,
                Box::new(NotHandledRouteInvite),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("offline user should not error at resolve time");

        assert!(dialplan.is_empty(), "targets should be empty");
        assert!(
            dialplan.extensions.get::<CalleeOfflineMarker>().is_some(),
            "offline marker should be set"
        );
    }

    #[tokio::test]
    async fn default_resolve_home_hop_does_not_fork_back_to_peer() {
        let (mut server, config) = create_test_server_with_config(ProxyConfig {
            realms: Some(vec!["10.0.0.1".into()]),
            ..Default::default()
        }).await;
        let local = rsipstack::transport::SipAddr::try_from(
            rsipstack::sip::Uri::try_from("sip:10.0.0.1:5060").unwrap()).unwrap();
        Arc::get_mut(&mut server).unwrap().cluster_self_addr = Some(local.clone());
        for (contact, home) in [("local", "10.0.0.1"), ("peer", "10.0.0.2")] {
            server.locator.register("alice", Some("10.0.0.1"), Location {
                aor: format!("sip:{contact}@device.invalid;transport=ws").parse().unwrap(),
                registered_aor: Some("sip:alice@10.0.0.1:5060".parse().unwrap()),
                home_proxy: Some(rsipstack::transport::SipAddr::try_from(
                    rsipstack::sip::Uri::try_from(format!("sip:{home}:5060")).unwrap()).unwrap()),
                destination: Some(rsipstack::transport::SipAddr::try_from(rsipstack::sip::Uri::try_from(
                    format!("sip:192.0.2.1:{}", if contact == "local" { 7001 } else { 7002 })).unwrap()).unwrap()),
                expires: 3600,
                ..Default::default()
            }).await.unwrap();
        }
        let module = CallModule::new(config, server);
        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite, "bp", None, "rustpbx.com", None,
        );
        request.uri = "sip:alice@10.0.0.1:5060".parse().unwrap();
        let caller = SipUser {
            username: "bp".into(), realm: Some("rustpbx.com".into()), ..Default::default()
        };
        let dialplan = module.default_resolve(&request, Box::new(NotHandledRouteInvite), &caller,
            &TransactionCookie::default()).await.unwrap();
        let targets = dialplan.get_all_targets().unwrap();
        assert_eq!(targets.len(), 1, "a home hop must not start another cluster fork");
        assert_eq!(targets[0].home_proxy.as_ref(), Some(&local));
        // A canonical address still rings contacts across the cluster.
        request.uri = "sip:alice@rustpbx.com".parse().unwrap();
        let dialplan = module.default_resolve(&request, Box::new(NotHandledRouteInvite), &caller,
            &TransactionCookie::default()).await.unwrap();
        assert_eq!(dialplan.get_all_targets().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn default_resolve_does_not_set_marker_for_online_user() {
        let (server, config) = create_test_server().await;

        // Register alice in the locator so she's online (BEFORE creating module)
        let _ = server
            .locator
            .register(
                "alice",
                Some("rustpbx.com"),
                Location {
                    aor: rsipstack::sip::Uri::try_from("sip:alice@rustpbx.com").unwrap(),
                    expires: 3600,
                    destination: Some(rsipstack::transport::SipAddr {
                        r#type: Some(rsipstack::sip::Transport::Udp),
                        addr: rsipstack::sip::HostWithPort {
                            host: "10.0.0.1".parse().unwrap(),
                            port: Some(5060.into()),
                        },
                    }),
                    ..Default::default()
                },
            )
            .await;

        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "bp",
            None,
            "rustpbx.com",
            None,
        );
        request.uri = rsipstack::sip::Uri::try_from("sip:alice@rustpbx.com").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:alice@rustpbx.com").unwrap(),
        );

        let caller = SipUser {
            username: "bp".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };

        let dialplan = module
            .default_resolve(
                &request,
                Box::new(NotHandledRouteInvite),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("online user should succeed");

        assert!(!dialplan.is_empty(), "online user should have targets");
        assert!(
            dialplan.extensions.get::<CalleeOfflineMarker>().is_none(),
            "online user should not have offline marker"
        );
    }

    #[tokio::test]
    async fn default_resolve_does_not_set_marker_for_external_callee() {
        // external callee — even if locator returns empty, marker should not be set
        let (server, config) = create_test_server().await;
        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "bp",
            None,
            "rustpbx.com",
            None,
        );
        request.uri =
            rsipstack::sip::Uri::try_from("sip:lp@172.25.52.29:63647;transport=UDP").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:lp@rustpbx.com").unwrap(),
        );

        let caller = SipUser {
            username: "bp".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };

        let dialplan = module
            .default_resolve(
                &request,
                Box::new(NotHandledRouteInvite),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("external destination should succeed");

        assert!(!dialplan.is_empty(), "external callee should have targets");
        assert!(
            dialplan.extensions.get::<CalleeOfflineMarker>().is_none(),
            "external callee should not have offline marker"
        );
    }

    #[tokio::test]
    async fn default_resolve_wholesale_trunk_gets_marker_and_empty_targets() {
        // Wholesale trunks: same-realm, locator empty, with TrunkContext.
        // resolve_unhandled_targets returns empty targets (not 480), and offline marker is set.
        // This is correct — build_dialplan will let inspectors fill targets later.
        let (server, config) = create_test_server().await;
        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "bp",
            None,
            "rustpbx.com",
            None,
        );
        request.uri =
            rsipstack::sip::Uri::try_from("sip:+862161952290@rustpbx.com;transport=UDP").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:+862161952290@rustpbx.com").unwrap(),
        );

        // Caller from trunk — realm matches server so callee_is_same_realm=true
        let caller = SipUser {
            username: "+8617301791502".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };

        let cookie = TransactionCookie::default();
        cookie.insert_extension(TrunkContext {
            id: Some(1),
            name: "wholesale-trunk".to_string(),
            did_numbers: vec![],
        });

        let dialplan = module
            .default_resolve(&request, Box::new(NotHandledRouteInvite), &caller, &cookie)
            .await
            .expect("wholesale trunk should not error at resolve time");

        assert!(
            dialplan.is_empty(),
            "wholesale locator empty => empty targets"
        );
        assert!(
            dialplan.extensions.get::<CalleeOfflineMarker>().is_some(),
            "offline marker should be set for same-realm locator-empty"
        );
    }

    #[tokio::test]
    async fn default_resolve_applies_source_trunk_codecs_from_trunk_context() {
        let mut proxy_config = ProxyConfig::default();
        proxy_config.audio_codecs = Some(vec!["pcmu".to_string()]);
        proxy_config.trunks.insert(
            "inbound_192_168_3_7".to_string(),
            TrunkConfig {
                dest: "sip:192.168.3.7:5060".to_string(),
                codec: vec!["pcma".to_string()],
                direction: Some(crate::proxy::routing::TrunkDirection::Inbound),
                inbound_hosts: vec!["192.168.3.7".to_string()],
                ..Default::default()
            },
        );

        let (server, config) = create_test_server_with_config(proxy_config).await;
        let module = CallModule::new(config, server.clone());

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "charlie",
            None,
            "rustpbx.com",
            None,
        );
        request.uri = rsipstack::sip::Uri::try_from("sip:alice@rustpbx.com").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:alice@rustpbx.com").unwrap(),
        );

        let caller = SipUser {
            username: "charlie".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };
        let cookie = TransactionCookie::default();
        cookie.insert_extension(TrunkContext {
            id: None,
            name: "inbound_192_168_3_7".to_string(),
            did_numbers: vec![],
        });

        let dialplan = module
            .default_resolve(&request, Box::new(NotHandledRouteInvite), &caller, &cookie)
            .await
            .expect("same-realm trunk-originated call should resolve");

        assert_eq!(dialplan.allow_codecs, vec![CodecType::PCMA]);
    }

    #[tokio::test]
    async fn default_resolve_partial_recording_policy_inherits_global_policy_fields() {
        let mut proxy_config = ProxyConfig::default();
        proxy_config.recording = Some(RecordingPolicy {
            samplerate: Some(16000),
            ptime: Some(30),
            stereo_swap: Some(true),
            enabled: Some(true),
            recording_type: Some(crate::config::RecordingType::S3),
            bucket: Some("recordings".to_string()),
            region: Some("us-east-1".to_string()),
            access_key: Some("access".to_string()),
            secret_key: Some("secret".to_string()),
            path: Some("/tmp/rustpbx-main-recordings".to_string()),
            auto_start: Some(true),
            auto_start_at: Some(crate::config::RecordingAutoStartAt::Answer),
            force_file: Some(true),
            ..Default::default()
        });

        let (server, config) = create_test_server_with_config(proxy_config).await;
        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "alice",
            None,
            "rustpbx.com",
            None,
        );
        request.uri = rsipstack::sip::Uri::try_from("sip:+12025550100@example.net").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:+12025550100@example.net").unwrap(),
        );

        let caller = SipUser {
            username: "alice".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };
        let dialplan = module
            .default_resolve(
                &request,
                Box::new(RecordingHintsRouteInvite {
                    recording: Some(RecordingPolicy {
                        enabled: Some(true),
                        auto_start: Some(false),
                        stereo_swap: Some(false),
                        ..Default::default()
                    }),
                    enable_recording: None,
                }),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("route should resolve");
        assert_eq!(
            dialplan
                .recording_policy
                .as_ref()
                .and_then(|p| p.auto_start),
            Some(false)
        );
        let dialplan = module.apply_recording_policy(dialplan, &caller);

        assert!(dialplan.recording.enabled);
        assert!(!dialplan.recording.auto_start);
        assert_eq!(
            dialplan.recording.auto_start_at,
            crate::config::RecordingAutoStartAt::Answer
        );
        assert_eq!(
            dialplan.recording.recording_type,
            crate::config::RecordingType::S3
        );
        let option = dialplan
            .recording
            .option
            .expect("merged policy should build recorder option");
        assert_eq!(option.samplerate, Some(16000));
        assert_eq!(option.ptime, Some(30));
        assert_eq!(option.stereo_swap, Some(false));
        assert!(
            option
                .recorder_file
                .starts_with("/tmp/rustpbx-main-recordings"),
            "partial override must inherit the global recorder path"
        );
    }

    #[tokio::test]
    async fn default_resolve_recording_type_sipflow_skips_file_option() {
        let mut proxy_config = ProxyConfig::default();
        proxy_config.recording = Some(RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(crate::config::RecordingType::Sipflow),
            path: Some("/tmp/rustpbx-main-recordings".to_string()),
            ..Default::default()
        });

        let (server, config) = create_test_server_with_config(proxy_config).await;
        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "alice",
            None,
            "rustpbx.com",
            None,
        );
        request.uri = rsipstack::sip::Uri::try_from("sip:+12025550100@example.net").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:+12025550100@example.net").unwrap(),
        );

        let caller = SipUser {
            username: "alice".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };
        let dialplan = module
            .default_resolve(
                &request,
                Box::new(RecordingHintsRouteInvite {
                    recording: None,
                    enable_recording: None,
                }),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("route should resolve");
        let dialplan = module.apply_recording_policy(dialplan, &caller);

        assert!(dialplan.recording.enabled);
        assert_eq!(
            dialplan.recording.recording_type,
            crate::config::RecordingType::Sipflow
        );
        assert!(
            dialplan.recording.option.is_none(),
            "type=sipflow must not install a WAV file option"
        );
    }

    #[tokio::test]
    async fn default_resolve_recording_enable_hint_false_disables_global_policy() {
        let mut proxy_config = ProxyConfig::default();
        proxy_config.recording = Some(RecordingPolicy {
            enabled: Some(true),
            path: Some("/tmp/rustpbx-main-recordings".to_string()),
            auto_start: Some(true),
            ..Default::default()
        });

        let (server, config) = create_test_server_with_config(proxy_config).await;
        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "alice",
            None,
            "rustpbx.com",
            None,
        );
        request.uri = rsipstack::sip::Uri::try_from("sip:+12025550100@example.net").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:+12025550100@example.net").unwrap(),
        );

        let caller = SipUser {
            username: "alice".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };
        let dialplan = module
            .default_resolve(
                &request,
                Box::new(RecordingHintsRouteInvite {
                    recording: None,
                    enable_recording: Some(false),
                }),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("route should resolve");
        assert_eq!(
            dialplan.recording_policy.as_ref().and_then(|p| p.enabled),
            Some(false)
        );
        let dialplan = module.apply_recording_policy(dialplan, &caller);

        assert!(!dialplan.recording.enabled);
        assert!(dialplan.recording.option.is_none());
    }

    #[tokio::test]
    async fn default_route_uses_acl_context_for_source_trunk() {
        let mut proxy_config = ProxyConfig::default();
        proxy_config.generated_dir =
            format!("target/test-generated/source-route-{}", std::process::id());
        proxy_config.trunks.insert(
            "via_source".to_string(),
            TrunkConfig {
                dest: "sip:5.5.5.5:5060".to_string(),
                direction: Some(crate::proxy::routing::TrunkDirection::Inbound),
                inbound_hosts: vec!["5.5.5.0/24".to_string()],
                ..Default::default()
            },
        );
        proxy_config.trunks.insert(
            "real_source".to_string(),
            TrunkConfig {
                dest: "sip:1.2.3.4:5060".to_string(),
                direction: Some(crate::proxy::routing::TrunkDirection::Inbound),
                inbound_hosts: vec!["1.2.3.0/24".to_string()],
                ..Default::default()
            },
        );
        proxy_config.trunks.insert(
            "wrong_carrier".to_string(),
            TrunkConfig {
                dest: "sip:10.0.0.1:5060".to_string(),
                direction: Some(crate::proxy::routing::TrunkDirection::Outbound),
                ..Default::default()
            },
        );
        proxy_config.trunks.insert(
            "right_carrier".to_string(),
            TrunkConfig {
                dest: "sip:10.0.0.2:5060".to_string(),
                direction: Some(crate::proxy::routing::TrunkDirection::Outbound),
                ..Default::default()
            },
        );
        proxy_config.routes = Some(vec![
            RouteRule {
                name: "wrong-via-source".to_string(),
                priority: 0,
                source_trunks: vec!["via_source".to_string()],
                match_conditions: crate::proxy::routing::MatchConditions::default(),
                action: crate::proxy::routing::RouteAction {
                    dest: Some(crate::proxy::routing::DestConfig::Single(
                        "wrong_carrier".to_string(),
                    )),
                    ..Default::default()
                },
                ..Default::default()
            },
            RouteRule {
                name: "right-real-source".to_string(),
                priority: 10,
                source_trunks: vec!["real_source".to_string()],
                match_conditions: crate::proxy::routing::MatchConditions::default(),
                action: crate::proxy::routing::RouteAction {
                    dest: Some(crate::proxy::routing::DestConfig::Single(
                        "right_carrier".to_string(),
                    )),
                    ..Default::default()
                },
                ..Default::default()
            },
        ]);

        let (server, _config) = create_test_server_with_config(proxy_config).await;
        let route_invite = DefaultRouteInvite {
            routing_state: std::sync::Arc::new(RoutingState::default()),
            data_context: server.data_context.clone(),
        };

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "caller",
            None,
            "rustpbx.com",
            None,
        );
        request.uri = rsipstack::sip::Uri::try_from("sip:callee@rustpbx.com").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:callee@rustpbx.com").unwrap(),
        );
        request
            .headers
            .retain(|header| !matches!(header, rsipstack::sip::Header::Via(_)));
        request.headers.push(rsipstack::sip::Header::Via(
            rsipstack::sip::headers::Via::new("SIP/2.0/UDP 5.5.5.5:5060;branch=z9hG4bK-wrong-via"),
        ));

        let option = InviteOption {
            caller: rsipstack::sip::Uri::try_from("sip:caller@1.2.3.4").unwrap(),
            callee: request.uri.clone(),
            ..Default::default()
        };
        let cookie = TransactionCookie::default();
        cookie.insert_extension(TrunkContext {
            id: None,
            name: "real_source".to_string(),
            did_numbers: vec![],
        });

        let result = route_invite
            .route_invite(option, &request, &DialDirection::Inbound, &cookie)
            .await
            .expect("route invite should succeed");

        match result {
            RouteResult::Forward(option, _) => {
                assert_eq!(
                    option.destination.unwrap().addr.to_string(),
                    "10.0.0.2:5060"
                );
            }
            RouteResult::NotHandled(_, _) => {
                panic!("expected Forward via right carrier, got NotHandled")
            }
            RouteResult::Abort(code, reason) => panic!(
                "expected Forward via right carrier, got Abort {} {:?}",
                code, reason
            ),
            RouteResult::Queue { .. } => panic!("expected Forward via right carrier, got Queue"),
            RouteResult::Application { .. } => {
                panic!("expected Forward via right carrier, got Application")
            }
        }
    }

    #[test]
    fn test_parse_replaces_header_basic() {
        let mut request = rsipstack::sip::Request {
            method: rsipstack::sip::Method::Invite,
            uri: "sip:replace@example.com".try_into().unwrap(),
            version: rsipstack::sip::Version::V2,
            headers: vec![].into(),
            body: vec![],
        };
        request.headers.push(rsipstack::sip::Header::Other(
            "Replaces".into(),
            "abc123;to-tag=local456;from-tag=remote789".into(),
        ));

        let result = CallModule::parse_replaces_header(&request);
        assert!(result.is_some());
        let (call_id, to_tag, from_tag) = result.unwrap();
        assert_eq!(call_id, "abc123");
        assert_eq!(to_tag, "local456");
        assert_eq!(from_tag, "remote789");
    }

    #[test]
    fn test_parse_replaces_header_missing() {
        let request = rsipstack::sip::Request {
            method: rsipstack::sip::Method::Invite,
            uri: "sip:replace@example.com".try_into().unwrap(),
            version: rsipstack::sip::Version::V2,
            headers: vec![].into(),
            body: vec![],
        };

        let result = CallModule::parse_replaces_header(&request);
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn default_resolve_uses_request_uri_for_same_realm_detection() {
        let (server, config) = create_test_server().await;
        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "bp",
            None,
            "rustpbx.com",
            None,
        );
        request.uri = rsipstack::sip::Uri::try_from("sip:lp@rustpbx.com").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:lp@172.25.52.29:63647;transport=UDP").unwrap(),
        );

        let caller = SipUser {
            username: "bp".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };

        let dialplan = module
            .default_resolve(
                &request,
                Box::new(NotHandledRouteInvite),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("offline internal user should not error — 480 deferred to build_dialplan");

        assert!(
            dialplan.is_empty(),
            "offline same-realm should have empty targets"
        );
        assert!(
            dialplan.extensions.get::<CalleeOfflineMarker>().is_some(),
            "offline same-realm should have offline marker set"
        );
    }

    #[tokio::test]
    async fn default_resolve_falls_through_external_callee_to_locs() {
        let (server, config) = create_test_server().await;
        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "bp",
            None,
            "rustpbx.com",
            None,
        );
        request.uri =
            rsipstack::sip::Uri::try_from("sip:lp@172.25.52.29:63647;transport=UDP").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:lp@rustpbx.com").unwrap(),
        );

        let caller = SipUser {
            username: "bp".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };

        let dialplan = module
            .default_resolve(
                &request,
                Box::new(NotHandledRouteInvite),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("external destination should fall through to locs");

        use crate::call::{DialStrategy, DialplanFlow};
        match &dialplan.flow {
            DialplanFlow::Targets(strategy) => match strategy {
                DialStrategy::Sequential(locs) | DialStrategy::Parallel(locs) => {
                    assert!(!locs.is_empty(), "external callee should be in targets");
                }
            },
            _ => panic!("expected Targets flow for external callee"),
        }
    }

    #[tokio::test]
    async fn default_resolve_always_forwarding_uri_bypasses_offline_locator() {
        let (server, config) = create_test_server().await;
        server
            .user_backend
            .create_user(SipUser {
                id: 99,
                username: "cfwd".to_string(),
                enabled: true,
                realm: Some("rustpbx.com".to_string()),
                call_forwarding_mode: Some("always".to_string()),
                call_forwarding_destination: Some("sip:alice@rustpbx.com".to_string()),
                ..Default::default()
            })
            .await
            .expect("create forwarding user");
        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "bp",
            None,
            "rustpbx.com",
            None,
        );
        request.uri = rsipstack::sip::Uri::try_from("sip:cfwd@rustpbx.com").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:cfwd@rustpbx.com").unwrap(),
        );

        let caller = SipUser {
            username: "bp".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };

        let dialplan = module
            .default_resolve(
                &request,
                Box::new(NotHandledRouteInvite),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("always forwarding should bypass offline locator check");

        let target = dialplan
            .first_target()
            .expect("forwarding target should be present")
            .aor
            .to_string();
        assert_eq!(target, "sip:alice@rustpbx.com");
    }

    #[tokio::test]
    async fn default_resolve_always_forwarding_route_point_uses_application_route_context() {
        let (server, mut config) = create_test_server().await;
        Arc::make_mut(&mut config).frequency_limiter = Some("memory".to_string());
        server
            .user_backend
            .create_user(SipUser {
                id: 101,
                username: "cfwdrp".to_string(),
                enabled: true,
                realm: Some("rustpbx.com".to_string()),
                call_forwarding_mode: Some("always".to_string()),
                call_forwarding_destination: Some("toivr:39230".to_string()),
                ..Default::default()
            })
            .await
            .expect("create route-point forwarding user");
        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "bp",
            None,
            "rustpbx.com",
            None,
        );
        let route_point_user_uri = format!("sip:{}@{}", "cfwdrp", "rustpbx.com");
        request.uri = rsipstack::sip::Uri::try_from(route_point_user_uri.as_str()).unwrap();
        let request_uri = request.uri.clone();
        replace_to_header(&mut request, request_uri);

        let caller = SipUser {
            username: "bp".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };
        let dialplan = module
            .default_resolve(
                &request,
                Box::new(RoutePointApplicationRouteInvite),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("route-point forwarding should resolve through call routing");

        match &dialplan.flow {
            crate::call::DialplanFlow::Application {
                app_name,
                app_params,
                auto_answer,
            } => {
                assert_eq!(app_name, "step_ivr");
                assert_eq!(
                    app_params
                        .as_ref()
                        .and_then(|params| params.get("businessKey")),
                    Some(&serde_json::json!("driver-spring-festival"))
                );
                assert!(*auto_answer);
            }
            other => panic!("expected application flow, got {other:?}"),
        }
        assert_eq!(
            dialplan
                .routed_headers
                .as_ref()
                .and_then(|headers| headers.iter().find_map(|header| match header {
                    rsipstack::sip::Header::Other(name, value)
                        if name.eq_ignore_ascii_case("X-Business-Key") =>
                    {
                        Some(value.as_str())
                    }
                    _ => None,
                })),
            Some("driver-spring-festival")
        );

        let limiter = module
            .inner
            .routing_state
            .policy_guard
            .as_ref()
            .expect("frequency policy guard")
            .limiter()
            .clone();
        assert!(
            limiter
                .check_concurrency("route-point-policy", "caller", "bp", 1)
                .await
                .expect("acquire route-point concurrency hold")
        );
        let error = module
            .default_resolve(
                &request,
                Box::new(RoutePointNotHandledRouteInvite),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect_err("unresolved route point must not dial the forwarding user");
        assert_eq!(
            error.status,
            Some(rsipstack::sip::StatusCode::ServerInternalError)
        );
        assert!(
            limiter
                .check_concurrency("route-point-policy", "caller", "bp", 1)
                .await
                .expect("reacquire released route-point concurrency hold")
        );
        limiter
            .release_concurrency("route-point-policy", "caller", "bp")
            .await
            .expect("release test concurrency hold");
    }

    #[tokio::test]
    async fn default_resolve_always_forwarding_queue_missing_returns_480() {
        let (server, config) = create_test_server().await;
        server
            .user_backend
            .create_user(SipUser {
                id: 100,
                username: "cfwdq".to_string(),
                enabled: true,
                realm: Some("rustpbx.com".to_string()),
                call_forwarding_mode: Some("always".to_string()),
                call_forwarding_destination: Some("queue:99999".to_string()),
                ..Default::default()
            })
            .await
            .expect("create queue forwarding user");
        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "bp",
            None,
            "rustpbx.com",
            None,
        );
        request.uri = rsipstack::sip::Uri::try_from("sip:cfwdq@rustpbx.com").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:cfwdq@rustpbx.com").unwrap(),
        );

        let caller = SipUser {
            username: "bp".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };

        let err = module
            .default_resolve(
                &request,
                Box::new(NotHandledRouteInvite),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect_err("missing always-forwarding queue should fail");

        assert_eq!(
            err.status,
            Some(rsipstack::sip::StatusCode::TemporarilyUnavailable)
        );
        assert!(err.error.to_string().contains("queue '99999' not found"));
    }

    #[test]
    fn resolve_callee_uri_prefers_request_uri() {
        let request_uri = rsipstack::sip::Uri::try_from("sip:lp@rustpbx.com").unwrap();
        let to_uri =
            rsipstack::sip::Uri::try_from("sip:lp@172.25.52.29:63647;transport=UDP").unwrap();

        let request = rsipstack::sip::Request {
            method: rsipstack::sip::Method::Invite,
            uri: request_uri.clone(),
            version: rsipstack::sip::Version::V2,
            headers: vec![
                rsipstack::sip::typed::To {
                    display_name: None,
                    uri: to_uri,
                    params: vec![],
                }
                .into(),
            ]
            .into(),
            body: vec![],
        };

        let resolved = resolve_callee_uri(&request).expect("expected callee uri");
        assert_eq!(resolved, request_uri);
    }

    #[test]
    fn resolve_callee_uri_falls_back_to_to_header() {
        let request_uri = rsipstack::sip::Uri::try_from("sip:rustpbx.com").unwrap();
        let to_uri = rsipstack::sip::Uri::try_from("sip:lp@rustpbx.com").unwrap();

        let request = rsipstack::sip::Request {
            method: rsipstack::sip::Method::Invite,
            uri: request_uri,
            version: rsipstack::sip::Version::V2,
            headers: vec![
                rsipstack::sip::typed::To {
                    display_name: None,
                    uri: to_uri.clone(),
                    params: vec![],
                }
                .into(),
            ]
            .into(),
            body: vec![],
        };

        let resolved = resolve_callee_uri(&request).expect("expected callee uri");
        assert_eq!(resolved, to_uri);
    }

    #[tokio::test]
    async fn default_resolve_application_carries_routed_headers() {
        let (server, config) = create_test_server().await;
        let module = CallModule::new(config, server);

        let mut request = crate::proxy::tests::common::create_test_request(
            rsipstack::sip::Method::Invite,
            "bp",
            None,
            "rustpbx.com",
            None,
        );
        request.uri = rsipstack::sip::Uri::try_from("sip:ivrapp@rustpbx.com").unwrap();
        replace_to_header(
            &mut request,
            rsipstack::sip::Uri::try_from("sip:ivrapp@rustpbx.com").unwrap(),
        );

        let caller = SipUser {
            username: "bp".to_string(),
            realm: Some("rustpbx.com".to_string()),
            ..Default::default()
        };

        let expected_headers = Some(vec![
            rsipstack::sip::Header::Other("X-Custom".to_string(), "custom-value".to_string()),
            rsipstack::sip::Header::Other(
                "P-Asserted-Identity".to_string(),
                "<sip:routing@pbx.com>".to_string(),
            ),
        ]);

        let dialplan = module
            .default_resolve(
                &request,
                Box::new(ApplicationRouteInvite {
                    headers: expected_headers.clone(),
                }),
                &caller,
                &TransactionCookie::default(),
            )
            .await
            .expect("application route should resolve");

        assert!(
            matches!(dialplan.flow, crate::call::DialplanFlow::Application { .. }),
            "expected Application flow"
        );
        assert_eq!(
            dialplan.routed_headers, expected_headers,
            "routed headers should be preserved in Dialplan"
        );
    }

    #[tokio::test]
    async fn test_build_dialplan_resolves_same_realm_target_destination() {
        use rsipstack::sip::HostWithPort;
        use rsipstack::transport::SipAddr;

        let (server, _config) = create_test_server().await;

        let aor: rsipstack::sip::Uri = "sip:alice@rustpbx.com".try_into().expect("valid URI");

        let expected_destination = SipAddr {
            r#type: Some(rsipstack::sip::Transport::Udp),
            addr: HostWithPort::try_from("192.168.1.100:5060").expect("valid address"),
        };

        // Register alice in the memory locator
        server
            .locator
            .register(
                "alice",
                Some("rustpbx.com"),
                Location {
                    aor: aor.clone(),
                    expires: 3600,
                    destination: Some(expected_destination.clone()),
                    supports_webrtc: true,
                    last_modified: Some(std::time::Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .expect("register should succeed");

        // Build a minimal dialplan with a same-realm target (destination: None)
        let request = rsipstack::sip::Request {
            method: rsipstack::sip::Method::Invite,
            uri: "sip:target@rustpbx.com".try_into().unwrap(),
            headers: vec![
                rsipstack::sip::Header::From("sip:caller@rustpbx.com".into()),
                rsipstack::sip::Header::To("sip:target@rustpbx.com".into()),
                rsipstack::sip::Header::CallId("test-call".into()),
            ]
            .into(),
            version: rsipstack::sip::Version::V2,
            body: vec![],
        };
        let mut dialplan =
            Dialplan::new("test-session".to_string(), request, DialDirection::Internal)
                .with_targets(DialStrategy::Parallel(vec![Location {
                    aor: aor.clone(),
                    destination: None,
                    ..Default::default()
                }]));

        // Run the same resolution logic from build_dialplan
        if let DialplanFlow::Targets(ref mut strategy) = dialplan.flow {
            let targets = match strategy {
                DialStrategy::Parallel(t) | DialStrategy::Sequential(t) => t,
            };
            for target in targets.iter_mut() {
                if target.destination.is_none() {
                    let realm = target.aor.host().to_string();
                    if server.is_same_realm(&realm).await {
                        if let Ok(locs) = server.locator.lookup(&target.aor).await {
                            if let Some(loc) = locs.first() {
                                if let Some(dest) = loc.destination.clone() {
                                    target.destination = Some(dest);
                                    target.supports_webrtc = loc.supports_webrtc;
                                    if target.transport.is_none() {
                                        target.transport = loc.transport;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Verify destination was resolved via locator
        let targets = match &dialplan.flow {
            DialplanFlow::Targets(strategy) => match strategy {
                DialStrategy::Parallel(t) | DialStrategy::Sequential(t) => t,
            },
            _ => panic!("Expected Targets flow"),
        };
        assert_eq!(targets.len(), 1);
        let resolved = targets[0]
            .destination
            .as_ref()
            .expect("destination should be resolved via locator");
        assert_eq!(resolved.addr.to_string(), "192.168.1.100:5060");
        assert_eq!(resolved.r#type, Some(rsipstack::sip::Transport::Udp));
        assert!(
            targets[0].supports_webrtc,
            "supports_webrtc must propagate from locator result into target"
        );
    }



    #[tokio::test]
    async fn test_build_dialplan_skips_external_realm_targets() {
        use rsipstack::sip::HostWithPort;
        use rsipstack::transport::SipAddr;

        let (server, _config) = create_test_server().await;

        // Register alice (same-realm) in locator
        let alice_aor: rsipstack::sip::Uri = "sip:alice@rustpbx.com".try_into().expect("valid URI");
        let alice_dest = SipAddr {
            r#type: Some(rsipstack::sip::Transport::Udp),
            addr: HostWithPort::try_from("192.168.1.100:5060").expect("valid address"),
        };
        server
            .locator
            .register(
                "alice",
                Some("rustpbx.com"),
                Location {
                    aor: alice_aor.clone(),
                    expires: 3600,
                    destination: Some(alice_dest.clone()),
                    last_modified: Some(std::time::Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .expect("register should succeed");

        // Build dialplan with two targets: one same-realm, one external
        let external_aor: rsipstack::sip::Uri =
            "sip:bob@external.com".try_into().expect("valid URI");

        let request = rsipstack::sip::Request {
            method: rsipstack::sip::Method::Invite,
            uri: "sip:target@rustpbx.com".try_into().unwrap(),
            headers: vec![
                rsipstack::sip::Header::From("sip:caller@rustpbx.com".into()),
                rsipstack::sip::Header::To("sip:target@rustpbx.com".into()),
                rsipstack::sip::Header::CallId("test-call-ext".into()),
            ]
            .into(),
            version: rsipstack::sip::Version::V2,
            body: vec![],
        };
        let mut dialplan = Dialplan::new(
            "test-session-ext".to_string(),
            request,
            DialDirection::Internal,
        )
        .with_targets(DialStrategy::Parallel(vec![
            Location {
                aor: alice_aor.clone(),
                destination: None,
                ..Default::default()
            },
            Location {
                aor: external_aor.clone(),
                destination: None,
                ..Default::default()
            },
        ]));

        // Run the same resolution logic
        if let DialplanFlow::Targets(ref mut strategy) = dialplan.flow {
            let targets = match strategy {
                DialStrategy::Parallel(t) | DialStrategy::Sequential(t) => t,
            };
            for target in targets.iter_mut() {
                if target.destination.is_none() {
                    let realm = target.aor.host().to_string();
                    if server.is_same_realm(&realm).await {
                        if let Ok(locs) = server.locator.lookup(&target.aor).await {
                            if let Some(loc) = locs.first() {
                                if let Some(dest) = loc.destination.clone() {
                                    target.destination = Some(dest);
                                    target.supports_webrtc = loc.supports_webrtc;
                                    if target.transport.is_none() {
                                        target.transport = loc.transport;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Verify same-realm target got resolved, external target stays None
        let targets = match &dialplan.flow {
            DialplanFlow::Targets(strategy) => match strategy {
                DialStrategy::Parallel(t) | DialStrategy::Sequential(t) => t,
            },
            _ => panic!("Expected Targets flow"),
        };
        assert_eq!(targets.len(), 2);

        // alice (same-realm) should have destination resolved
        assert!(
            targets[0].destination.is_some(),
            "same-realm target should have destination resolved"
        );

        // bob (external) should NOT have destination set
        assert!(
            targets[1].destination.is_none(),
            "external-realm target should NOT have destination resolved"
        );
    }

    // ── cluster child-leg session id contract ───────────────────────────────

    /// A child-leg INVITE exactly as the DISPATCHING node's production builders
    /// serialize it (`initiate_sip_leg_with_deadline`): the agent-leg Call-ID
    /// from `agent_leg_call_id`, the root id stamped on the `Session-ID`
    /// header (`build_wire_header`) and the CC UUI `leg=agent` dial intent
    /// (`build_uui_header`). No hand-written correlation formats here — the
    /// parsing side must accept what the sending side actually emits.
    fn child_leg_invite(call_id: &str, root: &str) -> rsipstack::sip::Request {
        let mut headers = rsipstack::sip::Headers::default();
        headers.push(rsipstack::sip::Header::CallId(
            rsipstack::sip::headers::CallId::new(call_id.to_string()),
        ));
        // The dispatching node stamps the root id on the `Session-ID` header —
        // a 32-hex root rides `InviteOption.session_id`, which rsipstack
        // serializes on the wire through `SessionId::from_local`.
        headers.push(
            rsipstack::sip::headers::SessionId::from_local(root)
                .expect("32-hex root passes rsipstack validation")
                .into(),
        );
        headers.push(crate::call::uui::build_uui_header(
            root,
            None,
            None,
            None,
            Some("agent"),
        ));
        rsipstack::sip::Request {
            method: rsipstack::sip::Method::Invite,
            uri: "sip:1001@rustpbx.com".parse().unwrap(),
            version: rsipstack::sip::Version::V2,
            headers,
            body: Vec::new(),
        }
    }

    async fn peer_server_and_cookie() -> (SipServerRef, TransactionCookie) {
        let (mut server, _config) = create_test_server().await;
        Arc::get_mut(&mut server).unwrap().cluster_peer_ips =
            vec!["192.0.2.44".parse().unwrap()];
        let cookie = TransactionCookie::default();
        cookie.insert_extension(crate::call::CallerPeerContext("192.0.2.44:5060".into()));
        (server, cookie)
    }

    /// REPRO (queue re-dial loses the call id): when the first offered agent
    /// misses, the re-dial INVITE cannot reuse the Call-ID the phone already
    /// declined — it dials `{root}-r2`. The agent-home node terminates that
    /// INVITE as its own session and, per the CTI contract, the agent's
    /// answered session must keep the ROOT id: every event / CDR of the
    /// logical call shares one `call_id`. A fresh per-leg id here is exactly
    /// the "sessionid changed when the agent picked up" divergence.
    #[tokio::test]
    async fn redial_child_leg_session_id_adopts_root() {
        let root = "0b9e6c1e1b404e8f9c212f5a8d3e7b61";
        let (server, cookie) = peer_server_and_cookie().await;
        // Second agent-facing dial of the session → wire Call-ID `{root}-r2`.
        let call_id = SipSession::agent_leg_call_id(root, 1);
        assert_eq!(call_id, format!("{root}-r2"));
        let request = child_leg_invite(&call_id, root);
        let resolved = CallModule::resolve_inbound_session_id(
            &server, &cookie, &request, &call_id, true,
        )
        .await
        .0;
        assert_eq!(
            resolved, root,
            "a cluster child leg must adopt the root session id, not a fresh per-leg id"
        );
    }

    /// The session-id layer can be disabled for the child INVITE (plain
    /// internal dialplan, no app/queue): the legacy fallback is the RAW
    /// Call-ID — `{root}-r2` verbatim. Adoption must work there too, since
    /// that is the branch queue dispatch actually takes on the agent node.
    #[tokio::test]
    async fn redial_child_leg_adopts_root_even_without_session_id_layer() {
        let root = "0b9e6c1e1b404e8f9c212f5a8d3e7b61";
        let (server, cookie) = peer_server_and_cookie().await;
        let call_id = SipSession::agent_leg_call_id(root, 1);
        let request = child_leg_invite(&call_id, root);
        let resolved = CallModule::resolve_inbound_session_id(
            &server, &cookie, &request, &call_id, false,
        )
        .await
        .0;
        assert_eq!(
            resolved, root,
            "raw-Call-ID fallback must not leak the -r2 suffix into the session id"
        );
    }

    /// First dial (seq == 0): the wire Call-ID IS the root id, so the legacy
    /// Call-ID derivation already lands on it. Pins the case that was never
    /// broken — the closed loop from `agent_leg_call_id` to the inbound
    /// derivation.
    #[tokio::test]
    async fn first_dial_child_leg_keeps_root_via_call_id() {
        let root = "0b9e6c1e1b404e8f9c212f5a8d3e7b61";
        let (server, cookie) = peer_server_and_cookie().await;
        let call_id = SipSession::agent_leg_call_id(root, 0);
        assert_eq!(call_id, root);
        let request = child_leg_invite(&call_id, root);
        let resolved = CallModule::resolve_inbound_session_id(
            &server, &cookie, &request, &call_id, true,
        )
        .await
        .0;
        assert_eq!(resolved, root);
    }

    /// A non-peer source (external PBX planting the same headers) must NOT
    /// get its id adopted — the legacy derivation keeps a unique id.
    #[tokio::test]
    async fn non_peer_redial_keeps_unique_id() {
        let root = "0b9e6c1e1b404e8f9c212f5a8d3e7b61";
        let (mut server, _config) = create_test_server().await;
        Arc::get_mut(&mut server).unwrap().cluster_peer_ips =
            vec!["192.0.2.44".parse().unwrap()];
        // No CallerPeerContext: the INVITE did not arrive from a peer.
        let cookie = TransactionCookie::default();
        let call_id = SipSession::agent_leg_call_id(root, 1);
        let request = child_leg_invite(&call_id, root);
        let resolved = CallModule::resolve_inbound_session_id(
            &server, &cookie, &request, &call_id, true,
        )
        .await
        .0;
        assert_ne!(resolved, root);
        assert_eq!(
            resolved.len(),
            32,
            "legacy derivation must still yield an id-shaped session id"
        );
    }

    /// Parallel agent legs on ONE node: a live local session already holds
    /// the root id, so adoption must back off — parallel legs must not
    /// collapse into one session id. (They still correlate through the
    /// enriched `session_id` field; uniqueness wins here.)
    #[tokio::test]
    async fn live_local_root_id_blocks_adoption() {
        use crate::proxy::active_call_registry::ActiveProxyCallEntry;
        use crate::proxy::tests::test_sip_session_regressions::build_session_with_cmd_rx_on;

        let root = "0b9e6c1e1b404e8f9c212f5a8d3e7b61";
        let (server, cookie) = peer_server_and_cookie().await;
        // A live local session occupying the root id (parallel leg already
        // serving on this node).
        let dialplan = Dialplan::new(
            "parallel-leg-probe".to_string(),
            crate::proxy::tests::common::create_test_request(
                rsipstack::sip::Method::Invite,
                "alice",
                None,
                "rustpbx.com",
                None,
            ),
            DialDirection::Inbound,
        );
        let (_session, handle, _rx) = build_session_with_cmd_rx_on(server.clone(), dialplan).await;
        server.active_call_registry.upsert(
            ActiveProxyCallEntry {
                session_id: root.to_string(),
                caller: None,
                callee: None,
                direction: "inbound".to_string(),
                started_at: chrono::Utc::now(),
                answered_at: None,
                status: ActiveProxyCallStatus::Ringing,
            },
            handle,
        );

        let call_id = SipSession::agent_leg_call_id(root, 1);
        let request = child_leg_invite(&call_id, root);
        let resolved = CallModule::resolve_inbound_session_id(
            &server, &cookie, &request, &call_id, true,
        )
        .await
        .0;
        assert_ne!(
            resolved, root,
            "a live local session with the root id must block adoption"
        );
    }

    // ── custom session-id correlation header (trunk-level / global default) ──

    /// INVITE carrying an arbitrary custom header — the shape an upstream
    /// PBX sends when configured to correlate calls through it.
    fn source_header_invite(
        header_name: &str,
        header_value: &str,
        call_id: &str,
    ) -> rsipstack::sip::Request {
        let mut headers = rsipstack::sip::Headers::default();
        headers.push(rsipstack::sip::Header::CallId(
            rsipstack::sip::headers::CallId::new(call_id.to_string()),
        ));
        headers.push(rsipstack::sip::Header::Other(
            header_name.to_string(),
            header_value.to_string(),
        ));
        rsipstack::sip::Request {
            method: rsipstack::sip::Method::Invite,
            uri: "sip:1001@rustpbx.com".parse().unwrap(),
            version: rsipstack::sip::Version::V2,
            headers,
            body: Vec::new(),
        }
    }

    /// Settings guard mirroring `call::session_id`'s swap-and-restore: the
    /// generator settings are process-global, so install and restore around
    /// each assertion. The second field holds the process-wide settings
    /// test lock for the whole test — sibling settings-dependent tests
    /// (this module, `call::session_id`, sip_session tests) must not
    /// interleave with the installed window.
    struct SourceHeaderSettings(
        crate::call::session_id::SessionIdSettings,
        std::sync::MutexGuard<'static, ()>,
    );
    impl SourceHeaderSettings {
        fn install(source_header: Option<&str>) -> Self {
            Self::install_length(32, source_header)
        }

        /// [`Self::install`] with an explicit generated-id length — for
        /// deployments running `session_id_length = 16` (the G-system
        /// interconnect shapes).
        fn install_length(length: usize, source_header: Option<&str>) -> Self {
            let serial = crate::call::session_id::settings_test_lock();
            let prev = crate::call::session_id::settings();
            crate::call::session_id::init_settings(
                length,
                crate::call::session_id::SessionIdHeaderMode::Native,
                true,
                source_header.map(str::to_string),
            );
            Self(prev, serial)
        }
    }
    impl Drop for SourceHeaderSettings {
        fn drop(&mut self) {
            crate::call::session_id::init_settings(
                self.0.length,
                self.0.header_mode,
                self.0.inherit_callid,
                self.0.source_header.clone(),
            );
        }
    }

    /// Cookie as the ACL layer leaves it for a TRUNK-sourced INVITE — the
    /// only source the custom correlation headers accept.
    fn trunk_cookie() -> TransactionCookie {
        let cookie = TransactionCookie::default();
        cookie.insert_extension(TrunkContext {
            id: Some(1),
            name: "upstream-pbx".to_string(),
            did_numbers: vec![],
        });
        cookie
    }

    /// A configured source header wins over an id-shaped Call-ID — it sits
    /// BEFORE Call-ID reuse in the resolution order (trunk-sourced INVITE,
    /// any safe string value).
    #[tokio::test]
    async fn source_header_session_id_adopted_before_call_id() {
        let _settings = SourceHeaderSettings::install(Some("X-Call-Session-Id"));
        let (server, _config) = create_test_server().await;
        let cookie = trunk_cookie();
        let request = source_header_invite(
            "X-Call-Session-Id",
            "call-2026-00042",
            "aabbccddeeff00112233445566778899",
        );
        let resolved = CallModule::resolve_inbound_session_id(
            &server,
            &cookie,
            &request,
            "aabbccddeeff00112233445566778899",
            true,
        )
        .await
        .0;
        assert_eq!(
            resolved, "call-2026-00042",
            "the configured source header must win over Call-ID reuse; settings at failure: {:?}",
            crate::call::session_id::settings()
        );
    }

    /// A REGISTERED CLIENT (no `TrunkContext`) must NOT merge calls by
    /// planting the header — the custom channel is trunk-only; the leg id
    /// stays the Call-ID derivation.
    #[tokio::test]
    async fn registered_client_source_header_ignored() {
        let _settings = SourceHeaderSettings::install(Some("X-Call-Session-Id"));
        let (server, _config) = create_test_server().await;
        // Plain default cookie: no TrunkContext — a registered/anonymous
        // source as far as the custom channel is concerned.
        let cookie = TransactionCookie::default();
        let request = source_header_invite(
            "X-Call-Session-Id",
            "call-2026-00042",
            "aabbccddeeff00112233445566778899",
        );
        let resolved = CallModule::resolve_inbound_session_id(
            &server,
            &cookie,
            &request,
            "aabbccddeeff00112233445566778899",
            true,
        )
        .await
        .0;
        assert_eq!(
            resolved, "aabbccddeeff00112233445566778899",
            "a non-trunk source must not adopt the planted header"
        );
    }

    /// With BOTH the custom correlation header and a standard `Session-ID`
    /// header present, the CUSTOM channel wins for trunk-sourced INVITEs —
    /// a trunk declaring `session_id_header` roots its calls by THAT header;
    /// a standard header riding the same INVITE (e.g. added by an
    /// intermediate SBC) must not re-root it.
    #[tokio::test]
    async fn source_header_outranks_standard_session_id_header() {
        let _settings = SourceHeaderSettings::install(Some("X-Call-Session-Id"));
        let (server, _config) = create_test_server().await;
        let cookie = trunk_cookie();
        let mut request = source_header_invite(
            "X-Call-Session-Id",
            "call-2026-00042",
            "aabbccddeeff00112233445566778899",
        );
        request.headers.push(
            rsipstack::sip::headers::SessionId::from_local("aabbccddeeff00112233445566778899")
                .expect("32-hex passes rsipstack validation")
                .into(),
        );
        let resolved = CallModule::resolve_inbound_session_id(
            &server,
            &cookie,
            &request,
            "aabbccddeeff00112233445566778899",
            true,
        )
        .await
        .0;
        assert_eq!(
            resolved, "call-2026-00042",
            "the trunk's custom header must outrank the standard Session-ID header"
        );
    }

    /// A trunk-level `session_id_header` override wins over the global
    /// default header: the INVITE carries BOTH headers, the trunk config
    /// points at its own one.
    #[tokio::test]
    async fn trunk_level_header_overrides_global_default() {
        let _settings = SourceHeaderSettings::install(Some("X-Global-Default"));
        let (server, _config) = create_test_server().await;
        server.data_context.trunks.insert(
            "customer-x".to_string(),
            crate::proxy::routing::TrunkConfig {
                session_id_header: Some("X-Customer-Correlation".to_string()),
                ..Default::default()
            },
        );
        let cookie = trunk_cookie();
        cookie.insert_extension(crate::call::TrunkContext {
            id: Some(2),
            name: "customer-x".to_string(),
            did_numbers: vec![],
        });
        let mut request = source_header_invite(
            "X-Global-Default",
            "global-default-value",
            "aabbccddeeff00112233445566778899",
        );
        request.headers.push(rsipstack::sip::Header::Other(
            "X-Customer-Correlation".to_string(),
            "customer-value-42".to_string(),
        ));
        let resolved = CallModule::resolve_inbound_session_id(
            &server,
            &cookie,
            &request,
            "aabbccddeeff00112233445566778899",
            true,
        )
        .await
        .0;
        assert_eq!(
            resolved, "customer-value-42",
            "the trunk-level header must win over the global default header"
        );
    }

    /// An unusable source header value (empty, overlong, unsafe charset)
    /// degrades to Call-ID reuse (warn, not fail) — the header is a
    /// correlation channel, not a hard constraint.
    #[tokio::test]
    async fn unusable_source_header_value_falls_back_to_call_id() {
        let _settings = SourceHeaderSettings::install(Some("X-Call-Session-Id"));
        let (server, _config) = create_test_server().await;
        let cookie = trunk_cookie();
        let request = source_header_invite(
            "X-Call-Session-Id",
            "path/traversal",
            "0b9e6c1e1b404e8f9c212f5a8d3e7b61",
        );
        let resolved = CallModule::resolve_inbound_session_id(
            &server,
            &cookie,
            &request,
            "0b9e6c1e1b404e8f9c212f5a8d3e7b61",
            true,
        )
        .await
        .0;
        assert_eq!(resolved, "0b9e6c1e1b404e8f9c212f5a8d3e7b61");
    }

    /// Plain internal P2P calls keep the legacy raw Call-ID even when a
    /// source header is configured, present, and trunk-sourced —
    /// `session_id_enabled == false` gates the whole session-id machinery,
    /// custom channels included (orthogonal to the trunk gate).
    #[tokio::test]
    async fn p2p_calls_ignore_source_headers() {
        let _settings = SourceHeaderSettings::install(Some("X-Call-Session-Id"));
        let (server, _config) = create_test_server().await;
        let cookie = trunk_cookie();
        let request = source_header_invite(
            "X-Call-Session-Id",
            "call-2026-00042",
            "raw-p2p-call-id",
        );
        let resolved = CallModule::resolve_inbound_session_id(
            &server,
            &cookie,
            &request,
            "raw-p2p-call-id",
            false,
        )
        .await
        .0;
        assert_eq!(
            resolved, "raw-p2p-call-id",
            "legacy P2P behaviour must survive configured source headers"
        );
    }

    /// Cluster child-leg adoption still outranks the custom channel: a peer
    /// INVITE with the CC leg intent adopts the declared root, regardless of
    /// any source header on the wire.
    #[tokio::test]
    async fn cluster_child_adoption_outranks_source_header() {
        let _settings = SourceHeaderSettings::install(Some("X-Call-Session-Id"));
        let root = "0b9e6c1e1b404e8f9c212f5a8d3e7b61";
        let (server, cookie) = peer_server_and_cookie().await;
        cookie.insert_extension(TrunkContext {
            id: Some(1),
            name: "upstream-pbx".to_string(),
            did_numbers: vec![],
        });
        let call_id = SipSession::agent_leg_call_id(root, 1);
        let mut request = child_leg_invite(&call_id, root);
        request.headers.push(rsipstack::sip::Header::Other(
            "X-Call-Session-Id".to_string(),
            "call-2026-00042".to_string(),
        ));
        let resolved = CallModule::resolve_inbound_session_id(
            &server, &cookie, &request, &call_id, true,
        )
        .await
        .0;
        assert_eq!(
            resolved, root,
            "cluster child-leg adoption must outrank a configured source header"
        );
    }

    /// A cluster peer may dispatch a child leg whose root is a CUSTOM
    /// correlation string (trunk-level `session_id_header`): the peer-trusted
    /// seam must adopt it, or the agent-home node forks the id (the
    /// "sessionid changed when the agent picked up" divergence for non-hex
    /// roots). The dispatching node cannot stamp a non-hex value on the
    /// `Session-ID` header, so the UUI data is the only carrier.
    #[tokio::test]
    async fn cluster_child_adopts_non_hex_custom_root() {
        let root = "ORD-88923";
        let (server, cookie) = peer_server_and_cookie().await;
        // First agent-facing dial: the wire Call-IS IS the root id. No
        // `Session-ID` header — `build_wire_header` refuses non-hex values,
        // so the CC UUI data is the only correlation carrier on this INVITE.
        let mut headers = rsipstack::sip::Headers::default();
        headers.push(rsipstack::sip::Header::CallId(
            rsipstack::sip::headers::CallId::new(root.to_string()),
        ));
        headers.push(crate::call::uui::build_uui_header(
            root,
            None,
            None,
            None,
            Some("agent"),
        ));
        let request = rsipstack::sip::Request {
            method: rsipstack::sip::Method::Invite,
            uri: "sip:1001@rustpbx.com".parse().unwrap(),
            version: rsipstack::sip::Version::V2,
            headers,
            body: Vec::new(),
        };
        let resolved = CallModule::resolve_inbound_session_id(
            &server, &cookie, &request, root, true,
        )
        .await
        .0;
        assert_eq!(
            resolved, root,
            "a cluster child leg must adopt a non-hex custom root from the peer UUI"
        );
    }

    /// A trunk reusing a correlation value while the previous call is still
    /// live must not collapse into the live session — the same back-off the
    /// cluster child-leg path applies. Falls through to Call-ID derivation.
    /// Opt-out contract only: default (`session_id_live_reentry_adopt = true`)
    /// adopts the live root as the same logical call re-entering — see
    /// `multi_hop_trunk_reentry_adopts_live_root_by_default`.
    #[tokio::test]
    async fn live_local_correlation_id_blocks_adoption() {
        use crate::proxy::active_call_registry::ActiveProxyCallEntry;
        use crate::proxy::tests::test_sip_session_regressions::build_session_with_cmd_rx_on;

        let _settings = SourceHeaderSettings::install(Some("X-Call-Session-Id"));
        let (server, _config) = create_test_server().await;
        let mut proxy_config = (*server.proxy_config.load_full()).clone();
        proxy_config.session_id_live_reentry_adopt = false;
        server.proxy_config.store(std::sync::Arc::new(proxy_config));
        let live_id = "ORD-88923";
        let dialplan = Dialplan::new(
            "previous-leg".to_string(),
            crate::proxy::tests::common::create_test_request(
                rsipstack::sip::Method::Invite,
                "alice",
                None,
                "rustpbx.com",
                None,
            ),
            DialDirection::Inbound,
        );
        let (_session, handle, _rx) = build_session_with_cmd_rx_on(server.clone(), dialplan).await;
        server.active_call_registry.upsert(
            ActiveProxyCallEntry {
                session_id: live_id.to_string(),
                caller: None,
                callee: None,
                direction: "inbound".to_string(),
                started_at: chrono::Utc::now(),
                answered_at: None,
                status: ActiveProxyCallStatus::Ringing,
            },
            handle,
        );

        let cookie = trunk_cookie();
        let request = source_header_invite(
            "X-Call-Session-Id",
            live_id,
            "aabbccddeeff00112233445566778899",
        );
        let resolved = CallModule::resolve_inbound_session_id(
            &server,
            &cookie,
            &request,
            "aabbccddeeff00112233445566778899",
            true,
        )
        .await
        .0;
        assert_ne!(
            resolved, live_id,
            "a live local session with the correlation id must block adoption"
        );
        assert_eq!(
            resolved, "aabbccddeeff00112233445566778899",
            "fall-through must land on the Call-ID derivation"
        );
    }

    /// A trusted trunk keeps its logical root while the first leg owns it.
    #[tokio::test]
    async fn multi_hop_trunk_reentry_keeps_live_root_as_correlation_by_default() {
        use crate::proxy::active_call_registry::{ActiveProxyCallEntry, ActiveProxyCallStatus};
        use crate::proxy::tests::test_sip_session_regressions::build_session_with_cmd_rx_on;

        // Production shapes: 16-hex root (that deployment runs
        // `session_id_length = 16`), the G-system correlation header, and
        // the SBC's rewritten Call-ID (host-qualified, not id-shaped).
        const ROOT: &str = "a859f71f1a805afa";
        const CORRELATION_HEADER: &str = "X-RustPBX-SessionID";
        const SBC_CALL_ID: &str = "138322115724112026155122@10.68.144.75";
        let (server, _config) = create_test_server().await;
        server.data_context.trunks.insert(
            "sbc-inbound".to_string(),
            crate::proxy::routing::TrunkConfig::default(),
        );
        let cookie = TransactionCookie::default();
        cookie.insert_extension(TrunkContext {
            id: Some(4),
            name: "sbc-inbound".to_string(),
            did_numbers: vec![],
        });
        let request = source_header_invite(CORRELATION_HEADER, ROOT, SBC_CALL_ID);

        // The prior R leg of the same logical call is still up (the
        // structural transfer overlap): adoption must keep the root id —
        // NOT mint a fresh one (the reported symptom).
        let dialplan = Dialplan::new(
            "prior-leg".to_string(),
            crate::proxy::tests::common::create_test_request(
                rsipstack::sip::Method::Invite,
                "alice",
                None,
                "rustpbx.com",
                None,
            ),
            DialDirection::Inbound,
        );
        let (_session, handle, _rx) = build_session_with_cmd_rx_on(server.clone(), dialplan).await;
        let now = chrono::Utc::now();
        server.active_call_registry.upsert(
            ActiveProxyCallEntry {
                session_id: ROOT.to_string(),
                caller: None,
                callee: None,
                direction: "inbound".to_string(),
                started_at: now,
                answered_at: Some(now),
                status: ActiveProxyCallStatus::Talking,
            },
            handle,
        );
        let (resolved, adopted_after_teardown) = {
            let _settings = SourceHeaderSettings::install_length(16, Some(CORRELATION_HEADER));
            let (resolved, correlation) = CallModule::resolve_inbound_session_id(
                &server, &cookie, &request, SBC_CALL_ID, true,
            ).await;
            assert_eq!(correlation.as_ref().map(|value| value.0.as_str()), Some(ROOT));
            server.active_call_registry.remove(ROOT);
            let adopted_after_teardown = CallModule::resolve_inbound_session_id(
                &server, &cookie, &request, SBC_CALL_ID, true,
            )
            .await
            .0;
            (resolved, adopted_after_teardown)
        };
        assert_ne!(
            resolved, ROOT,
            "a re-entering leg must not replace the live root's control ID"
        );
        assert_eq!(
            adopted_after_teardown, ROOT,
            "adoption must not depend on whether the prior leg is still live"
        );
    }

    /// Opt-out contract: `session_id_live_reentry_adopt = false` restores the
    /// unique-id back-off — the SBC's rewritten Call-ID is not id-shaped, so
    /// the fall-through MINTS a fresh id (exactly the production symptom the
    /// default-on path exists to prevent). Kept as a pinned contract for
    /// deployments that want collision conservatism.
    #[tokio::test]
    async fn live_reentry_adopt_disabled_backs_off() {
        use crate::proxy::active_call_registry::{ActiveProxyCallEntry, ActiveProxyCallStatus};
        use crate::proxy::tests::test_sip_session_regressions::build_session_with_cmd_rx_on;

        const ROOT: &str = "a859f71f1a805afa";
        const CORRELATION_HEADER: &str = "X-RustPBX-SessionID";
        const SBC_CALL_ID: &str = "138322115724112026155122@10.68.144.75";
        let (server, _config) = create_test_server().await;
        let mut proxy_config = (*server.proxy_config.load_full()).clone();
        proxy_config.session_id_live_reentry_adopt = false;
        server.proxy_config.store(std::sync::Arc::new(proxy_config));
        let cookie = TransactionCookie::default();
        cookie.insert_extension(TrunkContext {
            id: Some(4),
            name: "sbc-inbound".to_string(),
            did_numbers: vec![],
        });
        let request = source_header_invite(CORRELATION_HEADER, ROOT, SBC_CALL_ID);

        let dialplan = Dialplan::new(
            "prior-leg".to_string(),
            crate::proxy::tests::common::create_test_request(
                rsipstack::sip::Method::Invite,
                "alice",
                None,
                "rustpbx.com",
                None,
            ),
            DialDirection::Inbound,
        );
        let (_session, handle, _rx) = build_session_with_cmd_rx_on(server.clone(), dialplan).await;
        let now = chrono::Utc::now();
        server.active_call_registry.upsert(
            ActiveProxyCallEntry {
                session_id: ROOT.to_string(),
                caller: None,
                callee: None,
                direction: "inbound".to_string(),
                started_at: now,
                answered_at: Some(now),
                status: ActiveProxyCallStatus::Talking,
            },
            handle,
        );
        // Settings window wraps ONLY the synchronous resolution + the
        // id-shape assertion (normalize reads the installed length).
        let (resolved, id_shaped) = {
            let _settings = SourceHeaderSettings::install_length(16, Some(CORRELATION_HEADER));
            let resolved = CallModule::resolve_inbound_session_id(
                &server, &cookie, &request, SBC_CALL_ID, true,
            )
            .await
            .0;
            let id_shaped = crate::call::session_id::is_session_id_like(&resolved);
            (resolved, id_shaped)
        };
        assert_ne!(
            resolved, ROOT,
            "the opt-out must restore the live-occupancy back-off"
        );
        assert!(
            id_shaped,
            "fall-through must mint a fresh id-shaped session id (the production symptom)"
        );
    }

    /// R4 anchor: the full dial-direction decision table (one row per
    /// reachability shape, docs/reporting.md "registration identity first").
    #[test]
    fn dial_direction_table_covers_every_shape() {
        let d = dial_direction_from;
        // 1. Authenticated local user -> Internal if callee local, else Outbound.
        assert_eq!(d(true, true, false, false, false), Some(DialDirection::Internal));
        assert_eq!(d(true, false, false, true, false), Some(DialDirection::Outbound));
        assert_eq!(d(true, false, true, true, true), Some(DialDirection::Outbound));
        // 2. Recognized trunk -> Inbound regardless of URI realms.
        assert_eq!(d(false, false, true, true, true), Some(DialDirection::Inbound));
        assert_eq!(d(false, false, false, true, true), Some(DialDirection::Inbound));
        assert_eq!(d(false, false, false, false, true), Some(DialDirection::Inbound));
        // 3. Unauthenticated fallback -> From/To realms.
        assert_eq!(d(false, true, true, true, false), Some(DialDirection::Internal));
        assert_eq!(d(false, false, true, true, false), Some(DialDirection::Outbound));
        assert_eq!(d(false, false, true, false, false), Some(DialDirection::Outbound));
        assert_eq!(d(false, false, false, true, false), Some(DialDirection::Inbound));
        assert_eq!(d(false, false, false, false, false), None);
    }

    /// Regression matrix for the 2026-12-22 pre-prod incident (external trunk
    /// caller ID colliding with a local extension in `ExtensionUserBackend`).
    #[tokio::test]
    async fn extension_backend_trunk_inbound_not_hijacked_by_same_number_extension() {
        use crate::models::{department, extension, extension_department};
        use crate::proxy::routing::{DestConfig, RouteAction, RouteRule, TrunkConfig};
        use crate::proxy::server::SipServerBuilder;
        use crate::proxy::user_extension::ExtensionUserBackend;
        use sea_orm::{ActiveModelTrait, Database, Set};
        use sea_orm_migration::{MigrationTrait, SchemaManager};

        // Real SQLite ExtensionUserBackend (matches production shared-DB setup).
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let manager = SchemaManager::new(&db);
        department::Migration.up(&manager).await.unwrap();
        extension::Migration.up(&manager).await.unwrap();
        extension_department::Migration.up(&manager).await.unwrap();

        // Pre-existing local agent extension 1002.
        extension::ActiveModel {
            extension: Set("1002".to_string()),
            sip_password: Set(Some("secret".to_string())),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        let mut proxy_config = ProxyConfig::default();
        proxy_config.addr = "127.0.0.1".to_string();
        proxy_config.udp_port = Some(portpicker::pick_unused_port().unwrap_or(0));
        proxy_config.realms = Some(vec!["pbx.example.test".to_string()]);
        proxy_config.trunks.insert(
            "trunk-38".to_string(),
            TrunkConfig {
                dest: "sip:1.2.3.4:5060".to_string(),
                ..Default::default()
            },
        );
        proxy_config.trunks.insert(
            "outbound-trunk".to_string(),
            TrunkConfig {
                dest: "sip:5.6.7.8:5060".to_string(),
                ..Default::default()
            },
        );
        proxy_config.routes = Some(vec![
            RouteRule {
                name: "inbound-ivr-route".to_string(),
                source_trunks: vec!["trunk-38".to_string()],
                action: RouteAction {
                    dest: Some(DestConfig::Single("outbound-trunk".to_string())),
                    ..Default::default()
                },
                ..Default::default()
            },
            RouteRule {
                name: "outbound-default".to_string(),
                action: RouteAction {
                    dest: Some(DestConfig::Single("outbound-trunk".to_string())),
                    ..Default::default()
                },
                ..Default::default()
            },
        ]);
        let config = Arc::new(proxy_config);
        let server = SipServerBuilder::new(config.clone())
            // ttl = 0 so newly inserted extensions are visible immediately.
            .with_user_backend(Box::new(ExtensionUserBackend::new(db.clone(), 0, None)))
            .build()
            .await
            .unwrap();
        let server_ref = server.inner.clone();
        // Register local extension 1002 so direct calls to 1002 succeed.
        server_ref
            .locator
            .register("1002", Some("pbx.example.test"), Location {
                aor: "sip:1002@phone.invalid".parse().unwrap(),
                expires: 3600,
                ..Default::default()
            })
            .await
            .unwrap();
        let module = CallModule::new(config, server_ref.clone());

        let make_invite = |from_user: &str, from_host: &str, to_uri: &str| {
            let mut req = crate::proxy::tests::common::create_test_request(
                rsipstack::sip::Method::Invite,
                from_user,
                None,
                from_host,
                None,
            );
            let uri: rsipstack::sip::Uri = to_uri.parse().unwrap();
            req.uri = uri.clone();
            replace_to_header(&mut req, uri);
            req
        };

        let trunk_cookie = || {
            let cookie = TransactionCookie::default();
            cookie.insert_extension(TrunkContext {
                id: Some(38),
                name: "trunk-38".to_string(),
                did_numbers: vec![],
            });
            cookie
        };

        // Step 1: External trunk inbound, NO extension 900001 -> Inbound.
        {
            let req = make_invite("900001", "external.example.test", "sip:700001@pbx.example.test");
            let (mut tx, _ep) = crate::proxy::tests::common::create_transaction(req).await;
            let caller = SipUser::try_from(&tx).unwrap();
            let plan = module.build_dialplan(&mut tx, trunk_cookie(), &caller).await.unwrap();
            assert_eq!(plan.direction, DialDirection::Inbound);
        }

        // Step 2: Create extension 900001 (unregistered), same external trunk inbound -> Inbound.
        extension::ActiveModel {
            extension: Set("900001".to_string()),
            sip_password: Set(Some("secret".to_string())),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        {
            let req = make_invite("900001", "external.example.test", "sip:700001@pbx.example.test");
            let (mut tx, _ep) = crate::proxy::tests::common::create_transaction(req).await;
            let caller = SipUser::try_from(&tx).unwrap();
            let plan = module.build_dialplan(&mut tx, trunk_cookie(), &caller).await.unwrap();
            assert_eq!(plan.direction, DialDirection::Inbound);
        }

        // Step 3: Register extension 900001 on another terminal, still external trunk inbound -> Inbound.
        server_ref
            .locator
            .register("900001", Some("pbx.example.test"), Location {
                aor: "sip:900001@other-phone.invalid".parse().unwrap(),
                expires: 3600,
                ..Default::default()
            })
            .await
            .unwrap();
        {
            let req = make_invite("900001", "external.example.test", "sip:700001@pbx.example.test");
            let (mut tx, _ep) = crate::proxy::tests::common::create_transaction(req).await;
            let caller = SipUser::try_from(&tx).unwrap();
            let plan = module.build_dialplan(&mut tx, trunk_cookie(), &caller).await.unwrap();
            assert_eq!(plan.direction, DialDirection::Inbound);
        }

        // Step 4: External trunk inbound with same-number caller dialing local extension 1002 -> Inbound (not Internal).
        {
            let req = make_invite("900001", "external.example.test", "sip:1002@pbx.example.test");
            let (mut tx, _ep) = crate::proxy::tests::common::create_transaction(req).await;
            let caller = SipUser::try_from(&tx).unwrap();
            let plan = module.build_dialplan(&mut tx, trunk_cookie(), &caller).await.unwrap();
            assert_eq!(plan.direction, DialDirection::Inbound);
        }

        // Step 5: Authenticated agent 900001 dialing external number (arbitrary From host, even with shared trunk) -> Outbound.
        {
            let cookie = trunk_cookie();
            cookie.insert_extension(crate::call::cookie::AuthenticatedSipUser);
            let req = make_invite("900001", "phone.lan", "sip:700001@pbx.example.test");
            let (mut tx, _ep) = crate::proxy::tests::common::create_transaction(req).await;
            let caller = SipUser::try_from(&tx).unwrap();
            let plan = module.build_dialplan(&mut tx, cookie, &caller).await.unwrap();
            assert_eq!(plan.direction, DialDirection::Outbound);
        }

        // The HTTP backend represents an absent extension as AuthError::NotFound.
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            let app = axum::Router::new().fallback(|uri: axum::http::Uri| async move {
                if uri
                    .query()
                    .unwrap_or_default()
                    .starts_with("username=900001&")
                {
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({"username": "900001"})),
                    )
                } else {
                    (
                        axum::http::StatusCode::NOT_FOUND,
                        axum::Json(serde_json::json!({"reason":"not_found"})),
                    )
                }
            });
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let backend = crate::proxy::user_http::HttpUserBackend::new(
                &url,
                &None,
                &None,
                &None,
                &None,
                &None,
                &None,
                &None,
                &None,
                &Some(0),
                &None,
            );
            let mut cfg = (*server_ref.proxy_config.load_full()).clone();
            cfg.udp_port = portpicker::pick_unused_port();
            let cfg = Arc::new(cfg);
            let http = SipServerBuilder::new(cfg.clone())
                .with_user_backend(Box::new(backend))
                .build()
                .await
                .unwrap();
            let http_module = CallModule::new(cfg, http.inner.clone());
            let cookie = trunk_cookie();
            cookie.insert_extension(crate::call::cookie::AuthenticatedSipUser);
            let req = make_invite("900001", "phone.lan", "sip:700001@pbx.example.test");
            let (mut tx, _ep) = crate::proxy::tests::common::create_transaction(req).await;
            let caller = SipUser::try_from(&tx).unwrap();
            let plan = http_module
                .build_dialplan(&mut tx, cookie, &caller)
                .await
                .unwrap();
            assert_eq!(plan.direction, DialDirection::Outbound);
        }

        // Step 6: Authenticated agent 900001 dialing local extension 1002 -> Internal.
        {
            let cookie = TransactionCookie::default();
            cookie.insert_extension(crate::call::cookie::AuthenticatedSipUser);
            let req = make_invite("900001", "phone.lan", "sip:1002@pbx.example.test");
            let (mut tx, _ep) = crate::proxy::tests::common::create_transaction(req).await;
            let caller = SipUser::try_from(&tx).unwrap();
            let plan = module.build_dialplan(&mut tx, cookie, &caller).await.unwrap();
            assert_eq!(plan.direction, DialDirection::Internal);
        }

        // Step 7: Unauthenticated external-to-external INVITE spoofing 900001 -> 403 Forbidden.
        {
            let cookie = TransactionCookie::default();
            let req = make_invite("900001", "attacker.example.test", "sip:700001@other.example.test");
            let (mut tx, _ep) = crate::proxy::tests::common::create_transaction(req).await;
            let caller = SipUser::try_from(&tx).unwrap();
            let err = module.build_dialplan(&mut tx, cookie, &caller).await.unwrap_err();
            assert_eq!(err.status, Some(rsipstack::sip::StatusCode::Forbidden));
        }
    }
}
