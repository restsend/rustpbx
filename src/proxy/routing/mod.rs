use crate::{
    call::{
        DialDirection, DialStrategy, Location, concurrent_call_limiter::ConcurrentCallLimiter,
        cps_limiter::CpsLimiter,
    },
    config::RecordingPolicy,
};
use anyhow::{Result, anyhow};
use ipnet::IpNet;
use regex::Regex;
use rsipstack::sip::prelude::HeadersExt;
use rsipstack::sip::{Host, StatusCode, Uri};
use rsipstack::transport::SipAddr;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::net::lookup_host;

pub mod error_catalog;
pub mod http;
pub mod http_error_catalog;
pub mod inspector_stack;
pub mod matcher;
pub mod stack;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConfigOrigin {
    #[default]
    Embedded,
    File(String),
}

impl ConfigOrigin {
    pub fn embedded() -> Self {
        Self::Embedded
    }

    pub fn from_file(path: impl Into<String>) -> Self {
        Self::File(path.into())
    }
}

/// When a failed sequential target may advance to the next target. A target
/// that rings past its trunk's `max_ring_time` fails with 408.
#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Final SIP failure responses that allow another target. Empty disables retry.
    #[serde(default)]
    pub status_codes: Vec<u16>,
}

impl RetryPolicy {
    pub fn validate(&self) -> Result<()> {
        if self.status_codes.iter().any(|code| !(300..=699).contains(code)) {
            return Err(anyhow!("retry status codes must be final SIP failure codes (300–699)"));
        }
        Ok(())
    }
}

/// Resolved diversion-header rendering policy for an outgoing target:
/// per-trunk overrides merged over the global defaults. Carried on
/// [`DialplanHints`] so the session applies it when building the outgoing
/// INVITE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiversionPolicy {
    /// Render the RFC 5806 `Diversion` header.
    pub diversion_headers: bool,
    /// Render the RFC 7044 `History-Info` header.
    pub history_info: bool,
}

impl DiversionPolicy {
    /// Globals with per-trunk overrides applied on top.
    pub fn resolve(global_diversion: bool, global_history: bool, override_: Option<Self>) -> Self {
        match override_ {
            Some(policy) => policy,
            None => Self {
                diversion_headers: global_diversion,
                history_info: global_history,
            },
        }
    }
}

/// Single trunk configuration
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct TrunkConfig {
    pub dest: String,
    pub backup_dest: Option<String>,
    /// Outbound proxy (`host[:port]` or SIP URI) that trunk REGISTERs are
    /// sent through; `dest` stays the registrar in Request-URI/From/To and
    /// is not resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbound_proxy: Option<String>,
    /// User part of the REGISTER identity; also the default Digest username.
    pub username: Option<String>,
    /// Independent Digest username, e.g. an IMS private identity including its domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_username: Option<String>,
    pub password: Option<String>,
    #[serde(
        default,
        alias = "allow_codecs",
        alias = "audio_codecs",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub codec: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_calls: Option<u32>,
    /// Runtime-only concurrent-call limiter built from `max_calls`.
    #[serde(skip)]
    pub concurrent_call_limiter: Option<Arc<ConcurrentCallLimiter>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cps: Option<u32>,
    /// Runtime-only CPS limiter built from `max_cps`.
    #[serde(skip)]
    pub cps_limiter: Option<Arc<CpsLimiter>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight: Option<u32>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<TrunkDirection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inbound_hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<RecordingPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incoming_from_user_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incoming_to_user_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<crate::models::policy::PolicySpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub register_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub register_expires: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub register_extra_headers: Option<std::collections::HashMap<String, String>>,
    #[serde(default = "default_rewrite_hostport")]
    pub rewrite_hostport: bool,
    /// Automatically append PAI using the original caller URI for this trunk.
    /// Disabled when unset, independently of authentication credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_p_asserted_identity: Option<bool>,
    /// Per-trunk override of the global `proxy.support_prack`: advertise
    /// `Supported: 100rel` (RFC 3262 / PRACK) on outbound INVITEs to this
    /// trunk. Inherits global `proxy.support_prack` (default `false`) when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub support_prack: Option<bool>,
    /// Whether this trunk's UA executes REFER-with-Replaces (the standard
    /// attended-transfer transferee role: receive REFER(Refer-To with
    /// Replaces) → dial the Refer-To target with the Replaces header →
    /// release the replaced dialog). Defaults to true (PSTN/SBC and modern
    /// UA behaviour); set false for trunks that do not implement the
    /// transferee role — their attended transfers fall back to the
    /// server-side transfer room.
    #[serde(default = "default_refer_replaces")]
    pub refer_replaces: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id_mode: Option<CallIdMode>,
    /// Session-id correlation header for THIS trunk, both directions.
    /// Inbound: INVITEs from this trunk adopt the global session id from
    /// this header (verbatim, top priority after cluster child-leg
    /// adoption — outranks the standard `Session-ID` header and Call-ID
    /// reuse). Outbound: INVITEs routed to this trunk stamp the header with
    /// the current session id. Values follow `normalize_custom` rules
    /// (non-empty, ≤120 chars, `A-Za-z0-9._@-`). Unset → the global
    /// `[proxy].session_id_default_header` applies (if set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id_header: Option<String>,

    // SBC Health Check
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check_per_ip: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check_interval_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check_probe_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check_fallback_trunk: Option<String>,

    // SBC CAC
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cac_policy: Option<CacPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow_threshold: Option<u32>,

    // SBC Header Manipulation
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_rules: Option<Vec<HeaderRule>>,

    /// Per-trunk control of which custom headers are copied between the call
    /// legs when this trunk is the destination: the caller's INVITE headers
    /// onto this trunk's INVITE, and this trunk's 18x/2xx headers back onto
    /// the caller's responses.
    ///
    /// - `Some(HeaderPassthrough)` — apply the rule in both directions.
    /// - `None` (default) — strict: no custom headers are copied.
    ///
    /// Destinations resolved as internal (same realm / registered AOR /
    /// home-proxy) always passthrough all custom headers, in both directions,
    /// regardless of this setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_passthrough: Option<HeaderPassthrough>,

    // SBC Media
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_mode: Option<MediaMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_policy: Option<VideoPolicy>,
    /// Relay T.38 fax (the `m=image` UDPTL m-line) through this trunk's
    /// anchored media: the PBX terminates both image m-lines on relay UDP
    /// sockets and pumps datagrams between the far ends (the T.30 session
    /// itself runs end to end). Unset/false strips the image m-line from
    /// anchored answers (M0 safety — no relay, both ends stay on audio).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t38_relay: Option<bool>,
    /// Per-trunk override for the IP advertised in SDP `c=`/`o=` lines and ICE
    /// candidates. When set, this trunk's legs use this address instead of the
    /// global `rtp_config.external_ip`. Useful when some trunks terminate on an
    /// overlay network (Tailscale/WireGuard) that needs a different advertised
    /// IP than the public NAT address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_ip: Option<String>,
    /// Per-trunk override for the local IP RTP sockets bind to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind_ip: Option<String>,
    /// Per-trunk ICE-lite override. When set, this trunk's legs answer/offer
    /// SDP with `a=ice-lite` (or explicitly not, `false`) regardless of the
    /// global `[media] ice_lite` setting. Enable for strict full-ICE peers that
    /// never fall back to plain RTP (e.g. Microsoft Teams Direct Routing).
    /// WebRTC legs are unaffected; endpoints without ICE support ignore the
    /// attribute. Takes precedence over the per-extension detection and the
    /// global default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ice_lite: Option<bool>,
    /// Pass-through of custom (non-standard) SDP `a=` attributes across the
    /// B2BUA. Enabled by default (`None`/`true`): vendor-specific attributes
    /// from the peer's offer/answer are carried across the rewrite into the
    /// SDP sent to the other side. `false` strips them in both directions —
    /// custom attributes from this trunk never reach the peer, and the
    /// trunk's SDP carries none from the peer. Source and destination trunks
    /// AND together: either side disabled disables pass-through for the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passthrough_custom_sdp_attrs: Option<bool>,
    /// Per-trunk override of the global `proxy.nat_fix`. When set, SIP
    /// messages received from this trunk's addresses (`inbound_hosts`, `dest`,
    /// `backup_dest`; IP literals only) use this value instead of the global
    /// switch to decide whether a private-IP Contact is rewritten to the
    /// observed source address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nat_fix: Option<bool>,
    /// Network profile id from `[[network_profile]]` in the main config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,

    #[serde(skip)]
    pub origin: ConfigOrigin,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub did_numbers: Vec<String>,

    /// Per-trunk ringback/early-media audio configuration
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ringback: Option<RingbackAudio>,

    /// Per-trunk max ring/setup time in seconds before a no-answer rejection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ring_time: Option<u32>,

    /// Per-trunk maximum call duration in seconds, counted from the start of
    /// the call; the call is hung up when it is reached. With limits on both
    /// the source and the destination trunk, the shorter one applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_call_duration: Option<u32>,

    /// Opt-in failure conditions used when a route permits sequential failover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_policy: Option<RetryPolicy>,

    /// Per-trunk override of the global `proxy.diversion_headers`: render the
    /// RFC 5806 `Diversion` header on calls forwarded out through this trunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diversion_headers: Option<bool>,
    /// Per-trunk override of the global `proxy.history_info`: render the
    /// RFC 7044 `History-Info` header on calls forwarded out through this
    /// trunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_info: Option<bool>,
}

