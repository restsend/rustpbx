use crate::{
    config::{MediaProxyMode, RecordingAutoStartAt, RecordingPolicy, RecordingType, RouteResult},
    media::recorder::RecorderOption,
    proxy::routing::VideoPolicy,
};
use anyhow::Result;
use audio_codec::CodecType;
use dashmap::DashMap;
use parking_lot::Mutex;
use rsipstack::sip::{StatusCode, Transport};
use rsipstack::{
    dialog::{authenticate::Credential, invitation::InviteOption},
    transport::SipAddr,
};
use rustrtc::IceServer;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

pub const LOCATOR_EXPIRE_GRACE_SECS: i64 = 30;

pub mod adapters;
pub mod app;
pub mod concurrent_call_limiter;
pub mod cookie;
pub mod cps_limiter;
pub mod diversion;
pub mod domain;
pub mod policy;
pub mod realtime;
pub mod runtime;
pub mod session_id;
pub mod sip;
pub mod quality;
pub mod user;
pub mod uui;

#[cfg(test)]
mod call_test;
pub use cookie::{
    CalleeDisplayName, CalleeOfflineMarker, CallerPeerContext, MatchedRoute, OutboundTrunkContext,
    ReferReplacesContext, TransactionCookie, TrunkContext,
};

/// Attended-transfer REFER-Replaces chain: marker on the REPLACED (consult)
/// session — its CDR row is suppressed (the replacement session inherits the
/// root session id and carries the transferred call's record). The CC
/// call-session hook reads this marker from the session context extensions
/// and skips the `cc_calls` persist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CdrSuppressedMarker;

/// Local recording ownership transfer, including the successor's Drop safety net.
#[derive(Clone, Debug, Default)]
pub struct RecordingHandoff(std::sync::Arc<parking_lot::Mutex<RecordingHandoffState>>);

#[derive(Debug, Default)]
enum RecordingHandoffState {
    #[default]
    Pending,
    Delivered {
        identity: TransferredRecordIdentity,
        segments: Vec<crate::callrecord::RecordingSegment>,
    },
    Closed,
}

impl RecordingHandoff {
    pub(crate) fn deliver(
        &self,
        identity: TransferredRecordIdentity,
        segments: &mut Vec<crate::callrecord::RecordingSegment>,
        reply: tokio::sync::oneshot::Sender<bool>,
    ) -> bool {
        let mut state = self.0.lock();
        if !matches!(*state, RecordingHandoffState::Pending) {
            let _ = reply.send(false);
            return false;
        }
        if reply.send(true).is_err() {
            return false;
        }
        *state = RecordingHandoffState::Delivered {
            identity,
            segments: std::mem::take(segments),
        };
        true
    }

    pub(crate) fn committed_or_close(&self) -> bool {
        let mut state = self.0.lock();
        // The deadline can win while the acknowledgement is being delivered.
        // Decide ownership under the same lock as delivery.
        if matches!(*state, RecordingHandoffState::Delivered { .. }) {
            return true;
        }
        *state = RecordingHandoffState::Closed;
        false
    }

    pub(crate) fn take(
        &self,
    ) -> Option<(TransferredRecordIdentity, Vec<crate::callrecord::RecordingSegment>)> {
        match std::mem::replace(&mut *self.0.lock(), RecordingHandoffState::Closed) {
            RecordingHandoffState::Delivered { identity, segments } => Some((identity, segments)),
            _ => None,
        }
    }
}

/// Captured exact replaced actor; the logical root registry key can be reused.
#[derive(Clone)]
pub struct ReplacedSessionRecord {
    pub root_session_id: String,
    pub handle: crate::proxy::proxy_call::sip_session::SipSessionHandle,
    pub recordings: RecordingHandoff,
}

/// Persistent record ID adopted by a successfully replaced SIP session.
/// Read by the CC addon to key the transferred call's CDR row on the id the
/// replacement adopted.
#[derive(Clone, Debug)]
pub struct TransferredRecordIdentity(pub String);

/// Attended-transfer REFER-Replaces chain: marker on the REPLACEMENT session
/// — its target leg is a RFC 3891 auto-answered transfer. The CC hook admits
/// the connect even though the replaced dialog's release already pushed the
/// agent into Wrapup (the replacement is the agent's live call, not a stale
/// queue answer) so the transferred call keeps its agent-side recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReferReplacesMarker;
pub use user::SipUser;

/// Default hold audio that ships with config/sounds, relocated in Dockerfile to /app/sounds.
/// Agent-ringback tone: played to the *caller* once an agent's leg actually
/// returns 180 Ringing (`[proxy] queue_agent_ringback_enabled`). This is a
/// "ringing" sound on purpose — it must NOT be used as queue waiting music.
pub const DEFAULT_QUEUE_HOLD_AUDIO: &str = "sounds/phone-calling.wav";

/// Built-in queue waiting music (Chinese guzheng 五声 loop, **A 宫** — bright
/// and forward moving with a soft quarter-note bass pulse; 8 kHz mono, the
/// native telephone rate; original & royalty-free — regenerate with
/// `tools/gen_builtin_music.py`). Played while the caller is queued / no agent
/// is available, i.e. the "waiting" half of the queue experience.
/// `[proxy] queue_hold_music` overrides it.
pub const DEFAULT_QUEUE_WAIT_AUDIO: &str = "sounds/queue-waiting-8k.wav";

/// Built-in music for the party **on hold** (Chinese guzheng 五声 loop in a
/// deliberately **different key**: **D 宫**, slower and airier, so a caller can
/// tell "still queued" from "on hold" by ear alone; regenerate with
/// `tools/gen_builtin_music.py`). `[proxy] hold_music` overrides it. Distinct
/// from [`DEFAULT_QUEUE_HOLD_AUDIO`] (the agent ringback) so a held caller
/// never mistakes "hold" for "someone's phone is ringing".
pub const DEFAULT_HOLD_AUDIO: &str = "sounds/hold-music-8k.wav";
/// Default prompt played when a queue cannot find an available agent.
pub const DEFAULT_QUEUE_FAILURE_AUDIO: &str = "sounds/unavailable-phone.wav";

// --- Built-in voice prompts for queue events ---

pub const DEFAULT_QUEUE_TRANSFER_PROMPT_ZH: &str = "sounds/queue-transfer-zh.wav";
pub const DEFAULT_QUEUE_BUSY_PROMPT_ZH: &str = "sounds/queue-busy-zh.wav";
pub const DEFAULT_QUEUE_NO_ANSWER_PROMPT_ZH: &str = "sounds/queue-no-answer-zh.wav";

pub const DEFAULT_QUEUE_SERVICE_PROMPT_ZH: &str = "sounds/queue-service-zh.wav";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoicePrompts {
    #[serde(default)]
    pub transfer_prompt: Option<String>,
    #[serde(default)]
    pub busy_prompt: Option<String>,
    #[serde(default)]
    pub off_hours_prompt: Option<String>,
    #[serde(default)]
    pub no_answer_prompt: Option<String>,
    /// Audio file to play for queue-position announcement.
    /// The file should contain a pre-recorded message such as
    /// "You are number N in the queue" that the operator supplies.
    #[serde(default)]
    pub position_prompt: Option<String>,
    /// Audio file played before the final destination (voicemail/external number)
    /// when all escalation timeouts are exhausted.
    #[serde(default)]
    pub final_destination_prompt: Option<String>,
    /// Multi-stage comfort/reassurance prompts played during wait.
    #[serde(default)]
    pub comfort_prompts: Vec<ComfortPrompt>,
    /// Prompt played to the caller only, right after the agent connects.
    /// Accepts a local audio file path or an http(s) URL (e.g. a TTS-over-HTTP
    /// endpoint). Both forms may contain an `{agent}` placeholder replaced with
    /// the answering agent's display name (percent-encoded inside URLs).
    #[serde(default)]
    pub service_prompt: Option<String>,
    /// Prompt announcing the wait-for-callback option once
    /// `QueueCallbackConfig::offer_after_secs` of queue wait elapsed
    /// (e.g. "Press 2 if you'd like us to call you back"). Absent = the
    /// option is offered silently (the DTMF key still works past the
    /// threshold) — deployments without the recording keep the feature usable.
    #[serde(default)]
    pub callback_offer_prompt: Option<String>,
    /// Prompt played after the caller pressed the callback key, confirming
    /// the request was registered (e.g. "Your callback has been scheduled,
    /// goodbye"). The queue hangs up (BySystem) when this prompt completes.
    #[serde(default)]
    pub callback_confirm_prompt: Option<String>,
}