/// Controls which custom headers are copied between call legs: original
/// INVITE headers onto the destination leg's INVITE, and the destination's
/// 18x/2xx headers onto the caller's responses. Only custom headers are ever
/// copied: unparsed `X-`/`P-` headers (see `Dialplan::is_custom_header`).
/// Standard SIP headers (Via, Require, Identity, P-Asserted-Identity, ...) never
/// are, regardless of this rule.
///
/// Rule precedence:
/// - `Whitelist` — forward only the listed headers.
/// - `Blacklist` — forward all custom headers except the listed ones.
/// - `XOnly` — forward only `X-`-prefixed headers (the desk dial-out
///   metadata contract: `X-aid`, `X-callright`, `X-taskid`, …). Opt-in per
///   trunk: `header_passthrough = { mode = "x_only" }` on the CCF/carrier
///   facing trunk.
/// - `All` (default) — forward all custom headers; if `whitelist` is non-empty
///   it behaves like a whitelist, otherwise a non-empty `blacklist` is honored.
///
/// Header names are matched case-insensitively. A list entry ending in `*`
/// matches by prefix (`X-*`, `P-*`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct HeaderPassthrough {
    #[serde(default)]
    pub mode: HeaderPassthroughMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub whitelist: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blacklist: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HeaderPassthroughMode {
    #[default]
    All,
    Whitelist,
    Blacklist,
    XOnly,
}

impl HeaderPassthrough {
    /// Passthrough every custom header — used for internal destinations.
    pub fn all() -> Self {
        Self::default()
    }

    /// Forward no custom headers — an explicit "none" that, unlike an absent
    /// rule, is not replaced by the per-target default.
    pub fn none() -> Self {
        Self {
            mode: HeaderPassthroughMode::Whitelist,
            whitelist: Vec::new(),
            blacklist: Vec::new(),
        }
    }

    /// Forward only `X-`-prefixed custom headers — opt-in per trunk for
    /// dial-out-metadata destinations (e.g. the CCF-facing trunk).
    pub fn x_custom() -> Self {
        Self {
            mode: HeaderPassthroughMode::XOnly,
            whitelist: Vec::new(),
            blacklist: Vec::new(),
        }
    }

    /// Returns `true` if a header with the given (case-insensitive) name should
    /// be forwarded under this rule.
    pub fn allows(&self, name: &str) -> bool {
        let listed = |list: &[String]| list.iter().any(|p| header_name_matches(p, name));
        match self.mode {
            HeaderPassthroughMode::Whitelist => listed(&self.whitelist),
            HeaderPassthroughMode::Blacklist => !listed(&self.blacklist),
            HeaderPassthroughMode::XOnly => header_name_matches("X-*", name),
            HeaderPassthroughMode::All => {
                if !self.whitelist.is_empty() {
                    listed(&self.whitelist)
                } else if !self.blacklist.is_empty() {
                    !listed(&self.blacklist)
                } else {
                    true
                }
            }
        }
    }
}

/// Case-insensitive header name match; a trailing `*` matches by prefix.
fn header_name_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix)),
        None => pattern.eq_ignore_ascii_case(name),
    }
}

/// Return the address after a case-insensitive `sip:` or `sips:` prefix.
pub fn strip_sip_scheme(value: &str) -> Option<&str> {
    let (scheme, address) = value.split_once(':')?;
    (scheme.eq_ignore_ascii_case("sip") || scheme.eq_ignore_ascii_case("sips"))
        .then_some(address)
}

/// Parse an explicit SIP URI or normalize a bare trunk address to SIP.
pub fn parse_trunk_uri(dest: &str) -> Result<Uri> {
    let dest = dest.trim();
    let address = dest
        .strip_prefix('<')
        .and_then(|value| value.strip_suffix('>'))
        .unwrap_or(dest)
        .trim();
    let uri = if strip_sip_scheme(address).is_some() {
        Uri::try_from(address)
    } else if let Some((scheme, rest)) = address.split_once(':')
        && rest.starts_with("//")
    {
        return Err(anyhow!("unsupported SIP URI scheme '{scheme}'"));
    } else {
        // A generic URI parser can read the hostname in `host:port` as a scheme.
        Uri::try_from(format!("sip:{address}"))
    };
    uri.map_err(|err| anyhow!("invalid SIP URI '{dest}': {err}"))
}

/// Parse a trunk destination into `(host, port)`, defaulting to port 5060.
pub fn trunk_dest_host_port(dest: &str) -> Option<(String, u16)> {
    let uri = parse_trunk_uri(dest).ok()?;
    Some((
        uri.host().to_string(),
        uri.host_with_port.port.map(|port| port.0).unwrap_or(5060),
    ))
}

/// Find a trunk whose destination matches `host:port` (case-insensitive host).
pub fn find_trunk_by_dest<'a>(
    trunks: &'a HashMap<String, TrunkConfig>,
    host: &str,
    port: u16,
) -> Option<&'a TrunkConfig> {
    trunks.values().find(|trunk| {
        trunk_dest_host_port(&trunk.dest)
            .map(|(h, p)| h.eq_ignore_ascii_case(host) && p == port)
            .unwrap_or(false)
    })
}