/// Wait-for-callback option offered to a queued caller after a configured
/// wait duration. **Disabled by default** — absent route-queue spec sections
/// and default-constructed configs never offer the option, so existing
/// deployments see no behavior change until an operator turns it on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueCallbackConfig {
    /// Master switch. `false` (the default everywhere) = the queue behaves
    /// exactly as before the feature existed.
    #[serde(default)]
    pub enabled: bool,
    /// Queue wait (seconds, measured from this queue entry's enqueue instant)
    /// after which the callback option becomes available: the offer prompt
    /// plays once (when configured) and the DTMF key starts being accepted.
    #[serde(default = "default_callback_offer_after_secs")]
    pub offer_after_secs: u64,
    /// DTMF key the caller presses to request the callback (default `"2"`).
    #[serde(default = "default_callback_dtmf_key")]
    pub dtmf_key: String,
}

fn default_callback_offer_after_secs() -> u64 {
    30
}

fn default_callback_dtmf_key() -> String {
    "2".to_string()
}

impl Default for QueueCallbackConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            offer_after_secs: default_callback_offer_after_secs(),
            dtmf_key: default_callback_dtmf_key(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComfortPrompt {
    pub audio_file: String,
    /// Interval in seconds between consecutive plays of this prompt.
    #[serde(default = "default_comfort_interval")]
    pub interval_secs: u32,
}

fn default_comfort_interval() -> u32 {
    30
}

impl VoicePrompts {
    fn for_lang(suffix: &str) -> Self {
        Self {
            transfer_prompt: Some(format!("sounds/queue-transfer-{suffix}.wav")),
            busy_prompt: Some(format!("sounds/queue-busy-{suffix}.wav")),
            off_hours_prompt: Some(format!("sounds/queue-off-hours-{suffix}.wav")),
            no_answer_prompt: Some(format!("sounds/queue-no-answer-{suffix}.wav")),
            position_prompt: None,
            final_destination_prompt: None,
            comfort_prompts: Vec::new(),
            service_prompt: None,
            callback_offer_prompt: None,
            callback_confirm_prompt: None,
        }
    }

    pub fn zh() -> Self {
        Self::for_lang("zh")
    }

    pub fn en() -> Self {
        Self::for_lang("en")
    }
}

impl Default for VoicePrompts {
    fn default() -> Self {
        Self::zh()
    }
}

#[derive(Clone, Default)]
pub struct Location {
    pub aor: rsipstack::sip::Uri,
    pub expires: u32,
    pub destination: Option<SipAddr>,
    pub last_modified: Option<Instant>,
    pub supports_webrtc: bool,
    pub credential: Option<Credential>,
    pub headers: Option<Vec<rsipstack::sip::Header>>,
    pub registered_username: Option<String>,
    pub registered_realm: Option<String>,
    pub registered_aor: Option<rsipstack::sip::Uri>,
    pub contact_raw: Option<String>,
    pub contact_params: Option<HashMap<String, String>>,
    pub path: Option<Vec<rsipstack::sip::Uri>>,
    pub service_route: Option<Vec<rsipstack::sip::Uri>>,
    pub instance_id: Option<String>,
    pub gruu: Option<String>,
    pub temp_gruu: Option<String>,
    pub reg_id: Option<String>,
    pub transport: Option<Transport>,
    pub user_agent: Option<String>,
    pub home_proxy: Option<SipAddr>,
    /// Outbound trunk selected by the route table for this target (if any).
    /// Carried on the resolved location so per-target outbound INVITEs can
    /// stamp the trunk's session-id correlation header
    /// (`session_id_header`) even when the context never reaches the
    /// session-level dialplan extensions (dynamic legs / transfer targets).
    pub outbound_trunk: Option<OutboundTrunkContext>,
}

/// One routed or sequential destination, including its overrides and retry policy.
#[derive(Clone)]
pub struct DialAttempt {
    pub location: Location,
    /// None inherits the shared dialplan caller.
    pub caller: Option<rsipstack::sip::Uri>,
    pub hints: Option<Arc<crate::config::DialplanHints>>,
    /// Per-attempt dial ring timeout (e.g. from trunk `max_ring_time`).
    /// Independent of the call-wide `Dialplan::max_ring_time`.
    pub max_ring_time: Option<Duration>,
    /// None advances after failure; an empty status-code list stops retry.
    pub retry_policy: Option<crate::proxy::routing::RetryPolicy>,
}

impl From<Location> for DialAttempt {
    fn from(location: Location) -> Self {
        Self { location, caller: None, hints: None, max_ring_time: None, retry_policy: None }
    }
}

/// Preserve trunk rewrites from routing in the destination used for dialing.
impl From<crate::config::RouteTarget> for DialAttempt {
    fn from(target: crate::config::RouteTarget) -> Self {
        let option = target.option;
        let max_ring_time = target.hints.as_ref().and_then(|hints| hints.max_ring_time);
        Self {
            location: Location {
                aor: option.callee,
                destination: option.destination,
                credential: option.credential,
                headers: option.headers,
                ..Default::default()
            },
            caller: Some(option.caller),
            hints: target.hints.map(Arc::new),
            max_ring_time,
            // A routed target without a policy never advances.
            retry_policy: Some(target.retry_policy.unwrap_or_default()),
        }
    }
}

impl Location {
    /// Whether a dial to this resolved location must be delivered through the
    /// registration's REMOTE home node (`true`) or locally (`false`).
    ///
    /// Single source of truth for "the endpoint is not registered on this
    /// machine": `home_proxy` is stamped at REGISTER time with the owning
    /// node's cluster-internal address, so a mismatch against this node's
    /// identity means the INVITE (and the dialog) leave for another node —
    /// which then owns the leg-role attribution for that leg
    /// (`SipSession::route_via_home_proxy`, queue agent dialing).
    ///
    /// The self check compares the registration's home address against this
    /// node's deterministic identity: the cluster-internal address resolved
    /// from `[cluster].peers` when available, otherwise the default contact
    /// URI. Live endpoint addresses must NOT be consulted here
    /// (see `SipSession::route_via_home_proxy` for the full rationale).
    pub fn routes_via_remote_home_proxy(
        &self,
        cluster_enabled: bool,
        self_ident: Option<&SipAddr>,
    ) -> bool {
        if !cluster_enabled {
            return false;
        }
        let Some(home_proxy) = self.home_proxy.as_ref() else {
            return false;
        };
        let result = match self_ident {
            Some(self_addr) => self_addr.addr.to_string() != home_proxy.addr.to_string(),
            // Unknown self identity: deliver through the home node, which is
            // authoritative for its own registrations.
            None => true,
        };
        tracing::debug!(
            cluster_enabled,
            home_proxy = ?home_proxy,
            self_ident = ?self_ident,
            aor = %self.aor,
            registered_aor = ?self.registered_aor,
            destination = ?self.destination,
            routes_via_home = result,
            "routes_via_remote_home_proxy decision"
        );
        result
    }
}

impl std::fmt::Debug for DialAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DialAttempt")
            .field("callee", &self.location.aor)
            .field("caller", &self.caller)
            .field("hints", &self.hints)
            .field("max_ring_time", &self.max_ring_time)
            .field("retry_policy", &self.retry_policy)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let is_webrtc = if self.supports_webrtc { ",webrtc" } else { "" };
        // Fall back to the AOR only when no raw contact is present — avoid
        // materializing the string on every log line otherwise.
        let contact: std::borrow::Cow<'_, str> = match self.contact_raw.as_deref() {
            Some(raw) => std::borrow::Cow::Borrowed(raw),
            None => std::borrow::Cow::Owned(self.aor.to_string()),
        };
        let home = self
            .home_proxy
            .as_ref()
            .map(|h| format!("[home={}]", h))
            .unwrap_or_default();
        match &self.destination {
            Some(d) => write!(f, "({} -> {} {}{})", contact, d, is_webrtc, home),
            None => write!(f, "({} -> ? {}{})", contact, is_webrtc, home),
        }
    }
}

impl std::fmt::Debug for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Location")
            .field("aor", &self.aor)
            .field("expires", &self.expires)
            .field("destination", &self.destination)
            .field("last_modified", &self.last_modified)
            .field("supports_webrtc", &self.supports_webrtc)
            .field("headers", &self.headers)
            .field("registered_username", &self.registered_username)
            .field("registered_realm", &self.registered_realm)
            .field("registered_aor", &self.registered_aor)
            .field("contact_raw", &self.contact_raw)
            .field("contact_params", &self.contact_params)
            .field("path", &self.path)
            .field("service_route", &self.service_route)
            .field("instance_id", &self.instance_id)
            .field("gruu", &self.gruu)
            .field("temp_gruu", &self.temp_gruu)
            .field("reg_id", &self.reg_id)
            .field("transport", &self.transport)
            .field("user_agent", &self.user_agent)
            .field("home_proxy", &self.home_proxy)
            .field(
                "credential",
                &self.credential.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl Location {
    pub fn binding_key(&self) -> String {
        if let Some(instance) = &self.instance_id {
            return format!("{}|instance={}", self.aor, instance);
        }
        if let Some(gruu) = &self.gruu {
            return format!("{}|gruu={}", self.aor, gruu);
        }
        self.aor.to_string()
    }

    pub fn is_expired_at(&self, now: Instant) -> bool {
        if self.expires == 0 {
            return true;
        }
        if let Some(last_modified) = self.last_modified {
            let ttl = std::time::Duration::from_secs(
                self.expires as u64 + LOCATOR_EXPIRE_GRACE_SECS as u64,
            );
            return now.duration_since(last_modified) >= ttl;
        }
        false
    }
}

#[derive(Clone, Debug)]
pub enum DialStrategy {
    Sequential(Vec<DialAttempt>),
    Parallel(Vec<Location>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferEndpoint {
    /// Raw SIP URI or plain extension number.
    Uri(String),
    Queue(String),
    /// Route through call routing and start the matched application.
    RoutePoint(String),
    /// Forward to an IVR project by name (config/ivr/<name>.toml).
    Ivr(String),
    /// Forward to a voicemail mailbox identified by extension.
    Voicemail(String),
    /// Conference room identified by ID.
    Conference(String),
    /// Start the realtime (AI voice) app with a `[[realtime]]` preset name.
    Realtime(String),
}

impl TransferEndpoint {
    /// Stable type tag used by RWI transfer events (`transfer_target_type`).
    pub fn kind(&self) -> &'static str {
        match self {
            TransferEndpoint::Uri(_) => "sip",
            TransferEndpoint::Queue(_) => "queue",
            TransferEndpoint::RoutePoint(_) => "route_point",
            TransferEndpoint::Ivr(_) => "ivr",
            TransferEndpoint::Voicemail(_) => "voicemail",
            TransferEndpoint::Conference(_) => "conference",
            TransferEndpoint::Realtime(_) => "realtime",
        }
    }

    /// Parse a prefix‑based destination string.
    ///
    /// Handles `queue:`, `toivr:`, `ivr:`, `voicemail:`, `conference:`,
    /// `realtime:`. Plain strings (no recognised prefix) are returned as
    /// `Uri(String)`. Does **not** add a `sip:` scheme – callers that need it
    /// should use [`build_sip_uri`] afterwards.
    pub fn parse(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return None;
        }

        let prefixes: &[(&str, fn(String) -> TransferEndpoint)] = &[
            ("queue:", |v| TransferEndpoint::Queue(v)),
            ("toivr:", |v| TransferEndpoint::RoutePoint(v)),
            ("ivr:", |v| TransferEndpoint::Ivr(v)),
            ("voicemail:", |v| TransferEndpoint::Voicemail(v)),
            ("conference:", |v| TransferEndpoint::Conference(v)),
            ("realtime:", |v| TransferEndpoint::Realtime(v)),
        ];

        for (prefix, ctor) in prefixes {
            if trimmed.len() >= prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix)
            {
                let name = trimmed[prefix.len()..].trim();
                if name.is_empty() {
                    return None;
                }
                return Some(ctor(name.to_string()));
            }
        }

        Some(TransferEndpoint::Uri(trimmed.to_string()))
    }
}

impl std::fmt::Display for TransferEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransferEndpoint::Uri(uri) => write!(f, "{}", uri),
            TransferEndpoint::Queue(name) => write!(f, "queue:{}", name),
            TransferEndpoint::RoutePoint(name) => write!(f, "toivr:{}", name),
            TransferEndpoint::Ivr(name) => write!(f, "ivr:{}", name),
            TransferEndpoint::Voicemail(ext) => write!(f, "voicemail:{}", ext),
            TransferEndpoint::Conference(id) => write!(f, "conference:{}", id),
            TransferEndpoint::Realtime(preset) => write!(f, "realtime:{}", preset),
        }
    }
}

/// Classify a raw transfer target string into the RWI `transfer_target_type`
/// vocabulary: `queue` | `ivr` | `route_point` | `voicemail` | `conference` |
/// `bridge` | `sip`. Returns `None` for empty/unparseable targets.
pub fn transfer_target_kind(target: &str) -> Option<String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bridge:")
        || trimmed.len() >= 12 && trimmed[..12].eq_ignore_ascii_case("voip_bridge:")
    {
        return Some("bridge".to_string());
    }
    TransferEndpoint::parse(trimmed).map(|endpoint| endpoint.kind().to_string())
}