/// Per-trunk ringback/early-media audio configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RingbackAudio {
    /// Ringback/waiting tone — played as 183 early media while callee rings
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ring: Option<String>,
    /// Busy tone — played as 183 early media before sending 486
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy: Option<String>,
    /// Reject tone — played as 183 early media before sending 603
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject: Option<String>,
    /// Offline/unavailable tone — played as 183 early media before sending 480
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline: Option<String>,
    /// Not-found tone — played as 183 early media before sending 404
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notfound: Option<String>,
    /// No-answer tone — played as 183 early media before sending 408
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noanswer: Option<String>,
    /// Server-error tone — played as 183 early media before a 5xx rejection
    /// (e.g. when an IVR/app fails to start due to a missing config). Map this
    /// to a "service unavailable" announcement so a caller never
    /// hears dead air on a misconfiguration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl RingbackAudio {
    /// Built-in failure-tone defaults, applied to every call unless a global
    /// `[proxy.audio_profile]` or a per-trunk `ringback` overrides them. An
    /// explicitly declared empty global profile disables them. `ring` is left
    /// `None` (custom ringback is operator-specific); every failure status gets
    /// a `tone://` beep, and 5xx (app/IVR start failures) announce the shipped
    /// English `sounds/service_unavailable_en.mp3`.
    pub fn builtin_defaults() -> Self {
        Self {
            ring: None,
            busy: Some("tone://480,3000".to_string()),
            reject: Some("tone://480,2000".to_string()),
            offline: Some("tone://480,2000".to_string()),
            notfound: Some("tone://480,1500".to_string()),
            noanswer: Some("tone://480,3000".to_string()),
            error: Some("sounds/service_unavailable_en.mp3".to_string()),
        }
    }

    /// Overlay `other` onto `self`: every field `Some` in `other` wins. Used to
    /// layer a global default with per-trunk overrides so an operator only has
    /// to configure the tones they want to change.
    pub fn merge_from(&mut self, other: Self) {
        if other.ring.is_some() {
            self.ring = other.ring;
        }
        if other.busy.is_some() {
            self.busy = other.busy;
        }
        if other.reject.is_some() {
            self.reject = other.reject;
        }
        if other.offline.is_some() {
            self.offline = other.offline;
        }
        if other.notfound.is_some() {
            self.notfound = other.notfound;
        }
        if other.noanswer.is_some() {
            self.noanswer = other.noanswer;
        }
        if other.error.is_some() {
            self.error = other.error;
        }
    }

    /// Get the audio file for a specific SIP status code.
    ///
    /// Matching is done on the numeric status code so that `StatusCode::Other(486, ..)`
    /// (as produced by the call session on a callee rejection) matches `BusyHere`
    /// exactly like the canonical `StatusCode::BusyHere` variant does.
    pub fn for_status(&self, code: &rsipstack::sip::StatusCode) -> Option<&str> {
        match u16::from(code.clone()) {
            408 | 487 => self.noanswer.as_deref(),
            480 => self.offline.as_deref(),
            404 => self.notfound.as_deref(),
            486 => self.busy.as_deref(),
            603 => self.reject.as_deref(),
            500..=599 => self.error.as_deref(),
            _ => None,
        }
    }

    /// Returns `true` if any failure tone (busy/reject/offline/notfound/noanswer/error) is configured
    pub fn has_failure_tone(&self) -> bool {
        self.busy.is_some()
            || self.reject.is_some()
            || self.offline.is_some()
            || self.notfound.is_some()
            || self.noanswer.is_some()
            || self.error.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CacPolicy {
    Lossy,
    Reject,
    Overflow,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum MediaMode {
    None,
    Bypass,
    Auto,
    ForceTranscode,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum VideoPolicy {
    PassThrough,
    Strip,
    Transcode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct HeaderRule {
    pub action: HeaderAction,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_caller_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_callee_prefix: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum HeaderAction {
    Add,
    Remove,
    Set,
    Rename,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CallIdMode {
    Transparent,
    Rewrite,
}

fn default_rewrite_hostport() -> bool {
    true
}

fn default_refer_replaces() -> bool {
    true
}

impl Default for TrunkConfig {
    fn default() -> Self {
        Self {
            dest: String::new(),
            backup_dest: None,
            t38_relay: None,
            outbound_proxy: None,
            username: None,
            auth_username: None,
            password: None,
            codec: Vec::new(),
            disabled: None,
            refer_replaces: true,
            max_calls: None,
            concurrent_call_limiter: None,
            max_cps: None,
            cps_limiter: None,
            weight: None,
            transport: None,
            id: None,
            direction: None,
            inbound_hosts: Vec::new(),
            recording: None,
            incoming_from_user_prefix: None,
            incoming_to_user_prefix: None,
            country: None,
            policy: None,
            register_enabled: None,
            register_expires: None,
            register_extra_headers: None,
            rewrite_hostport: true,
            send_p_asserted_identity: None,
            support_prack: None,
            call_id_mode: None,
            session_id_header: None,
            health_check_enabled: None,
            health_check_per_ip: None,
            health_check_interval_secs: None,
            health_check_probe_count: None,
            health_check_fallback_trunk: None,
            cac_policy: None,
            overflow_threshold: None,
            header_rules: None,
            header_passthrough: None,
            media_mode: None,
            video_policy: None,
            external_ip: None,
            bind_ip: None,
            ice_lite: None,
            passthrough_custom_sdp_attrs: None,
            nat_fix: None,
            profile: None,
            did_numbers: Vec::new(),
            ringback: None,
            max_ring_time: None,
            max_call_duration: None,
            retry_policy: None,
            diversion_headers: None,
            history_info: None,
            origin: ConfigOrigin::embedded(),
        }
    }
}

impl TrunkConfig {
    pub async fn matches_inbound_ip(&self, addr: &IpAddr) -> bool {
        for host in &self.inbound_hosts {
            if candidate_matches(host, addr).await {
                return true;
            }
        }

        if candidate_matches(&self.dest, addr).await {
            return true;
        }

        if let Some(backup) = &self.backup_dest
            && candidate_matches(backup, addr).await
        {
            return true;
        }

        false
    }

    pub fn matches_incoming_user_prefixes(
        &self,
        from_user: Option<&str>,
        to_user: Option<&str>,
    ) -> bool {
        if let Some(pattern) = &self.incoming_from_user_prefix
            && !pattern.trim().is_empty()
            && !matches_user_prefix(pattern, from_user.unwrap_or_default())
        {
            return false;
        }

        if let Some(pattern) = &self.incoming_to_user_prefix
            && !pattern.trim().is_empty()
            && !matches_user_prefix(pattern, to_user.unwrap_or_default())
        {
            return false;
        }

        true
    }
}

/// Build a [`SourceTrunk`] instance when direction is allowed by trunk configuration.
pub fn build_source_trunk(
    name: String,
    config: &TrunkConfig,
    direction: &DialDirection,
) -> Option<SourceTrunk> {
    if let Some(trunk_direction) = config.direction
        && !trunk_direction.allows(direction)
    {
        return None;
    }

    Some(SourceTrunk {
        name,
        id: config.id,
        direction: config.direction,
    })
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TrunkDirection {
    Inbound,
    Outbound,
    Bidirectional,
}

impl TrunkDirection {
    pub fn allows(&self, direction: &DialDirection) -> bool {
        match self {
            TrunkDirection::Inbound => matches!(direction, DialDirection::Inbound),
            TrunkDirection::Outbound => matches!(direction, DialDirection::Outbound),
            TrunkDirection::Bidirectional => true,
        }
    }
}

impl From<crate::models::sip_trunk::SipTrunkDirection> for TrunkDirection {
    fn from(value: crate::models::sip_trunk::SipTrunkDirection) -> Self {
        match value {
            crate::models::sip_trunk::SipTrunkDirection::Inbound => TrunkDirection::Inbound,
            crate::models::sip_trunk::SipTrunkDirection::Outbound => TrunkDirection::Outbound,
            crate::models::sip_trunk::SipTrunkDirection::Bidirectional => {
                TrunkDirection::Bidirectional
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct SourceTrunk {
    pub name: String,
    pub id: Option<i64>,
    pub direction: Option<TrunkDirection>,
}

/// Destination configuration (can be single or multiple trunks)
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum DestConfig {
    Single(String),
    Multiple(Vec<String>),
}

/// Route rule
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct RouteRule {
    pub name: String,
    /// Which call direction the rule applies to. `Any` (the default) keeps
    /// the pre-enforcement behaviour of matching every direction; `Inbound`
    /// / `Outbound` restrict the rule to the classified call direction —
    /// an internal (extension-to-extension) call matches only `Any` rules.
    #[serde(default, skip_serializing_if = "RouteDirection::is_any")]
    pub direction: RouteDirection,
    /// Database id (`rustpbx_routes.id`) when the rule was loaded from the
    /// routing table; `None` for config-file/embedded rules. Propagated into
    /// CDRs so calls can be attributed to the matched route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub priority: i32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_trunks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_trunk_ids: Vec<i64>,

    /// Match conditions
    #[serde(rename = "match")]
    pub match_conditions: MatchConditions,

    /// Rewrite rules
    #[serde(default)]
    pub rewrite: Option<RewriteRules>,

    /// Route action
    #[serde(flatten)]
    pub action: RouteAction,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub codecs: Vec<String>,

    /// When `true`, ice_servers will not be applied for calls matching this rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_ice_servers: Option<bool>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<crate::models::policy::PolicySpec>,
    /// Max ring/setup time in seconds for calls routed by this rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ring_time: Option<u32>,
    #[serde(skip)]
    pub origin: ConfigOrigin,
}

impl MatchConditions {
    /// The canonical condition keys (lower-case, `_` / `-` read as `.` — so
    /// `to.user_prefix` and `to-user-prefix` are the same key) whose value is
    /// a literal prefix rather than a regex pattern. Anything that treats a
    /// condition value as a regex must skip these.
    pub const PREFIX_CONDITION_KEYS: &'static [&'static str] = &["to.user.prefix"];

    /// Whether a canonical condition key holds a literal prefix.
    pub fn is_prefix_condition_key(canonical: &str) -> bool {
        Self::PREFIX_CONDITION_KEYS.contains(&canonical)
    }
}

impl RouteRule {
    /// How specific the rule's destination prefix is: its length in
    /// characters. `0` for a rule without a prefix (or with an empty one).
    pub fn prefix_specificity(&self) -> usize {
        self.match_conditions
            .to_user_prefix
            .as_deref()
            .map(str::chars)
            .map(Iterator::count)
            .unwrap_or(0)
    }
}

/// Put rules in the order they are matched in: higher `priority` first;
/// among rules of the same priority, the longer destination prefix
/// (`to.user_prefix`) first. So `1380` is tried before `138` whatever order
/// they were written or stored in — the first rule that matches decides —
/// and an explicit priority still overrides that (a `138` rule with a higher
/// priority is tried before a `1380` rule with a lower one).
///
/// The sort is stable: rules without a prefix keep their relative order,
/// after the prefixed rules of their priority. (Specificity is only defined
/// between prefix rules; a regex `to.user` counts as "no prefix" here, so
/// when mixing both at one priority, state the intent with priorities.)
pub fn sort_routes_for_match(routes: &mut [RouteRule]) {
    routes.sort_by_key(|route| {
        (
            std::cmp::Reverse(route.priority),
            std::cmp::Reverse(route.prefix_specificity()),
        )
    });
}

/// A destination-prefix rule as the containment analysis reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixRuleFacts {
    /// `None` for a rule that does not exist yet (a draft being checked).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub name: String,
    pub priority: i32,
    pub prefix: String,
    /// Whether the rule has conditions besides its prefix (source trunk,
    /// caller, headers …). A pure prefix rule that is tried first takes
    /// every call of the rules nested under it; one with other conditions
    /// takes only the calls on which they hold.
    pub has_other_conditions: bool,
    /// Which call direction the rule is restricted to. Two rules restricted
    /// to different directions never match the same call, so neither can
    /// shadow the other.
    #[serde(default, skip_serializing_if = "RouteDirection::is_any")]
    pub direction: RouteDirection,
}

/// How two nested destination prefixes stand to each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrefixRelation {
    /// The wider rule is tried first and has no other condition: the
    /// narrower rule can never match (a dead rule).
    Shadowed,
    /// The wider rule is tried first but has other conditions: it takes the
    /// narrower rule's calls whenever those hold.
    ShadowedWhenOtherConditionsHold,
    /// The narrower rule is tried first (same priority, longer prefix): it
    /// takes its own numbers and the wider rule the rest — longest-prefix
    /// routing as intended.
    NarrowerWins,
}

/// One containment between two prefix rules: `wider.prefix` is a prefix of
/// `narrower.prefix` (or both are equal).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixContainment {
    pub wider: PrefixRuleFacts,
    pub narrower: PrefixRuleFacts,
    pub relation: PrefixRelation,
}

/// The order two prefix rules are matched in, per [`sort_routes_for_match`]:
/// priority first, then the longer prefix. Rules equal on both keep their
/// input order (the sort is stable), so the caller must pass them in match
/// order for that case.
fn tried_first(wider: &PrefixRuleFacts, narrower: &PrefixRuleFacts) -> bool {
    let key = |rule: &PrefixRuleFacts| (rule.priority, rule.prefix.chars().count());
    key(wider) >= key(narrower)
}

fn containment(
    wider: &PrefixRuleFacts,
    narrower: &PrefixRuleFacts,
) -> PrefixContainment {
    let relation = if tried_first(wider, narrower) {
        if wider.has_other_conditions {
            PrefixRelation::ShadowedWhenOtherConditionsHold
        } else {
            PrefixRelation::Shadowed
        }
    } else {
        PrefixRelation::NarrowerWins
    };
    PrefixContainment {
        wider: wider.clone(),
        narrower: narrower.clone(),
        relation,
    }
}

/// Containments between the given prefix rules (active ones — the caller
/// decides what takes part). Rules are expected in match order. Empty
/// prefixes are not prefix rules and are ignored.
///
/// Cost is linear in the input times the prefix lengths: every rule looks up
/// its own prefixes in an index, there is no pairwise comparison.
pub fn prefix_containment(rules: &[PrefixRuleFacts]) -> Vec<PrefixContainment> {
    use std::collections::HashMap;

    let mut by_prefix: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, rule) in rules.iter().enumerate() {
        if !rule.prefix.is_empty() {
            by_prefix.entry(rule.prefix.as_str()).or_default().push(index);
        }
    }

    let mut found: Vec<(usize, usize)> = Vec::new();
    for (index, rule) in rules.iter().enumerate() {
        // Every proper prefix of this rule's prefix is a wider rule; rules
        // with the very same prefix are reported once, from the first of
        // them. Rules restricted to different call directions never match
        // the same call, so they stand in no containment relation.
        let directions_overlap = |other: &PrefixRuleFacts| {
            rule.direction == RouteDirection::Any
                || other.direction == RouteDirection::Any
                || rule.direction == other.direction
        };
        for boundary in rule.prefix.char_indices().skip(1).map(|(at, _)| at) {
            if let Some(others) = by_prefix.get(&rule.prefix[..boundary]) {
                found.extend(
                    others
                        .iter()
                        .copied()
                        .filter(|&other| directions_overlap(&rules[other]))
                        .map(|other| (other, index)),
                );
            }
        }
        if let Some(others) = by_prefix.get(rule.prefix.as_str()) {
            found.extend(
                others
                    .iter()
                    .copied()
                    .filter(|&other| other < index && directions_overlap(&rules[other]))
                    .map(|other| (other, index)),
            );
        }
    }
    if found.is_empty() {
        return Vec::new();
    }

    // Equal prefixes: whichever is tried first is the one that covers.
    for pair in &mut found {
        let (first, second) = *pair;
        if rules[first].prefix == rules[second].prefix && !tried_first(&rules[first], &rules[second])
        {
            *pair = (second, first);
        }
    }

    // Read top-down: by the wider rule's priority, then its shortest
    // prefix first, then input order; the rules nested under one wider rule
    // by their prefix.
    found.sort_by(|&(wider, narrower), &(other_wider, other_narrower)| {
        let wide = &rules[wider];
        let other_wide = &rules[other_wider];
        other_wide.priority
            .cmp(&wide.priority)
            .then_with(|| wide.prefix.chars().count().cmp(&other_wide.prefix.chars().count()))
            .then_with(|| wider.cmp(&other_wider))
            .then_with(|| rules[narrower].prefix.cmp(&rules[other_narrower].prefix))
            .then_with(|| narrower.cmp(&other_narrower))
    });

    found
        .into_iter()
        .map(|(wider, narrower)| containment(&rules[wider], &rules[narrower]))
        .collect()
}

impl Default for RouteRule {
    fn default() -> Self {
        Self {
            direction: RouteDirection::Any,
            name: String::new(),
            id: None,
            description: None,
            priority: 0,
            source_trunks: Vec::new(),
            source_trunk_ids: Vec::new(),
            match_conditions: MatchConditions::default(),
            rewrite: None,
            action: RouteAction::default(),
            codecs: Vec::new(),
            disable_ice_servers: None,
            disabled: None,
            policy: None,
            max_ring_time: None,
            origin: ConfigOrigin::embedded(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum RouteDirection {
    #[default]
    Any,
    Inbound,
    Outbound,
}

impl From<crate::models::routing::RoutingDirection> for RouteDirection {
    fn from(direction: crate::models::routing::RoutingDirection) -> Self {
        match direction {
            crate::models::routing::RoutingDirection::Any => RouteDirection::Any,
            crate::models::routing::RoutingDirection::Inbound => RouteDirection::Inbound,
            crate::models::routing::RoutingDirection::Outbound => RouteDirection::Outbound,
        }
    }
}

impl RouteDirection {
    /// Serde skip helper: `Any` is the default and is not written out.
    pub fn is_any(direction: &RouteDirection) -> bool {
        matches!(direction, RouteDirection::Any)
    }

    pub fn matches(&self, direction: &DialDirection) -> bool {
        match self {
            RouteDirection::Any => true,
            RouteDirection::Inbound => matches!(direction, DialDirection::Inbound),
            RouteDirection::Outbound => matches!(direction, DialDirection::Outbound),
        }
    }
}

/// Match conditions
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct MatchConditions {
    /// From user part
    #[serde(rename = "from.user")]
    pub from_user: Option<String>,
    /// From host part
    #[serde(rename = "from.host")]
    pub from_host: Option<String>,
    /// To user part
    #[serde(rename = "to.user")]
    pub to_user: Option<String>,
    /// To user **literal prefix** (never a regex): the rule matches when the
    /// callee user starts with this string. Evaluated like `to.user` (same
    /// callee user). Among rules of the same priority the longer prefix is
    /// tried first — see [`RouteRule::prefix_specificity`]. What follows the
    /// prefix is exposed as capture group 1, so a rewrite of `"{1}"` strips it.
    #[serde(rename = "to.user_prefix")]
    pub to_user_prefix: Option<String>,
    /// To host part
    #[serde(rename = "to.host")]
    pub to_host: Option<String>,
    /// To port
    #[serde(rename = "to.port")]
    pub to_port: Option<String>,
    /// Request URI user part
    #[serde(rename = "request_uri.user")]
    pub request_uri_user: Option<String>,
    /// Request URI host part
    #[serde(rename = "request_uri.host")]
    pub request_uri_host: Option<String>,
    /// Request URI port
    #[serde(rename = "request_uri.port")]
    pub request_uri_port: Option<String>,
    /// SIP header fields (starting with header.)
    #[serde(flatten)]
    pub headers: HashMap<String, String>,

    // Compatible simplified field names
    pub from: Option<String>,
    pub to: Option<String>,
    pub caller: Option<String>,
    pub callee: Option<String>,
}

/// Rewrite rules
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct RewriteRules {
    /// Rewrite From user part
    #[serde(rename = "from.user")]
    pub from_user: Option<String>,
    /// Rewrite From host part
    #[serde(rename = "from.host")]
    pub from_host: Option<String>,
    /// Rewrite To user part
    #[serde(rename = "to.user")]
    pub to_user: Option<String>,
    /// Rewrite To host part
    #[serde(rename = "to.host")]
    pub to_host: Option<String>,
    /// Rewrite To port
    #[serde(rename = "to.port")]
    pub to_port: Option<String>,
    /// Rewrite Request URI user part
    #[serde(rename = "request_uri.user")]
    pub request_uri_user: Option<String>,
    /// Rewrite Request URI host part
    #[serde(rename = "request_uri.host")]
    pub request_uri_host: Option<String>,
    /// Rewrite Request URI port
    #[serde(rename = "request_uri.port")]
    pub request_uri_port: Option<String>,
    /// Add/modify header fields (starting with header.)
    #[serde(flatten)]
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct RouteAction {
    #[serde(default)]
    pub action: Option<String>,

    #[serde(default)]
    pub dest: Option<DestConfig>,

    #[serde(default = "default_select")]
    pub select: String,

    #[serde(default)]
    pub hash_key: Option<String>,

    #[serde(default)]
    pub reject: Option<RejectConfig>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_params: Option<serde_json::Value>,

    #[serde(default = "default_auto_answer")]
    pub auto_answer: bool,

    /// Busy-wait (camp-on): when the dialed extension replies 486 Busy, keep
    /// the caller parked with hold audio and re-dial the target(s) until they
    /// become free or `max_wait_secs` elapses. Forward routes only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_wait: Option<RouteBusyWaitConfig>,
}

fn default_auto_answer() -> bool {
    true
}

fn default_busy_wait_max_secs() -> u64 {
    60
}

fn default_busy_wait_retry_secs() -> u64 {
    5
}

/// `[routes.busy_wait]` table on a forward route.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct RouteBusyWaitConfig {
    #[serde(default = "default_auto_answer")]
    pub enabled: bool,
    /// Total time the caller is kept waiting. `0` waits indefinitely.
    #[serde(default = "default_busy_wait_max_secs")]
    pub max_wait_secs: u64,
    /// Delay between re-dial attempts of the busy target(s).
    #[serde(default = "default_busy_wait_retry_secs")]
    pub retry_interval_secs: u64,
    /// Early-media audio looped to the caller while waiting
    /// (file path or http(s) URL; `tone://` specs are not looped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_audio: Option<String>,
}

impl Default for RouteBusyWaitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_wait_secs: default_busy_wait_max_secs(),
            retry_interval_secs: default_busy_wait_retry_secs(),
            hold_audio: None,
        }
    }
}

impl RouteBusyWaitConfig {
    /// Convert the route-level config into the runtime policy stored on the
    /// dialplan.
    pub fn to_plan(&self) -> crate::call::BusyWaitPlan {
        crate::call::BusyWaitPlan {
            max_wait: (self.max_wait_secs > 0)
                .then(|| std::time::Duration::from_secs(self.max_wait_secs)),
            retry_interval: std::time::Duration::from_secs(self.retry_interval_secs.max(1)),
            hold_audio: self
                .hold_audio
                .clone()
                .unwrap_or_else(|| crate::call::DEFAULT_QUEUE_WAIT_AUDIO.to_string()),
        }
    }
}

impl Default for RouteAction {
    fn default() -> Self {
        RouteAction {
            action: None,
            dest: None,
            select: default_select(),
            hash_key: None,
            reject: None,
            queue: None,
            app: None,
            app_params: None,
            auto_answer: default_auto_answer(),
            busy_wait: None,
        }
    }
}

impl RouteAction {
    pub fn get_action_type(&self) -> ActionType {
        match &self.action {
            Some(action) => match action.as_str() {
                "reject" => ActionType::Reject,
                "busy" => ActionType::Busy,
                "queue" => ActionType::Queue,
                "application" => ActionType::Application,
                _ => ActionType::Forward,
            },
            None => {
                if self.app.is_some() {
                    ActionType::Application
                } else if self.queue.is_some() {
                    ActionType::Queue
                } else if self.reject.is_some() {
                    ActionType::Reject
                } else {
                    ActionType::Forward
                }
            }
        }
    }
}

/// Action type enum
#[derive(Debug, Clone, PartialEq)]
pub enum ActionType {
    Forward,
    Reject,
    Busy,
    Queue,
    Application,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct RouteQueueConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub accept_immediately: bool,
    #[serde(default)]
    pub passthrough_ringback: bool,
    #[serde(default)]
    pub hold: Option<RouteQueueHoldConfig>,
    #[serde(default)]
    pub fallback: Option<RouteQueueFallbackConfig>,
    #[serde(default)]
    pub strategy: RouteQueueStrategyConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_prompts: Option<crate::call::VoicePrompts>,
    /// Wait-for-callback option. Absent (the default for every existing
    /// spec) = disabled — the queue behaves exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback: Option<RouteQueueCallbackConfig>,
    /// Opening hours. Absent (the default) = always open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<RouteQueueScheduleConfig>,
    #[serde(skip)]
    pub origin: ConfigOrigin,
}

/// Route-queue spec section for opening hours: the PBX-wide weekly schedule
/// (`mon` … `sun` day names, `HH:MM` windows that may wrap midnight), so a
/// static queue and a contact-center policy read the same way. A call
/// arriving outside every window is handled as "queue unavailable".
#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq)]
pub struct RouteQueueScheduleConfig {
    /// IANA timezone the windows are read in (default `UTC`).
    #[serde(default = "default_queue_schedule_timezone")]
    pub timezone: String,
    /// Weekly windows; at least one is required for the schedule to mean
    /// anything (an empty list never opens).
    #[serde(default)]
    pub windows: Vec<RouteQueueWindowConfig>,
}

fn default_queue_schedule_timezone() -> String {
    "UTC".to_string()
}

#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq)]
pub struct RouteQueueWindowConfig {
    /// Weekdays (`mon` … `sun`); empty = every day.
    #[serde(default)]
    pub days: Vec<String>,
    pub start: String,
    pub end: String,
}

impl RouteQueueScheduleConfig {
    /// Build the runtime schedule. Unlike the IVR and ACD — which skip bad
    /// entries so a typo never fails a live call — a route table is
    /// validated when it loads, so an unparsable timezone, day or time is
    /// an error here.
    pub fn to_schedule(&self) -> Result<crate::call::app::schedule::Schedule, String> {
        use crate::call::app::schedule::{Schedule, WindowSpec, parse_weekday};

        let (mut schedule, tz_ok) = Schedule::in_timezone(&self.timezone);
        if !tz_ok {
            return Err(format!("queue schedule: unknown timezone {:?}", self.timezone));
        }
        if self.windows.is_empty() {
            return Err("queue schedule: at least one window is required".to_string());
        }
        for (index, window) in self.windows.iter().enumerate() {
            let unknown: Vec<&str> = window
                .days
                .iter()
                .map(String::as_str)
                .filter(|day| parse_weekday(day).is_none())
                .collect();
            if !unknown.is_empty() {
                return Err(format!(
                    "queue schedule window {index}: unknown weekday(s) {unknown:?} (use mon..sun)"
                ));
            }
            schedule
                .push_window(WindowSpec {
                    days: &window.days,
                    start: &window.start,
                    end: &window.end,
                })
                .map_err(|error| {
                    format!(
                        "queue schedule window {index}: {} ({}–{})",
                        error.reason, error.start, error.end
                    )
                })?;
        }
        Ok(schedule)
    }
}

/// Route-queue spec section for the wait-for-callback option. Only a spec
/// with `callback.enabled = true` produces a [`crate::call::QueueCallbackConfig`]
/// on the plan; partial sections fall back to per-field defaults.
#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq)]
pub struct RouteQueueCallbackConfig {
    /// Master switch — `false` / absent = feature off.
    #[serde(default)]
    pub enabled: bool,
    /// Queue wait seconds before the option becomes available (default 30).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_after_secs: Option<u64>,
    /// DTMF key that requests the callback (default `"2"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dtmf_key: Option<String>,
}

impl RouteQueueCallbackConfig {
    fn to_callback_config(&self) -> crate::call::QueueCallbackConfig {
        crate::call::QueueCallbackConfig {
            enabled: true,
            offer_after_secs: self.offer_after_secs.unwrap_or(30),
            dtmf_key: self
                .dtmf_key
                .clone()
                .unwrap_or_else(|| "2".to_string()),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct RouteQueueHoldConfig {
    pub audio_file: Option<String>,
    #[serde(default = "RouteQueueHoldConfig::default_loop")]
    pub loop_playback: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct RouteQueueStrategyConfig {
    #[serde(default = "QueueDialMode::default_mode")]
    pub mode: QueueDialMode,
    pub wait_timeout_secs: Option<u16>,
    #[serde(default)]
    pub targets: Vec<RouteQueueTargetConfig>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct RouteQueueTargetConfig {
    pub uri: String,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum QueueDialMode {
    #[default]
    Sequential,
    Parallel,
}

impl QueueDialMode {
    pub fn default_mode() -> Self {
        QueueDialMode::Sequential
    }
}

impl RouteQueueHoldConfig {
    fn default_loop() -> bool {
        true
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct RouteQueueFallbackConfig {
    pub redirect: Option<String>,
    pub failure_code: Option<u16>,
    pub failure_reason: Option<String>,
}

impl RouteQueueConfig {
    pub fn to_queue_plan(&self) -> Result<crate::call::QueuePlan> {
        let mut plan = crate::call::QueuePlan {
            accept_immediately: self.accept_immediately,
            passthrough_ringback: self.passthrough_ringback && self.accept_immediately,
            hold: None,
            ..Default::default()
        };
        if let Some(hold) = &self.hold {
            let mut cfg = crate::call::QueueHoldConfig::default();
            if let Some(file) = &hold.audio_file {
                cfg = cfg.with_audio_file(file.clone());
            }
            cfg = cfg.with_loop_playback(hold.loop_playback);
            plan.hold = Some(cfg);
        }
        if let Some(fallback) = &self.fallback {
            plan.fallback = Some(fallback.to_action()?);
        }
        if let Some(schedule) = &self.schedule {
            plan.schedule = Some(schedule.to_schedule().map_err(anyhow::Error::msg)?);
        }
        if let Some(strategy) = self.build_dial_strategy()? {
            plan.dial_strategy = Some(strategy);
        }
        if let Some(timeout) = self.strategy.wait_timeout_secs
            && timeout > 0
        {
            plan.ring_timeout = Some(Duration::from_secs(timeout as u64));
        }
        plan.voice_prompts = self.voice_prompts.clone();
        plan.queue_name = self.name.clone().unwrap_or_default();
        plan.callback = self
            .callback
            .as_ref()
            .filter(|cb| cb.enabled)
            .map(RouteQueueCallbackConfig::to_callback_config);
        Ok(plan)
    }

    fn build_dial_strategy(&self) -> Result<Option<DialStrategy>> {
        if self.strategy.targets.is_empty() {
            return Ok(None);
        }

        let mut locations = Vec::new();
        for target in &self.strategy.targets {
            let uri_text = target.uri.trim();
            if uri_text.is_empty() {
                continue;
            }

            // Handle skill-group targets (serialized as uri: "skill-group:{id}")
            if uri_text.starts_with("skill-group:") {
                let skill_group_id = uri_text
                    .strip_prefix("skill-group:")
                    .unwrap_or(uri_text)
                    .trim();
                if !skill_group_id.is_empty() {
                    // Create a special location for skill group that will be resolved at runtime
                    let location = Location {
                        aor: Uri::try_from(format!("skill-group:{}", skill_group_id)).map_err(
                            |err| anyhow!("invalid skill group uri '{}': {}", uri_text, err),
                        )?,
                        contact_raw: Some(uri_text.to_string()),
                        ..Default::default()
                    };
                    locations.push(location);
                }
                continue;
            }

            let uri = Uri::try_from(uri_text)
                .map_err(|err| anyhow!("invalid queue target uri '{}': {}", uri_text, err))?;
            let location = Location {
                aor: uri.clone(),
                contact_raw: Some(uri.to_string()),
                ..Default::default()
            };
            locations.push(location);
        }

        if locations.is_empty() {
            return Ok(None);
        }

        let strategy = match self.strategy.mode {
            QueueDialMode::Parallel => DialStrategy::Parallel(locations),
            QueueDialMode::Sequential => DialStrategy::Sequential(locations.into_iter().map(Into::into).collect()),
        };
        Ok(Some(strategy))
    }
}

impl RouteQueueFallbackConfig {
    fn to_action(&self) -> Result<crate::call::QueueFallbackAction> {
        // redirect covers all transfer targets: plain SIP URI (Redirect) or
        // ivr:/queue:/voicemail:/conference: prefixed targets (Transfer).
        if let Some(target) = self
            .redirect
            .as_ref()
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            if let Some(endpoint) = crate::call::TransferEndpoint::parse(target) {
                match endpoint {
                    crate::call::TransferEndpoint::Uri(uri) => {
                        let parsed = Uri::try_from(uri.as_str())?;
                        return Ok(crate::call::QueueFallbackAction::Redirect { target: parsed });
                    }
                    other => {
                        return Ok(crate::call::QueueFallbackAction::Failure(
                            crate::call::FailureAction::Transfer(other),
                        ));
                    }
                }
            }
        }
        // Hangup with optional code/reason.
        if self.failure_code.is_some() || self.failure_reason.is_some() {
            let status = match self.failure_code {
                Some(code) => {
                    if !(100..=699).contains(&code) {
                        return Err(anyhow!("invalid failure_code {}: must be 100-699", code));
                    }
                    StatusCode::from(code)
                }
                None => StatusCode::TemporarilyUnavailable,
            };
            return Ok(crate::call::QueueFallbackAction::Failure(
                crate::call::FailureAction::Hangup {
                    code: Some(status),
                    reason: self.failure_reason.clone(),
                },
            ));
        }
        Err(anyhow!(
            "Queue fallback must specify redirect or failure action"
        ))
    }
}
/// Reject configuration
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct RejectConfig {
    pub code: u16,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

fn default_select() -> String {
    "rr".to_string()
}

async fn candidate_matches(candidate: &str, addr: &IpAddr) -> bool {
    let trimmed = candidate.trim().trim_matches(|c| c == '<' || c == '>');
    if trimmed.is_empty() {
        return false;
    }

    if let Ok(network) = trimmed.parse::<IpNet>() {
        return network.contains(addr);
    }

    if let Ok(socket) = trimmed.parse::<SocketAddr>() {
        return socket.ip() == *addr;
    }

    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return ip == *addr;
    }

    let Ok(uri) = parse_trunk_uri(trimmed) else {
        return false;
    };
    match uri.host_with_port.host {
        Host::IpAddr(ip) => ip == *addr,
        Host::Domain(host) => lookup_host((host.0.as_str(), 0))
            .await
            .is_ok_and(|mut addrs| addrs.any(|resolved| resolved.ip() == *addr)),
    }
}

/// Public helper to validate whether a candidate host definition resolves to the provided IP.
pub async fn candidate_matches_ip(candidate: &str, addr: &IpAddr) -> bool {
    candidate_matches(candidate, addr).await
}

pub fn source_addr_ip(source_addr: &SipAddr) -> Option<IpAddr> {
    let ip: IpAddr = source_addr.addr.host.clone().try_into().ok()?;
    Some(ip)
}

pub fn source_addr_ip_port(source_addr: &SipAddr) -> Option<(IpAddr, Option<u16>)> {
    let ip = source_addr_ip(source_addr)?;
    let port = source_addr.addr.port.map(|p| p.0);
    Some((ip, port))
}

fn matches_user_prefix(pattern: &str, value: &str) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return true;
    }

    let mut is_regex = false;
    for ch in trimmed.chars() {
        match ch {
            '^' | '$' | '.' | '*' | '?' | '[' | ']' | '(' | ')' | '{' | '}' | '|' | '\\' => {
                is_regex = true;
                break;
            }
            _ => {}
        }
    }

    if !is_regex {
        return value.starts_with(trimmed);
    }

    Regex::new(trimmed)
        .map(|regex| regex.is_match(value))
        .unwrap_or(false)
}

/// Resolve a transport enum from a lowercase string (e.g. "udp", "tcp", "tls", "ws", "wss").
/// Returns `None` for unrecognized values.
pub fn resolve_transport_from_str(s: &str) -> Option<rsipstack::sip::transport::Transport> {
    match s.to_lowercase().as_str() {
        "udp" => Some(rsipstack::sip::transport::Transport::Udp),
        "tcp" => Some(rsipstack::sip::transport::Transport::Tcp),
        "tls" => Some(rsipstack::sip::transport::Transport::Tls),
        "ws" => Some(rsipstack::sip::transport::Transport::Ws),
        "wss" => Some(rsipstack::sip::transport::Transport::Wss),
        _ => None,
    }
}

pub fn extract_via_ip(origin: &rsipstack::sip::Request) -> Option<std::net::IpAddr> {
    let via = origin.via_header().ok()?;
    let (_, target) = rsipstack::transport::SipConnection::parse_target_from_via(via).ok()?;
    target.host.try_into().ok()
}

pub fn parse_trusted_proxy(s: &str) -> Option<IpNet> {
    s.trim().parse::<IpNet>().ok().or_else(|| {
        let ip: IpAddr = s.trim().parse().ok()?;
        Some(IpNet::from(ip))
    })
}

fn ip_matches_trusted(ip: &IpAddr, trusted: &[IpNet]) -> bool {
    trusted.iter().any(|net| net.contains(ip))
}

fn split_via_values(raw: &str) -> Vec<&str> {
    let mut entries = Vec::new();
    let raw = raw.trim();
    if raw.is_empty() {
        return entries;
    }
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                entries.push(raw[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    let last = raw[start..].trim();
    if !last.is_empty() {
        entries.push(last);
    }
    entries
}

pub fn extract_trusted_addr(
    tx: &rsipstack::transaction::transaction::Transaction,
    trusted_proxies: &[IpNet],
) -> Option<(IpAddr, Option<u16>)> {
    let (socket_ip, socket_port) = tx
        .connection
        .as_ref()
        .and_then(|conn| conn.get_remote_addr())
        .and_then(source_addr_ip_port)?;

    if trusted_proxies.is_empty() || !ip_matches_trusted(&socket_ip, trusted_proxies) {
        return Some((socket_ip, socket_port));
    }

    // A SIP proxy prepends its own Via. Once the transport peer has been
    // verified as trusted, the next Via hop represents the source that sent
    // the request to that proxy. Via values may be comma-separated or carried
    // in separate header fields, so preserve their wire order across both
    // representations.
    let entries: Vec<&str> = tx
        .original
        .headers
        .iter()
        .filter_map(|header| match header {
            rsipstack::sip::Header::Via(via) => Some(via.value()),
            _ => None,
        })
        .flat_map(split_via_values)
        .collect();
    let Some(entry) = entries.get(1) else {
        tracing::debug!(
            %socket_ip,
            via_count = entries.len(),
            "trusted proxy request has no forwarded Via hop; using transport source"
        );
        return Some((socket_ip, socket_port));
    };

    let typed = match rsipstack::sip::headers::typed::Via::parse(entry) {
        Ok(via) => via,
        Err(error) => {
            tracing::debug!(
                %socket_ip,
                %error,
                "trusted proxy forwarded Via is malformed; using transport source"
            );
            return Some((socket_ip, socket_port));
        }
    };
    let received_ip = typed.received().and_then(Result::ok);
    let sent_by_ip: Option<IpAddr> = typed.sent_by().host.clone().try_into().ok();
    let Some(source_ip) = received_ip.or(sent_by_ip) else {
        tracing::debug!(
            %socket_ip,
            sent_by = %typed.sent_by(),
            "trusted proxy forwarded Via has no IP address; using transport source"
        );
        return Some((socket_ip, socket_port));
    };
    let source_port = Some(
        typed
            .rport()
            .and_then(|r| r)
            .or_else(|| typed.sent_by().port.map(|p| p.0))
            .unwrap_or_else(|| typed.transport.default_port().0),
    );

    tracing::debug!(
        %socket_ip,
        %source_ip,
        ?source_port,
        via_hop = 2,
        sent_by = %typed.sent_by(),
        received = ?received_ip,
        "trusted proxy source resolved from forwarded Via"
    );
    Some((source_ip, source_port))
}

pub fn extract_trusted_ip(
    tx: &rsipstack::transaction::transaction::Transaction,
    trusted_proxies: &[IpNet],
) -> Option<IpAddr> {
    extract_trusted_addr(tx, trusted_proxies).map(|(ip, _)| ip)
}

pub fn extract_from_user(origin: &rsipstack::sip::Request) -> Option<String> {
    origin
        .from_header()
        .ok()
        .and_then(|h| h.uri().ok())
        .and_then(|uri| uri.user().map(|u| u.to_string()))
}

pub fn extract_to_user(origin: &rsipstack::sip::Request) -> Option<String> {
    origin
        .to_header()
        .ok()
        .and_then(|h| h.uri().ok())
        .and_then(|uri| uri.user().map(|u| u.to_string()))
}

pub fn extract_request_user(origin: &rsipstack::sip::Request) -> Option<String> {
    origin.uri.user().map(|u| u.to_string())
}

pub fn escape_sip_quoted(input: &str) -> String {
    input.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod trunk_dest_tests {
    use super::trunk_dest_host_port;

    #[test]
    fn parses_bare_host_port_and_sip_uris() {
        assert_eq!(
            trunk_dest_host_port("voip.example.com:5060"),
            Some(("voip.example.com".to_string(), 5060))
        );
        assert_eq!(
            trunk_dest_host_port("voip.example.com:5080"),
            Some(("voip.example.com".to_string(), 5080))
        );
        assert_eq!(
            trunk_dest_host_port("sip:voip.example.com:5060"),
            Some(("voip.example.com".to_string(), 5060))
        );
        assert_eq!(
            trunk_dest_host_port("SIP:user@voip.example.com:5070;transport=tcp"),
            Some(("voip.example.com".to_string(), 5070))
        );
        assert_eq!(
            trunk_dest_host_port("sips:tls.example.com:5061"),
            Some(("tls.example.com".to_string(), 5061))
        );
        assert_eq!(
            trunk_dest_host_port("<sip:voip.example.com:5060>"),
            Some(("voip.example.com".to_string(), 5060))
        );
        assert_eq!(
            trunk_dest_host_port("192.168.1.1:5080"),
            Some(("192.168.1.1".to_string(), 5080))
        );
        assert_eq!(
            trunk_dest_host_port("[2001:db8::10]:5080"),
            Some(("[2001:db8::10]".to_string(), 5080))
        );
        assert_eq!(trunk_dest_host_port("https://user@voip.example.com"), None);
        assert_eq!(trunk_dest_host_port("voip.example.com:70000"), None);
        assert_eq!(trunk_dest_host_port("   "), None);
    }
}


#[cfg(test)]
mod queue_schedule_tests {
    use super::{RouteQueueScheduleConfig, RouteQueueWindowConfig};

    fn spec(tz: &str, windows: Vec<(&[&str], &str, &str)>) -> RouteQueueScheduleConfig {
        RouteQueueScheduleConfig {
            timezone: tz.to_string(),
            windows: windows
                .into_iter()
                .map(|(days, start, end)| RouteQueueWindowConfig {
                    days: days.iter().map(|d| d.to_string()).collect(),
                    start: start.to_string(),
                    end: end.to_string(),
                })
                .collect(),
        }
    }

    #[test]
    fn valid_schedule_builds_the_shared_weekly_model() {
        let schedule = spec(
            "Asia/Shanghai",
            vec![(&["mon", "fri"], "09:00", "18:00"), (&["sat"], "22:00", "02:00")],
        )
        .to_schedule()
        .expect("valid schedule");
        assert_eq!(schedule.timezone, chrono_tz::Asia::Shanghai);
        assert_eq!(schedule.windows.len(), 2);
    }

    /// A route table is validated when it loads — a typo is an error here,
    /// where the IVR and ACD would only skip the bad entry.
    #[test]
    fn schedule_errors_name_the_offending_window() {
        assert!(spec("Mars/Olympus", vec![(&["mon"], "09:00", "18:00")])
            .to_schedule()
            .unwrap_err()
            .contains("unknown timezone"));
        assert!(spec("UTC", vec![]).to_schedule().unwrap_err().contains("at least one window"));
        let err = spec("UTC", vec![(&["mon", "funday"], "09:00", "18:00")])
            .to_schedule()
            .unwrap_err();
        assert!(err.contains("window 0") && err.contains("funday"), "{err}");
        let err = spec("UTC", vec![(&["mon"], "09:00", "18:00"), (&["tue"], "9am", "18:00")])
            .to_schedule()
            .unwrap_err();
        assert!(err.contains("window 1") && err.contains("start is not HH:MM"), "{err}");
    }

    #[test]
    fn schedule_section_is_optional_and_defaults_to_utc() {
        let queue: super::RouteQueueConfig = toml::from_str(
            "name = \"q\"\naccept_immediately = true\n",
        )
        .unwrap();
        assert!(queue.schedule.is_none(), "absent section = always open");
        let queue: super::RouteQueueConfig = toml::from_str(
            r#"
name = "q"
accept_immediately = true
[schedule]
[[schedule.windows]]
days = ["mon", "tue"]
start = "09:00"
end = "17:00"
"#,
        )
        .unwrap();
        assert!(queue.schedule.is_some(), "section parsed: {queue:?}");
        let schedule = queue.schedule.unwrap();
        assert_eq!(schedule.timezone, "UTC", "timezone defaults to UTC");
        assert_eq!(schedule.windows[0].days, vec!["mon", "tue"]);
    }
}

#[cfg(test)]
mod route_order_tests {
    use super::{MatchConditions, RouteRule, sort_routes_for_match};

    fn rule(name: &str, priority: i32, prefix: Option<&str>) -> RouteRule {
        RouteRule {
            name: name.into(),
            priority,
            match_conditions: MatchConditions {
                to_user_prefix: prefix.map(str::to_string),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn names(routes: &[RouteRule]) -> String {
        routes
            .iter()
            .map(|route| route.name.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }

    #[test]
    fn longer_prefix_first_whatever_order_the_rules_come_in() {
        for input in [
            vec![rule("138", 100, Some("138")), rule("1380", 100, Some("1380"))],
            vec![rule("1380", 100, Some("1380")), rule("138", 100, Some("138"))],
        ] {
            let mut routes = input;
            sort_routes_for_match(&mut routes);
            assert_eq!(names(&routes), "1380,138");
        }
    }

    #[test]
    fn nested_prefixes_order_by_length() {
        let mut routes = vec![
            rule("13", 100, Some("13")),
            rule("1", 100, Some("1")),
            rule("13800", 100, Some("13800")),
            rule("138", 100, Some("138")),
            rule("1380", 100, Some("1380")),
        ];
        sort_routes_for_match(&mut routes);
        assert_eq!(names(&routes), "13800,1380,138,13,1");
    }

    #[test]
    fn priority_is_the_primary_key() {
        // An explicit priority overrides specificity, prefix or not.
        let mut routes = vec![rule("1380", 100, Some("1380")), rule("138", 200, Some("138"))];
        sort_routes_for_match(&mut routes);
        assert_eq!(names(&routes), "138,1380");

        let mut routes = vec![rule("1380", 100, Some("1380")), rule("default", 200, None)];
        sort_routes_for_match(&mut routes);
        assert_eq!(names(&routes), "default,1380");

        // A longer prefix on a lower priority stays behind.
        let mut routes = vec![rule("1380", 50, Some("1380")), rule("138", 100, Some("138"))];
        sort_routes_for_match(&mut routes);
        assert_eq!(names(&routes), "138,1380");
    }

    #[test]
    fn rules_without_a_prefix_keep_their_relative_order() {
        let mut routes = vec![
            rule("regex-b", 100, None),
            rule("prefix-9", 100, Some("9")),
            rule("regex-a", 100, None),
            rule("prefix-91", 100, Some("91")),
            rule("catch-all", 100, None),
        ];
        sort_routes_for_match(&mut routes);
        assert_eq!(names(&routes), "prefix-91,prefix-9,regex-b,regex-a,catch-all");
    }

    #[test]
    fn specificity_is_the_prefix_length_in_characters() {
        assert_eq!(rule("x", 0, None).prefix_specificity(), 0);
        assert_eq!(rule("x", 0, Some("")).prefix_specificity(), 0, "an empty prefix is none");
        assert_eq!(rule("x", 0, Some("1380")).prefix_specificity(), 4);
        assert_eq!(rule("x", 0, Some("+86")).prefix_specificity(), 3);
    }

    #[test]
    fn the_prefix_condition_key_is_recognised_in_every_spelling() {
        let canonical = |raw: &str| raw.trim().to_ascii_lowercase().replace(['_', '-'], ".");
        for raw in ["to.user_prefix", "to_user_prefix", "To-User-Prefix", "to.user.prefix"] {
            assert!(MatchConditions::is_prefix_condition_key(&canonical(raw)), "{raw}");
        }
        assert!(!MatchConditions::is_prefix_condition_key(&canonical("to.user")));
    }

    #[test]
    fn toml_reads_to_user_prefix_into_the_field() {
        let rule: RouteRule = toml::from_str(
            r#"
name = "mobile"
priority = 100

[match]
"to.user_prefix" = "1380"
"#,
        )
        .expect("route rule parses");
        assert_eq!(rule.match_conditions.to_user_prefix.as_deref(), Some("1380"));
        assert!(rule.match_conditions.to_user.is_none());
        assert!(
            rule.match_conditions.headers.is_empty(),
            "a typed key is not parked as a header condition"
        );
    }
}

#[cfg(test)]
mod prefix_containment_tests {
    use super::{RouteDirection, 
        PrefixContainment, PrefixRelation, PrefixRuleFacts, prefix_containment,
    };

    fn rule(name: &str, priority: i32, prefix: &str) -> PrefixRuleFacts {
        PrefixRuleFacts {
            id: Some(name.len() as i64),
            name: name.into(),
            priority,
            prefix: prefix.into(),
            direction: RouteDirection::Any,
            has_other_conditions: false,
        }
    }

    #[test]
    fn rules_restricted_to_different_directions_never_shadow_each_other() {
        let mut inbound = rule("inbound-138", 100, "138");
        inbound.direction = RouteDirection::Inbound;
        let mut outbound = rule("outbound-1380", 100, "1380");
        outbound.direction = RouteDirection::Outbound;
        // Same prefix, disjoint directions: no relation in either order.
        let mut other_inbound = rule("inbound-1380-nested", 50, "1380");
        other_inbound.direction = RouteDirection::Inbound;

        let relations = prefix_containment(&[inbound, outbound, other_inbound]);
        // 1380-nested sits under inbound-138 (same direction); nothing
        // relates to the outbound rule.
        assert_eq!(
            relations.len(),
            1,
            "rules on disjoint directions stand in no relation"
        );
        assert_eq!(relations[0].wider.name, "inbound-138");
        assert_eq!(relations[0].narrower.name, "inbound-1380-nested");
    }

    fn names(relations: &[PrefixContainment]) -> Vec<String> {
        relations
            .iter()
            .map(|relation| {
                format!(
                    "{} {} {}",
                    relation.wider.name,
                    match relation.relation {
                        PrefixRelation::Shadowed => "shadows",
                        PrefixRelation::ShadowedWhenOtherConditionsHold => "partly shadows",
                        PrefixRelation::NarrowerWins => "is narrowed by",
                    },
                    relation.narrower.name
                )
            })
            .collect()
    }

    #[test]
    fn nested_prefixes_at_one_priority_is_longest_prefix_routing_not_a_conflict() {
        let relations = prefix_containment(&[rule("138", 100, "138"), rule("1380", 100, "1380")]);
        assert_eq!(names(&relations), ["138 is narrowed by 1380"]);
        assert_eq!(relations[0].relation, PrefixRelation::NarrowerWins);
    }

    #[test]
    fn a_wider_rule_with_a_higher_priority_kills_the_nested_one() {
        let relations = prefix_containment(&[rule("1380", 100, "1380"), rule("138", 200, "138")]);
        assert_eq!(names(&relations), ["138 shadows 1380"]);
        assert_eq!(relations[0].relation, PrefixRelation::Shadowed);
    }

    #[test]
    fn a_wider_rule_with_other_conditions_only_partly_shadows() {
        let mut wide = rule("138", 200, "138");
        wide.has_other_conditions = true;
        let relations = prefix_containment(&[rule("1380", 100, "1380"), wide]);
        assert_eq!(names(&relations), ["138 partly shadows 1380"]);
    }

    #[test]
    fn every_nesting_level_is_reported_widest_first() {
        let relations = prefix_containment(&[
            rule("13800", 100, "13800"),
            rule("1", 100, "1"),
            rule("138", 100, "138"),
            rule("1380", 100, "1380"),
            rule("139", 100, "139"),
        ]);
        assert_eq!(
            names(&relations),
            [
                "1 is narrowed by 138",
                "1 is narrowed by 1380",
                "1 is narrowed by 13800",
                "1 is narrowed by 139",
                "138 is narrowed by 1380",
                "138 is narrowed by 13800",
                "1380 is narrowed by 13800",
            ]
        );
    }

    #[test]
    fn same_prefix_at_one_priority_the_first_stored_wins() {
        let relations = prefix_containment(&[rule("first", 100, "138"), rule("second", 100, "138")]);
        assert_eq!(names(&relations), ["first shadows second"]);
        assert_eq!(relations[0].relation, PrefixRelation::Shadowed);
    }

    #[test]
    fn same_prefix_the_higher_priority_wins_whatever_the_order() {
        let relations = prefix_containment(&[rule("low", 100, "138"), rule("high", 200, "138")]);
        assert_eq!(names(&relations), ["high shadows low"]);
    }

    #[test]
    fn the_report_is_ordered_by_the_rule_that_covers_after_the_roles_are_settled() {
        // "high" (priority 300) ties with "low" on the prefix but is tried
        // first, so it covers "low" and "deep" — and comes before the
        // priority-200 "nine", whatever order the pairs were found in.
        let relations = prefix_containment(&[
            rule("deep", 100, "1380"),
            rule("nine", 200, "9"),
            rule("five", 50, "95"),
            rule("low", 100, "138"),
            rule("high", 300, "138"),
        ]);
        assert_eq!(
            names(&relations),
            ["high shadows low", "high shadows deep", "nine shadows five", "low is narrowed by deep"]
        );
    }

    #[test]
    fn a_wider_rule_on_a_lower_priority_is_just_narrowed() {
        let relations = prefix_containment(&[rule("138", 50, "138"), rule("1380", 100, "1380")]);
        assert_eq!(names(&relations), ["138 is narrowed by 1380"]);
    }

    #[test]
    fn unrelated_or_empty_prefixes_have_no_containment() {
        assert!(prefix_containment(&[rule("138", 100, "138"), rule("139", 100, "139")]).is_empty());
        // An empty prefix is "no condition", not a prefix rule.
        assert!(prefix_containment(&[rule("any", 100, ""), rule("138", 100, "138")]).is_empty());
        assert!(prefix_containment(&[]).is_empty());
    }

    #[test]
    fn prefixes_are_compared_on_character_boundaries() {
        // A multi-byte prefix is split on characters, never inside one.
        let relations = prefix_containment(&[rule("wide", 100, "+86"), rule("narrow", 100, "+86138")]);
        assert_eq!(names(&relations), ["wide is narrowed by narrow"]);
        assert_eq!(relations[0].wider.prefix, "+86");
    }
}