/// Normalize a SIP URI target string by adding the `sip:` scheme and default
/// realm when the host part is missing.
///
/// Rules:
/// - `"sip:user@host"` → unchanged
/// - `"sip:user"`      → `"sip:user@<realm>"`
/// - `"sips:host:5061"` → unchanged
/// - `"user@host"`     → `"sip:user@host"`
/// - `"user"`          → `"sip:user@<realm>"`
/// - `"tel:+"`         → unchanged
pub fn build_sip_uri(target: &str, realm: &str) -> String {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return format!("sip:anonymous@{}", realm);
    }

    if let Some(address) = crate::proxy::routing::strip_sip_scheme(trimmed) {
        let authority = address.split([';', '?']).next().unwrap_or(address);
        if address.contains('@') || authority.contains(':') {
            trimmed.to_string()
        } else {
            format!("{trimmed}@{realm}")
        }
    } else if trimmed
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("tel:"))
    {
        trimmed.to_string()
    } else if trimmed.contains('@') {
        // "user@host" → "sip:user@host"
        format!("sip:{}", trimmed)
    } else {
        // "user" → "sip:user@realm"
        format!("sip:{}@{}", trimmed, realm)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallForwardingMode {
    Always,
    WhenBusy,
    WhenNoAnswer,
}

pub const CALL_FORWARDING_TIMEOUT_MIN_SECS: u64 = 5;
pub const CALL_FORWARDING_TIMEOUT_MAX_SECS: u64 = 120;
pub const CALL_FORWARDING_TIMEOUT_DEFAULT_SECS: u64 = 30;

#[derive(Debug, Clone)]
pub struct CallForwardingConfig {
    pub mode: CallForwardingMode,
    pub endpoint: TransferEndpoint,
    pub timeout: Duration,
}

impl CallForwardingConfig {
    pub fn new(mode: CallForwardingMode, endpoint: TransferEndpoint, timeout_secs: u64) -> Self {
        let clamped = timeout_secs.clamp(
            CALL_FORWARDING_TIMEOUT_MIN_SECS,
            CALL_FORWARDING_TIMEOUT_MAX_SECS,
        );
        let timeout = Duration::from_secs(clamped);
        Self {
            mode,
            endpoint,
            timeout,
        }
    }

    pub fn clamp_timeout(value: i64) -> u64 {
        if value <= 0 {
            return CALL_FORWARDING_TIMEOUT_DEFAULT_SECS;
        }
        value.clamp(
            CALL_FORWARDING_TIMEOUT_MIN_SECS as i64,
            CALL_FORWARDING_TIMEOUT_MAX_SECS as i64,
        ) as u64
    }
}

impl DialStrategy {
    pub fn locations(&self) -> Vec<Location> {
        match self {
            Self::Sequential(attempts) => attempts.iter().map(|attempt| attempt.location.clone()).collect(),
            Self::Parallel(locations) => locations.clone(),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Sequential(attempts) => attempts.is_empty(),
            Self::Parallel(locations) => locations.is_empty(),
        }
    }
}

impl std::fmt::Display for DialStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DialStrategy::Sequential(locations) => {
                write!(
                    f,
                    "Sequential: [{}]",
                    locations
                        .iter()
                        .map(|l| l.location.aor.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
            DialStrategy::Parallel(locations) => {
                write!(
                    f,
                    "Parallel: [{}]",
                    locations
                        .iter()
                        .map(|l| l.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueHoldConfig {
    pub audio_file: Option<String>,
    pub loop_playback: bool,
}

impl Default for QueueHoldConfig {
    fn default() -> Self {
        Self {
            audio_file: None,
            loop_playback: true,
        }
    }
}

impl QueueHoldConfig {
    pub fn with_audio_file(mut self, file: String) -> Self {
        self.audio_file = Some(file);
        self
    }

    pub fn with_loop_playback(mut self, loop_playback: bool) -> Self {
        self.loop_playback = loop_playback;
        self
    }
}

/// Fill a queue plan's wait audio from the PBX-wide default
/// (`queue_wait_music()` = `[proxy] queue_hold_music` > built-in
/// `sounds/queue-waiting-8k.wav`) when the queue has no audio of its own.
///
/// Priority: per-queue `[proxy.queues.<name>.hold].audio_file` > global
/// default. An existing hold config keeps its `loop_playback` setting — only
/// the missing audio file is filled. When this leaves the hold audio unset,
/// downstream behavior is unchanged (skill-group queues still fall back to
/// the built-in ringback in the app factory; plain route queues stay silent).
///
/// The wait audio is deliberately distinct from the agent ringback
/// (`DEFAULT_QUEUE_HOLD_AUDIO`): a queued caller must not mistake "waiting
/// for an agent" for "an agent's phone is ringing".
pub fn apply_queue_hold_music_default(plan: &mut QueuePlan, global: Option<String>) {
    let needs_file = match plan.hold.as_ref() {
        None => true,
        Some(hold) => hold.audio_file.is_none(),
    };
    if needs_file && let Some(file) = global {
        let base = plan.hold.take().unwrap_or_default();
        plan.hold = Some(base.with_audio_file(file));
    }
}

#[derive(Debug, Clone)]
pub enum QueueFallbackAction {
    /// Reuse existing failure behaviors
    Failure(FailureAction),
    /// Redirect to a specific SIP URI (e.g., external voicemail)
    Redirect { target: rsipstack::sip::Uri },
}

/// Resolved busy-wait (camp-on) policy carried on the dialplan. Populated from
/// a forward route's `[busy_wait]` table. When the callee rejects the INVITE
/// with 486 Busy, the session keeps the caller parked with looping hold audio
/// and re-dials the target(s) until free or `max_wait` elapses.
#[derive(Debug, Clone)]
pub struct BusyWaitPlan {
    /// Total wait budget. `None` waits indefinitely.
    pub max_wait: Option<Duration>,
    /// Delay between re-dial attempts.
    pub retry_interval: Duration,
    /// Early-media audio looped to the caller while waiting.
    pub hold_audio: String,
}

impl Default for BusyWaitPlan {
    fn default() -> Self {
        Self {
            max_wait: Some(Duration::from_secs(60)),
            retry_interval: Duration::from_secs(5),
            // Camp-on (busy wait) is a *waiting* phase, not a ringback.
            hold_audio: DEFAULT_QUEUE_WAIT_AUDIO.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct QueuePlan {
    pub accept_immediately: bool,
    pub passthrough_ringback: bool,
    pub hold: Option<QueueHoldConfig>,
    pub fallback: Option<QueueFallbackAction>,
    pub dial_strategy: Option<DialStrategy>,
    pub ring_timeout: Option<Duration>,
    pub label: Option<String>,
    pub voice_prompts: Option<VoicePrompts>,
    pub queue_name: String,
    /// Per-call ACD queue priority (higher preempts earlier waiters, 0 =
    /// default). Carried from app params (`StartApp("queue", …)` / outbound
    /// `on_answer: enqueue`) through `queue_joined` and the shared-queue row.
    pub priority: u32,
    /// Wait-for-callback option resolved from the route-queue spec
    /// (`None` = not enabled — the overwhelming default; existing specs have
    /// no callback section at all).
    pub callback: Option<QueueCallbackConfig>,
    /// Opening hours (`[schedule]` on the route queue). A call arriving
    /// outside them is handled as "queue unavailable": the caller hears the
    /// unavailable prompt and the queue's fallback runs at once. `None` =
    /// always open.
    pub schedule: Option<crate::call::app::schedule::Schedule>,
}

impl Default for QueuePlan {
    fn default() -> Self {
        Self {
            accept_immediately: false,
            passthrough_ringback: false,
            // No wait audio of its own: `apply_queue_hold_music_default`
            // fills it from `[proxy] queue_hold_music` / `hold_music`, and
            // skill-group queues fall back to the built-in ringback in the
            // app factory when nothing is configured. Carrying the ringback
            // here made every queued caller hear the "agent ringing" tone.
            hold: None,
            fallback: Some(QueueFallbackAction::Failure(
                FailureAction::PlayThenHangup {
                    audio_file: DEFAULT_QUEUE_FAILURE_AUDIO.to_string(),
                    use_early_media: false,
                    status_code: StatusCode::TemporarilyUnavailable,
                    reason: Some("All agents are currently unavailable".to_string()),
                },
            )),
            dial_strategy: None,
            ring_timeout: None,
            label: None,
            voice_prompts: None,
            queue_name: String::new(),
            priority: 0,
            callback: None,
            schedule: None,
        }
    }
}

impl QueuePlan {
    /// Replace the built-in wait audio only for synthesized plans without
    /// explicit queue settings. Configured queues use missing-audio filling.
    pub(crate) fn with_default_hold_music(mut self, global: Option<String>) -> Self {
        if let Some(file) = global {
            let hold = self.hold.take().unwrap_or_default();
            self.hold = Some(hold.with_audio_file(file));
        }
        self
    }

    /// Display id for queue lifecycle events (`queue_joined`, `queue_left`,
    /// ...) — the label when present, otherwise the queue name. MUST stay in
    /// sync with the `QueueConfig::name` the queue app factory builds from
    /// this plan, so every event of one queue entry reports the same id.
    pub fn display_queue_id(&self) -> String {
        self.label
            .clone()
            .unwrap_or_else(|| self.queue_name.clone())
    }

    /// Build a single-target plan from `StartApp("queue", params)` app params.
    ///
    /// Used by the command-path queue start (RWI `app.start`, outbound
    /// `on_answer: enqueue`) where no dialplan-resolved `PendingQueuePlan`
    /// exists. `params.queue` accepts:
    ///
    /// - `skill-group:<id>` — passed through; the session resolves candidates
    ///   via the agent registry (`resolve_custom_targets`)
    /// - a SIP URI (`sip:…`/`sips:…`) — dialed directly (resolved through the
    ///   locator when the agent is registered)
    /// - a bare name — mapped to `skill-group:<name>`
    ///
    /// Returns the plan plus the optional ACD priority (kept separately — the
    /// session stores it as a session extension for ACD consumers).
    pub fn from_app_params(params: &serde_json::Value) -> Result<(Self, Option<u32>)> {
        let queue = params
            .get("queue")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("queue app params require a non-empty `queue`"))?;
        let target = if queue.starts_with("skill-group:") || queue.starts_with("sip:") {
            queue.to_string()
        } else {
            format!("skill-group:{queue}")
        };
        let aor: rsipstack::sip::Uri = target
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid queue target '{target}': {e:?}"))?;
        let priority = params
            .get("priority")
            .and_then(|v| {
                // Numeric is canonical; tolerate numeric strings too — some
                // producers stringify app params into maps before sending
                // (`"priority": "3"`), which must not silently drop the value.
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .and_then(|v| u32::try_from(v).ok());
        let plan = Self {
            dial_strategy: Some(DialStrategy::Sequential(vec![Location {
                aor,
                contact_raw: Some(target),
                ..Default::default()
            }].into_iter().map(Into::into).collect())),
            queue_name: queue.to_string(),
            priority: priority.unwrap_or(0),
            ..Default::default()
        };
        Ok((plan, priority))
    }
}

/// Clamp a wire-level `u32` priority into the engine/DB `i32` domain without
/// sign wrap-around: values above `i32::MAX` saturate at `i32::MAX` (a plain
/// `as i32` cast would negate them and invert the ordering).
pub fn clamp_priority_u32_to_i32(priority: u32) -> i32 {
    i32::try_from(priority).unwrap_or(i32::MAX)
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum DialplanFlow {
    Targets(DialStrategy),
    Queue {
        plan: QueuePlan,
        next: Box<DialplanFlow>,
    },
    /// Route directly to a call application (voicemail, IVR, etc.)
    Application {
        app_name: String,
        app_params: Option<serde_json::Value>,
        auto_answer: bool,
    },
}

impl DialplanFlow {
    fn replace_terminal(current: DialplanFlow, new_terminal: DialplanFlow) -> DialplanFlow {
        match current {
            DialplanFlow::Queue { plan, next } => DialplanFlow::Queue {
                plan,
                next: Box::new(Self::replace_terminal(*next, new_terminal)),
            },
            _ => new_terminal,
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Targets(strategy) => strategy.is_empty(),
            Self::Queue { .. } | Self::Application { .. } => false,
        }
    }

    fn all_webrtc_target(&self) -> bool {
        match self {
            Self::Targets(strategy) => {
                let targets = strategy.locations();
                !targets.is_empty() && targets.iter().all(|loc| loc.supports_webrtc)
            }
            Self::Queue { plan, next } => {
                if let Some(strategy) = &plan.dial_strategy {
                    if !strategy.is_empty() {
                        return strategy.locations().iter().all(|loc| loc.supports_webrtc);
                    }
                }
                next.all_webrtc_target()
            }
            Self::Application { .. } => false,
        }
    }

    pub(crate) fn find_targets(&self) -> Option<Vec<Location>> {
        match self {
            Self::Targets(strategy) => Some(strategy.locations()),
            Self::Queue { next, .. } => next.find_targets(),
            Self::Application { .. } => None,
        }
    }

    /// The user whose phones this call rings: every dial target is a
    /// registered contact of that one user. `None` when any target is not a
    /// registration (trunk, external URI), targets belong to different users,
    /// there are no targets, or the flow is a queue or an application.
    pub(crate) fn registered_owner(&self) -> Option<(String, Option<String>)> {
        let Self::Targets(strategy) = self else {
            return None;
        };
        let mut owner: Option<(String, Option<String>)> = None;
        for location in strategy.locations() {
            let target_owner = (
                location.registered_username.clone()?,
                location.registered_realm.clone(),
            );
            match &owner {
                None => owner = Some(target_owner),
                Some(known) if *known == target_owner => {}
                Some(_) => return None,
            }
        }
        owner
    }


}
/// Recording configuration for call control
#[derive(Debug, Clone)]
pub struct CallRecordingConfig {
    /// Enable call recording
    pub enabled: bool,
    /// Recording configuration
    pub option: Option<RecorderOption>,
    /// Automatically install the selected recorder at `auto_start_at`.
    pub auto_start: bool,
    /// Signaling point at which automatic recording installs its backend.
    pub auto_start_at: RecordingAutoStartAt,
    /// Delete the recording of an unanswered call; nothing is uploaded.
    pub discard_unanswered: bool,
    /// Where media is captured: `local`/`http`/`s3` → WAV file; `sipflow` →
    /// SipflowRecorder. SIP signalling always goes to `[sipflow]` when configured.
    pub recording_type: RecordingType,
    /// Legacy direct stereo channel swap: callee→left when true.
    /// Deprecated in favour of [`Self::stereo_mode`]; honoured only when no
    /// layer configures a stereo mode.
    /// Default (false): caller→left, callee→right.
    pub stereo_swap: bool,
    /// Channel assignment policy (`caller_left`/`callee_left`/`external_left`/
    /// `external_right`).
    /// Supersedes the legacy `stereo_swap` when configured. `None` inherits
    /// the per-call policy / global policy; the `external_*` policies are
    /// resolved per call by the session (see `SipSession::external_party_on_left`).
    pub stereo_mode: Option<crate::media::recorder::StereoChannelMode>,
}

impl Default for CallRecordingConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// The recording policy in force for a call, and whether its full-call auto
/// recorder is configured to run — both as resolved when the plan was built
/// (server-wide or config-file policy, merged with the route's overrides,
/// after the scope rules and selectors).
///
/// Carried on the plan and on the session so that an addon can decide its
/// own recording scope for the call synchronously: at the moments addons
/// decide (an agent connecting, a queue dispatching) the session's command
/// loop may not be servicing requests, so asking it would time out.
#[derive(Debug, Clone)]
pub struct EffectiveRecordingPolicy {
    pub policy: RecordingPolicy,
    pub full_call_auto: bool,
}

impl EffectiveRecordingPolicy {
    /// The operator's explicit answer for a scope, if any.
    pub fn scope_decision(
        &self,
        scope: &crate::config::RecordingScope,
    ) -> crate::config::RecordingScopeDecision {
        self.policy.scope_decision(scope)
    }
}

impl CallRecordingConfig {
    pub fn new() -> Self {
        Self {
            enabled: false,
            option: None,
            auto_start: true,
            auto_start_at: RecordingAutoStartAt::default(),
            discard_unanswered: false,
            recording_type: RecordingType::Local,
            stereo_swap: false,
            stereo_mode: None,
        }
    }

    pub fn uses_file_media(&self) -> bool {
        self.recording_type.is_file_media()
    }

    pub fn with_config(mut self, config: RecorderOption) -> Self {
        self.option = Some(config);
        self
    }
}

/// Failure handling strategy for call control
#[derive(Debug, Clone)]
pub enum FailureAction {
    /// Hangup with specific status code
    Hangup {
        code: Option<StatusCode>,
        reason: Option<String>,
    },

    /// Play audio file and then hangup
    PlayThenHangup {
        /// Audio file to play
        audio_file: String,

        /// Whether to use 183 early media (true) or 200 OK (false) for playback
        use_early_media: bool,

        /// Final status code to send after playback
        status_code: StatusCode,

        /// Optional reason phrase
        reason: Option<String>,
    },

    /// Transfer to another destination
    Transfer(TransferEndpoint),
}

impl Default for FailureAction {
    fn default() -> Self {
        Self::Hangup {
            code: None,
            reason: None,
        }
    }
}

/// Resolved per-leg media network settings (advertised SDP IP, socket bind IP,
/// and RTP port range). SIP Contact/Via policy is deliberately separate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaNetworkConfig {
    pub external_ip: Option<String>,
    pub bind_ip: Option<String>,
    pub rtp_start_port: Option<u16>,
    pub rtp_end_port: Option<u16>,
}

impl From<&MediaConfig> for MediaNetworkConfig {
    fn from(media: &MediaConfig) -> Self {
        Self {
            external_ip: media.external_ip.clone(),
            bind_ip: media.bind_ip.clone(),
            rtp_start_port: media.rtp_start_port,
            rtp_end_port: media.rtp_end_port,
        }
    }
}

/// Media configuration for call control
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaConfig {
    /// Media proxy mode
    pub proxy_mode: MediaProxyMode,
    pub external_ip: Option<String>,
    pub bind_ip: Option<String>,
    pub rtp_start_port: Option<u16>,
    pub rtp_end_port: Option<u16>,
    pub webrtc_port_start: Option<u16>,
    pub webrtc_port_end: Option<u16>,
    pub ice_servers: Option<Vec<IceServer>>,
    pub enable_latching: bool,
    pub probation_max_packets: Option<u8>,
    /// Video policy: pass-through or strip video from SDP
    /// T.38 UDPTL relay (mode B) override from the trunk config.
    pub t38_relay: Option<bool>,
    pub video_policy: Option<VideoPolicy>,
    /// Emit low-level comfort noise instead of digital silence when a leg's
    /// egress has no source (defaults to true). Disable to keep true digital
    /// silence (e.g. for `is_silence`/tone tests).
    pub comfort_noise: bool,
    /// Comfort-noise level in dBFS (default -35.0). Ignored when
    /// `comfort_noise` is false.
    pub comfort_noise_level_db: f32,
    /// Per-call SIP Contact policy (from network profile). Falls back to the
    /// server default when unset.
    #[serde(skip)]
    pub sip_contact: Option<crate::config::SipContactConfig>,
    /// Advertise (and check) only TURN relay candidates on this call's
    /// WebRTC legs. For deployments where the PBX host sits behind a NAT
    /// that passes a single STUN binding on its host candidate but cannot
    /// sustain the DTLS handshake. Defaults to false.
    #[serde(default)]
    pub relay_only: bool,
    /// Advertise `a=ice-lite` in the SDP of this call's plain-RTP legs (see
    /// `crate::media::leg::LegConfig::enable_ice_lite`). Answering as an
    /// ICE-lite agent lets strict full-ICE peers (e.g. Teams Direct Routing
    /// SBCs) that never fall back to plain RTP establish connectivity via
    /// their own STUN checks. WebRTC legs are unaffected — they always run
    /// full ICE. Session-wide: precedence is global `[media] ice_lite` < per-extension
    /// detection < per-trunk override. Defaults to false.
    #[serde(default)]
    pub ice_lite: bool,
    /// Max seconds to wait for a WebRTC leg's ICE+DTLS before degrading the
    /// fast-path relay to transcoding. Unset = 5s default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_ready_timeout_secs: Option<u64>,
    /// Zero-inbound-RTP stall window on a connected bridge leg before
    /// flagging `proxy.media_stalled` (trace + RWI). Unset = 15s; 0 disables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_detect_secs: Option<u64>,
    /// Periodic `media_health` call-trace snapshot interval in seconds.
    /// Unset = 30s; 0 disables periodic snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_trace_interval_secs: Option<u64>,
    /// Per-leg inbound-RTP stall watcher (`proxy.ingress_stalled`): when a
    /// leg that HAS received media goes silent this many seconds — ANY
    /// phase, including the pre-bridge IVR/queue wait the bridge health
    /// monitor cannot see — a WARN fires and a CDR/RWI error edge is
    /// reported once per leg. The companion `proxy.media_stalled` only
    /// covers "bridge leg never received anything". Unset = 10s; 0 disables
    /// the watcher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress_stall_warn_secs: Option<u64>,
    #[serde(default)]
    pub quality_stats: crate::media::quality_stats::QualityStatsConfig,
    pub volume_stats: crate::media::volume_stats::VolumeStatsConfig,
    /// In-band audio DTMF detection policy (see `RtpConfig::inband_dtmf`).
    /// Defaults to `auto` (detect on legs without a negotiated
    /// telephone-event).
    #[serde(default)]
    pub inband_dtmf: crate::media::inband_dtmf::InbandDtmfMode,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaConfig {
    pub fn new() -> Self {
        Self {
            t38_relay: None,
            proxy_mode: MediaProxyMode::Auto,
            external_ip: None,
            bind_ip: None,
            rtp_start_port: None,
            rtp_end_port: None,
            webrtc_port_start: None,
            webrtc_port_end: None,
            ice_servers: None,
            enable_latching: true,
            probation_max_packets: None,
            video_policy: None,
            comfort_noise: true,
            comfort_noise_level_db: -35.0,
            sip_contact: None,
            relay_only: false,
            ice_lite: false,
            relay_ready_timeout_secs: None,
            stall_detect_secs: None,
            media_trace_interval_secs: None,
            ingress_stall_warn_secs: None,
            quality_stats: Default::default(),
            volume_stats: Default::default(),
            inband_dtmf: Default::default(),
        }
    }

    pub fn with_video_policy(mut self, policy: Option<VideoPolicy>) -> Self {
        self.video_policy = policy;
        self
    }

    pub fn with_proxy_mode(mut self, mode: MediaProxyMode) -> Self {
        self.proxy_mode = mode;
        self
    }

    pub fn with_external_ip(mut self, ip: Option<String>) -> Self {
        self.external_ip = ip;
        self
    }

    pub fn with_bind_ip(mut self, ip: Option<String>) -> Self {
        self.bind_ip = ip;
        self
    }

    pub fn with_enable_latching(mut self, enable: bool) -> Self {
        self.enable_latching = enable;
        self
    }

    pub fn with_probation_max_packets(mut self, packets: Option<u8>) -> Self {
        self.probation_max_packets = packets;
        self
    }

    pub fn with_ice_servers(mut self, servers: Option<Vec<IceServer>>) -> Self {
        self.ice_servers = servers;
        self
    }

    pub fn with_ice_lite(mut self, enable: bool) -> Self {
        self.ice_lite = enable;
        self
    }

    pub fn with_relay_ready_timeout_secs(mut self, secs: Option<u64>) -> Self {
        self.relay_ready_timeout_secs = secs;
        self
    }

    pub fn with_stall_detect_secs(mut self, secs: Option<u64>) -> Self {
        self.stall_detect_secs = secs;
        self
    }

    pub fn with_media_trace_interval_secs(mut self, secs: Option<u64>) -> Self {
        self.media_trace_interval_secs = secs;
        self
    }

    pub fn with_ingress_stall_warn_secs(mut self, secs: Option<u64>) -> Self {
        self.ingress_stall_warn_secs = secs;
        self
    }

    pub fn with_volume_stats(
        mut self,
        config: crate::media::volume_stats::VolumeStatsConfig,
    ) -> Self {
        self.volume_stats = config;
        self
    }

    pub fn with_quality_stats(
        mut self,
        config: crate::media::quality_stats::QualityStatsConfig,
    ) -> Self {
        self.quality_stats = config;
        self
    }

    pub fn with_comfort_noise(mut self, enabled: bool, level_db: f32) -> Self {
        self.comfort_noise = enabled;
        self.comfort_noise_level_db = level_db;
        self
    }

    pub fn with_inband_dtmf(mut self, mode: crate::media::inband_dtmf::InbandDtmfMode) -> Self {
        self.inband_dtmf = mode;
        self
    }

    pub fn with_rtp_start_port(mut self, start: Option<u16>) -> Self {
        self.rtp_start_port = start;
        self
    }
    pub fn with_rtp_end_port(mut self, end: Option<u16>) -> Self {
        self.rtp_end_port = end;
        self
    }
    pub fn with_webrtc_start_port(mut self, start: Option<u16>) -> Self {
        self.webrtc_port_start = start;
        self
    }
    pub fn with_webrtc_end_port(mut self, end: Option<u16>) -> Self {
        self.webrtc_port_end = end;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialDirection {
    Outbound, // 1. Outbound call initiated by us, usually to a PSTN gateway or another relay server
    Inbound,  // 2. Inbound call received by us, usually from a PSTN gateway
    Internal, // 3. User to user call, both sides are internal
}

impl std::fmt::Display for DialDirection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DialDirection::Outbound => write!(f, "outbound"),
            DialDirection::Inbound => write!(f, "inbound"),
            DialDirection::Internal => write!(f, "internal"),
        }
    }
}

/// Adapter-provided context to store before the first call event.
#[derive(Clone, Debug)]
pub(crate) struct InitialUserData(pub serde_json::Map<String, serde_json::Value>);

pub struct Dialplan {
    pub direction: DialDirection,
    pub call_id: Option<String>,
    pub session_id: Option<String>,
    /// Whether the global session id (RFC 7989) participates in this call.
    ///
    /// Set by the inbound routing layer for every non-P2P flow (queue, IVR,
    /// app, forwarding, trunk in/out). When `true` the session injects the
    /// normalized `session_id` as the `Session-ID` local-uuid on every
    /// outgoing leg. Plain P2P extension dialling keeps this `false` — no
    /// Session-ID is generated or injected (legacy behaviour).
    pub session_id_enabled: bool,
    pub caller_display_name: Option<String>,
    pub caller: Option<rsipstack::sip::Uri>,
    pub flow: DialplanFlow,
    /// Max ring time for call setup/ringback phase. `None` (default) disables
    /// the ring timeout — the call rings until answered or the caller cancels.
    pub max_ring_time: Option<Duration>,
    pub original: Arc<rsipstack::sip::Request>,
    // Enhanced call control options
    /// Recording configuration
    pub recording: CallRecordingConfig,
    /// Optional route/trunk-specific recording policy override.
    pub recording_policy: Option<RecordingPolicy>,
    /// Media configuration (callee/egress leg network; caller leg uses `caller_media_network`)
    pub media: MediaConfig,
    /// Resolved media network settings for the original caller (A-leg), seeded
    /// from the global / default-profile baseline (`with_media`) and overridden
    /// only by an inbound trunk, isolated from outbound trunk overrides on `media`.
    pub caller_media_network: MediaNetworkConfig,
    /// Maximum call duration
    pub max_call_duration: Option<Duration>,
    /// RTP timeout per direction (None = use proxy default)
    pub rtp_timeout: Option<Duration>,
    /// What to do when a call fails
    pub failure_action: FailureAction,
    /// Enable SIP flow recording (SIP message logging)
    pub enable_sipflow: bool,

    pub call_forwarding: Option<CallForwardingConfig>,
    /// Diversion chain (RFC 5806 `Diversion` / RFC 7044 `History-Info`):
    /// seeded from the inbound INVITE's diversion headers and grown by one
    /// entry per forwarding hop this server performs. Rendered onto outgoing
    /// legs when diversion headers are enabled (globally or per trunk).
    pub diversion_chain: Vec<crate::call::diversion::DiversionEntry>,
    /// Whether the dialed user has voicemail enabled (`voicemail_disabled ==
    /// false`). Decides voicemail for an offline callee, which has no phones to
    /// ring; a failed dial instead uses the owner of the targets it rang (see
    /// [`DialplanFlow::registered_owner`]). Defaults to `false`.
    pub voicemail_enabled: bool,

    pub route_invite: Option<Box<dyn RouteInvite>>,
    /// Resolved at routing time: controls whether custom headers from the
    /// original INVITE are forwarded to the callee INVITE.
    ///
    /// - `Some(rule)` — forward the original request's custom (non-standard)
    ///   headers according to the rule (internal destinations default to `All`).
    /// - `None` — do not forward any original custom headers (external trunk
    ///   default). `build_target_invite_option` may fall back to a per-target
    ///   resolution when this is unset (app/queue/fork legs).
    pub header_passthrough: Option<crate::proxy::routing::HeaderPassthrough>,
    pub extensions: http::Extensions,
    pub allow_codecs: Vec<CodecType>,
    pub passthrough_failure: bool,
    /// Custom (non-standard) SDP `a=` attribute pass-through for the active
    /// target's trunk path — source and destination trunk settings AND'd
    /// together during routing (`true` when no trunk gate applies, the
    /// default). Consumed by the media offer/answer rewrite points.
    pub passthrough_custom_sdp_attrs: bool,

    /// Per-session override for routing app/transfer/RWI-originated calls
    /// through the route table. `None` falls back to the global
    /// `ProxyConfig.route_originated_calls`. Stamped by dialplan inspectors /
    /// routing rules; never set by the inbound routing path itself (which
    /// already ran `match_invite`).
    pub route_originated_calls: Option<bool>,

    /// Optional per-trunk ringback/early-media audio configuration
    pub audio_profile: Option<crate::proxy::routing::RingbackAudio>,

    /// Busy-wait (camp-on) policy from a forward route's `[busy_wait]` table.
    /// When set, a 486 Busy from the callee parks the caller with hold audio
    /// and re-dials the targets until free or the wait budget expires.
    pub busy_wait: Option<BusyWaitPlan>,

    /// Resolved diversion-header rendering policy for the active target
    /// (per-trunk overrides over the global `[proxy]` flags), stamped when
    /// routing hints are applied. `None` → the session falls back to globals.
    pub diversion_policy: Option<crate::proxy::routing::DiversionPolicy>,

    /// Per-trunk override to advertise `Supported: 100rel` (RFC 3262 / PRACK)
    /// on outbound INVITEs (`None` inherits global `proxy.support_prack`).
    pub support_prack: Option<bool>,

    /// Headers modified/added by routing (rewrite rules, trunk config, HTTP router).
    /// When present, these take priority over the original SIP request headers
    /// when building CallInfo for application flows (IVR, voicemail, etc.).
    pub routed_headers: Option<Vec<rsipstack::sip::Header>>,

    /// Concurrency slots acquired by routing policy checks. Released by the
    /// session on hangup/teardown. Held in an `Arc<Mutex<..>>` so the shared
    /// `Arc<Dialplan>` (inside `CallContext`) can still drain them on cleanup.
    pub concurrency_holds: Arc<Mutex<Vec<crate::call::policy::ConcurrencyHold>>>,
    /// All concurrent-call permits acquired during routing.
    /// The session explicitly releases the shared lease during cleanup.
    pub concurrent_call_lease: concurrent_call_limiter::ConcurrentCallLease,
}

impl std::fmt::Debug for Dialplan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dialplan")
            .field("direction", &self.direction)
            .field("session_id", &self.session_id)
            .field("caller", &self.caller)
            .field("flow", &self.flow)
            .field("max_ring_time", &self.max_ring_time)
            .field("recording", &self.recording)
            .field("media", &self.media)
            .field("caller_media_network", &self.caller_media_network)
            .field("max_call_duration", &self.max_call_duration)
            .field("rtp_timeout", &self.rtp_timeout)
            .field("enable_sipflow", &self.enable_sipflow)
            .field("header_passthrough", &self.header_passthrough)
            .field("diversion_hops", &self.diversion_chain.len())
            .finish()
    }
}

impl Dialplan {
    /// The call's recording shape. The plan's tagged shape as built; the
    /// live three-way fact is session state (see
    /// `SipSession::call_shape`), not something written back into the plan,
    /// which is shared behind an `Arc`.
    pub fn call_shape(&self) -> crate::config::CallShape {
        self.extensions
            .get::<crate::config::CallShape>()
            .copied()
            .unwrap_or_else(|| crate::config::CallShape::classify(&self.direction))
    }

    /// Build runtime options for a new routed attempt. The routing service has
    /// already run; its owner and call-lifetime permits stay on the original
    /// plan/session. Policy holds are shared for the normal teardown path.
    pub(crate) fn fork_for_target(&self) -> Self {
        Self {
            direction: self.direction,
            call_id: self.call_id.clone(),
            session_id: self.session_id.clone(),
            session_id_enabled: self.session_id_enabled,
            caller_display_name: self.caller_display_name.clone(),
            caller: self.caller.clone(),
            flow: self.flow.clone(),
            max_ring_time: self.max_ring_time,
            original: self.original.clone(),
            recording: self.recording.clone(),
            recording_policy: self.recording_policy.clone(),
            media: self.media.clone(),
            caller_media_network: self.caller_media_network.clone(),
            max_call_duration: self.max_call_duration,
            rtp_timeout: self.rtp_timeout,
            failure_action: self.failure_action.clone(),
            enable_sipflow: self.enable_sipflow,
            call_forwarding: self.call_forwarding.clone(),
            diversion_chain: self.diversion_chain.clone(),
            voicemail_enabled: self.voicemail_enabled,
            route_invite: None,
            header_passthrough: self.header_passthrough.clone(),
            extensions: self.extensions.clone(),
            allow_codecs: self.allow_codecs.clone(),
            passthrough_failure: self.passthrough_failure,
            passthrough_custom_sdp_attrs: self.passthrough_custom_sdp_attrs,
            route_originated_calls: self.route_originated_calls,
            audio_profile: self.audio_profile.clone(),
            busy_wait: self.busy_wait.clone(),
            diversion_policy: self.diversion_policy,
            support_prack: self.support_prack,
            routed_headers: self.routed_headers.clone(),
            concurrency_holds: self.concurrency_holds.clone(),
            concurrent_call_lease: Default::default(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.flow.is_empty()
    }

    pub fn all_webrtc_target(&self) -> bool {
        self.flow.all_webrtc_target()
    }

    /// Short flow description for trace messages: `dial 2 targets`,
    /// `dial 3 targets (parallel)`, `queue`, `app:ivr`.
    fn flow_summary(&self) -> String {
        match &self.flow {
            DialplanFlow::Targets(DialStrategy::Sequential(targets)) => {
                format!("dial {} target(s)", targets.len())
            }
            DialplanFlow::Targets(DialStrategy::Parallel(targets)) => {
                format!("dial {} target(s) (parallel)", targets.len())
            }
            DialplanFlow::Queue { .. } => "queue".to_string(),
            DialplanFlow::Application { app_name, .. } => format!("app:{app_name}"),
        }
    }

    /// One-line summary of the resolved dialplan, used as the `dialplan`
    /// trace-event message.
    pub fn summary_line(&self) -> String {
        format!(
            "Dialplan resolved: {} → {}, media proxy={:?}, recording={}",
            self.direction,
            self.flow_summary(),
            format!("{:?}", self.media.proxy_mode).to_lowercase(),
            if self.recording.enabled {
                format!("{:?}", self.recording.recording_type).to_lowercase()
            } else {
                "off".to_string()
            },
        )
    }

    /// Structured snapshot of the effective dialplan parameters, persisted as
    /// `metadata["dialplan"]` so CDRs explain which RTP/WebRTC/recording
    /// configuration governed the call. `None` fields are omitted; secrets
    /// (ICE credentials) are never included.
    pub fn snapshot_json(&self) -> serde_json::Value {
        let media = &self.media;
        let recording = &self.recording;
        let mut snapshot = serde_json::json!({
            "direction": self.direction.to_string(),
            "flow": self.flow_summary(),
            "enable_sipflow": self.enable_sipflow,
            "session_id_enabled": self.session_id_enabled,
            "media": {
                "proxy_mode": media.proxy_mode,
                "enable_latching": media.enable_latching,
                "comfort_noise": media.comfort_noise,
                "comfort_noise_level_db": media.comfort_noise_level_db,
                "relay_only": media.relay_only,
                "ice_lite": media.ice_lite,
            },
            "recording": {
                "enabled": recording.enabled,
                "auto_start": recording.auto_start,
                "auto_start_at": recording.auto_start_at,
                "discard_unanswered": recording.discard_unanswered,
                "recording_type": recording.recording_type,
                "stereo_swap": recording.stereo_swap,
            },
        });
        let obj = snapshot.as_object_mut().expect("snapshot is an object");
        // Optional scalars — omitted when unset.
        if let Some(secs) = self.max_ring_time {
            obj.insert(
                "max_ring_time_secs".to_string(),
                serde_json::json!(secs.as_secs()),
            );
        }
        if let Some(secs) = self.max_call_duration {
            obj.insert(
                "max_call_duration_secs".to_string(),
                serde_json::json!(secs.as_secs()),
            );
        }
        if let Some(secs) = self.rtp_timeout {
            obj.insert(
                "rtp_timeout_secs".to_string(),
                serde_json::json!(secs.as_secs()),
            );
        }
        if !self.allow_codecs.is_empty() {
            obj.insert(
                "allow_codecs".to_string(),
                serde_json::json!(
                    self.allow_codecs
                        .iter()
                        .map(|c| format!("{c:?}").to_lowercase())
                        .collect::<Vec<_>>()
                ),
            );
        }
        // Media optional fields.
        if let Some(media_obj) = obj.get_mut("media").and_then(|m| m.as_object_mut()) {
            if let Some(ip) = media.external_ip.as_ref() {
                media_obj.insert("external_ip".to_string(), serde_json::json!(ip));
            }
            if let Some(ip) = media.bind_ip.as_ref() {
                media_obj.insert("bind_ip".to_string(), serde_json::json!(ip));
            }
            if let Some(port) = media.rtp_start_port {
                media_obj.insert("rtp_start_port".to_string(), serde_json::json!(port));
            }
            if let Some(port) = media.rtp_end_port {
                media_obj.insert("rtp_end_port".to_string(), serde_json::json!(port));
            }
            if let Some(port) = media.webrtc_port_start {
                media_obj.insert("webrtc_port_start".to_string(), serde_json::json!(port));
            }
            if let Some(port) = media.webrtc_port_end {
                media_obj.insert("webrtc_port_end".to_string(), serde_json::json!(port));
            }
            if let Some(packets) = media.probation_max_packets {
                media_obj.insert(
                    "probation_max_packets".to_string(),
                    serde_json::json!(packets),
                );
            }
            if let Some(policy) = media.video_policy.as_ref() {
                media_obj.insert("video_policy".to_string(), serde_json::json!(policy));
            }
            if let Some(secs) = media.relay_ready_timeout_secs {
                media_obj.insert(
                    "relay_ready_timeout_secs".to_string(),
                    serde_json::json!(secs),
                );
            }
            if let Some(secs) = media.stall_detect_secs {
                media_obj.insert("stall_detect_secs".to_string(), serde_json::json!(secs));
            }
            if let Some(servers) = media.ice_servers.as_ref().filter(|s| !s.is_empty()) {
                media_obj.insert(
                    "ice_servers".to_string(),
                    serde_json::json!(
                        servers
                            .iter()
                            .flat_map(|s| s.urls.iter())
                            .collect::<Vec<_>>()
                    ),
                );
            }
        }
        // Recording optional fields.
        if let Some(rec_obj) = obj.get_mut("recording").and_then(|r| r.as_object_mut()) {
            if let Some(mode) = recording.stereo_mode.as_ref() {
                rec_obj.insert(
                    "stereo_mode".to_string(),
                    serde_json::json!(format!("{mode:?}")),
                );
            }
        }
        snapshot
    }
    /// Create a new dialplan with basic configuration
    pub fn new(
        session_id: String,
        original: rsipstack::sip::Request,
        direction: DialDirection,
    ) -> Self {
        Self {
            direction,
            session_id: Some(session_id),
            session_id_enabled: false,
            call_id: None,
            original: Arc::new(original),
            caller_display_name: None,
            caller: None,
            flow: DialplanFlow::Targets(DialStrategy::Sequential(vec![])),
            max_ring_time: None,
            recording: CallRecordingConfig::default(),
            recording_policy: None,
            media: MediaConfig::default(),
            caller_media_network: MediaNetworkConfig::default(),
            max_call_duration: Some(Duration::from_secs(3600)), // 1 hour
            rtp_timeout: None,
            failure_action: FailureAction::default(),
            enable_sipflow: true, // Enable SIP flow recording by default
            call_forwarding: None,
            diversion_chain: Vec::new(),
            voicemail_enabled: false,
            route_invite: None,
            header_passthrough: None,
            extensions: http::Extensions::new(),
            allow_codecs: vec![],
            passthrough_failure: false,
            passthrough_custom_sdp_attrs: true,
            route_originated_calls: None,
            audio_profile: None,
            busy_wait: None,
            diversion_policy: None,
            support_prack: None,
            routed_headers: None,
            concurrency_holds: Arc::new(Mutex::new(Vec::new())),
            concurrent_call_lease: concurrent_call_limiter::ConcurrentCallLease::default(),
        }
    }

    /// Set the caller URI
    pub fn with_caller(mut self, caller: rsipstack::sip::Uri) -> Self {
        self.caller = Some(caller);
        self
    }
    /// Enable RFC 7989 Session-ID participation for this call.
    pub fn with_session_id_enabled(mut self, enabled: bool) -> Self {
        self.session_id_enabled = enabled;
        self
    }
    pub fn with_targets(mut self, targets: DialStrategy) -> Self {
        self.set_terminal_flow(DialplanFlow::Targets(targets));
        self
    }

    pub fn with_application(
        mut self,
        app_name: String,
        app_params: Option<serde_json::Value>,
        auto_answer: bool,
    ) -> Self {
        self.flow = DialplanFlow::Application {
            app_name,
            app_params,
            auto_answer,
        };
        self
    }

    pub fn with_recording(mut self, recording: CallRecordingConfig) -> Self {
        self.recording = recording;
        self
    }

    pub fn with_media(mut self, media: MediaConfig) -> Self {
        self.caller_media_network = MediaNetworkConfig::from(&media);
        self.media = media;
        self
    }

    pub fn with_failure_action(mut self, action: FailureAction) -> Self {
        self.failure_action = action;
        self
    }

    /// Set max call duration
    pub fn with_max_call_duration(mut self, duration: Duration) -> Self {
        self.max_call_duration = Some(duration);
        self
    }

    pub fn with_route_invite(mut self, route: Box<dyn RouteInvite>) -> Self {
        self.route_invite = Some(route);
        self
    }

    pub fn with_call_forwarding(mut self, config: Option<CallForwardingConfig>) -> Self {
        self.call_forwarding = config;
        self
    }

    /// Seed the diversion chain from the inbound INVITE's diversion headers
    /// (no-op when the request carries none).
    pub fn with_diversion_chain_from_request(
        mut self,
        request: &rsipstack::sip::Request,
    ) -> Self {
        self.diversion_chain = crate::call::diversion::parse_diversion_chain(request);
        self
    }

    /// Append a diversion hop; the counter continues from the chain length.
    pub fn push_diversion(
        &mut self,
        uri: impl Into<String>,
        reason: Option<crate::call::diversion::DiversionReason>,
    ) {
        let mut entry = crate::call::diversion::DiversionEntry::new(uri, reason);
        entry.counter = self.diversion_chain.len() as u32 + 1;
        self.diversion_chain.push(entry);
    }

    pub fn with_passthrough_failure(mut self, enabled: bool) -> Self {
        self.passthrough_failure = enabled;
        self
    }

    /// Override whether app/transfer/RWI-originated calls on this session are
    /// routed through the route table. `None` (default) falls back to the
    /// global `ProxyConfig.route_originated_calls`.
    pub fn with_route_originated_calls(mut self, enabled: Option<bool>) -> Self {
        self.route_originated_calls = enabled;
        self
    }

    /// Merge routing hints (concurrency holds + concurrent-call lease) into
    /// the dialplan so the session releases them on teardown. Used by paths
    /// that run `match_invite` outside the inbound `build_dialplan` flow (e.g.
    /// RWI originate).
    pub fn with_hints(mut self, hints: impl std::borrow::Borrow<crate::config::DialplanHints>) -> Self {
        let hints = hints.borrow();
        *self.concurrency_holds.lock() = hints.concurrency_holds.clone();
        self.concurrent_call_lease = hints.concurrent_call_lease.take();
        self
    }

    pub fn with_queue(mut self, queue: QueuePlan) -> Self {
        let current = std::mem::replace(
            &mut self.flow,
            DialplanFlow::Targets(DialStrategy::Sequential(vec![])),
        );
        self.flow = DialplanFlow::Queue {
            plan: queue,
            next: Box::new(current),
        };
        self
    }

    pub fn with_extension<T: Clone + Send + Sync + 'static>(mut self, val: T) -> Self {
        self.extensions.insert(val);
        self
    }

    /// Get all target locations regardless of strategy
    pub fn get_all_targets(&self) -> Option<Vec<Location>> {
        self.flow.find_targets()
    }

    pub fn first_target(&self) -> Option<Location> {
        self.get_all_targets().and_then(|targets| targets.into_iter().next())
    }

    fn set_terminal_flow(&mut self, new_terminal: DialplanFlow) {
        let current = std::mem::replace(
            &mut self.flow,
            DialplanFlow::Targets(DialStrategy::Sequential(vec![])),
        );
        self.flow = DialplanFlow::replace_terminal(current, new_terminal);
    }

    /// A custom header is one SIP itself does not define: rsipstack leaves it
    /// unparsed and its name carries the `X-` or `P-` prefix (`X-Smart2Agent`,
    /// `P-Early-Media`). Only custom headers are ever copied between legs, so
    /// standard ones (`Require`, `Identity`, the parsed `P-Asserted-Identity`)
    /// never are.
    pub fn is_custom_header(header: &rsipstack::sip::Header) -> bool {
        match header {
            rsipstack::sip::Header::Other(name, _) => name
                .get(..2)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("x-") || prefix.eq_ignore_ascii_case("p-")),
            _ => false,
        }
    }

    /// Select which custom headers (see [`Self::is_custom_header`]) of one leg's
    /// message are copied onto the other leg's: the original INVITE onto a
    /// callee INVITE, or a callee 18x/2xx onto the caller's response.
    ///
    /// Headers already present in `existing` (by case-insensitive name) are not
    /// duplicated.
    pub fn select_passthrough_headers(
        original_headers: &[rsipstack::sip::Header],
        existing: &[rsipstack::sip::Header],
        rule: &crate::proxy::routing::HeaderPassthrough,
    ) -> Vec<rsipstack::sip::Header> {
        let mut selected = Vec::new();
        for header in original_headers {
            if !Self::is_custom_header(header) {
                continue;
            }
            let name = header.name();
            if !rule.allows(name) {
                continue;
            }
            if existing.iter().any(|h| h.name().eq_ignore_ascii_case(name)) {
                continue;
            }
            selected.push(header.clone());
        }
        selected
    }
}

#[async_trait::async_trait]
pub trait RouteInvite: Sync + Send {
    async fn route_invite(
        &self,
        option: InviteOption,
        origin: &rsipstack::sip::Request,
        direction: &DialDirection,
        cookie: &TransactionCookie,
    ) -> Result<RouteResult>;
}

/// Routing state for managing stateful load balancing
#[derive(Debug)]
pub struct RoutingState {
    /// Round-robin counters for each destination group
    round_robin_counters: Arc<DashMap<String, usize>>,
    pub policy_guard: Option<Arc<crate::call::policy::PolicyGuard>>,
}

impl Default for RoutingState {
    fn default() -> Self {
        Self::new()
    }
}

impl RoutingState {
    pub fn new() -> Self {
        Self {
            round_robin_counters: Arc::new(DashMap::new()),
            policy_guard: None,
        }
    }

    /// Get the next trunk index for round-robin selection
    pub fn next_round_robin_index(&self, destination_key: &str, trunk_count: usize) -> usize {
        if trunk_count == 0 {
            return 0;
        }

        let mut entry = self
            .round_robin_counters
            .entry(destination_key.to_string())
            .or_insert(0);
        let r = *entry % trunk_count;
        *entry += 1;
        r
    }
}
