//! Global session-id resolution and generation.
//!
//! Every logical call carries one global session id — a lowercase hex string.
//! Freshly generated ids are [`settings()`](SessionIdSettings) long
//! (`proxy.session_id_length`, default **32**: the historical UUID v4 simple
//! form; shorter ids such as 16 are opt-in). Inherited ids — upstream
//! `Session-ID` headers, UUID-shaped Call-IDs, CC-UUI data — are kept
//! verbatim, so 32-hex and short ids coexist in the wild.
//!
//! Resolution order for an inbound INVITE:
//!
//! 1. `Session-ID` header local part (upstream PBX/SBC already assigned one);
//! 2. the configured custom correlation header (`proxy.session_id_default_header`,
//!    or the trunk-level `session_id_header` override) — consulted only when
//!    the request is trunk-sourced (the trunk-only trust gate lives at the
//!    proxy seam, `CallModule::resolve_inbound_session_id`, which owns the
//!    request cookie) and BEFORE the standard `Session-ID` header — a trunk
//!    declaring its own correlation header wins over anything else. Values
//!    are any safe caller-chosen string ([`normalize_custom`]:
//!    `A-Za-z0-9._@-`, ≤120 chars) — no hex/UUID shape requirement. Non-hex
//!    values correlate through the internal channels only (events / CDR /
//!    CallMeta); they skip the RFC wire channels (`build_wire_header` never
//!    stamps a non-id-shaped `Session-ID` header);
//! 3. the SIP Call-ID when it is id-shaped (32 hex chars or the configured
//!    length; dashed RFC 4122 form is normalized) — unless
//!    `session_id_inherit_callid` is disabled;
//! 4. a freshly generated random id.
//!
//! Plain P2P extension-to-extension calls (no queue/ivr/app/forwarding) keep
//! the legacy behaviour: the Call-ID is used verbatim and no Session-ID is
//! generated or injected on the outgoing leg.
//!
//! Wire format of the outgoing `Session-ID` header is configurable
//! (`proxy.session_id_header_mode`): `native` stamps the internal id verbatim
//! (short ids are not strictly RFC 7989 shaped — strict peers discard the
//! header and fall back to Call-ID correlation), `rfc7989` zero-pads the id
//! to 32 hex chars so the header always satisfies the RFC.

use std::sync::RwLock;

use rsipstack::sip::{Header, HeadersExt, Request};

/// Cross-node queue dispatch carries the dispatching (routing) session's
/// resolved user_data so the agent-home node installs it at leg creation —
/// an event carrying it would land AFTER the first ringing/answered
/// callbacks (production 2026-12-11: agent callbacks with an EMPTY kz_GVPID
/// on immediate cross-node dispatch).
///
/// Wire channel: RFC 3326 `Reason` header with our protocol token and the
/// snapshot as base64url(JSON) in the quoted `text` parameter — the same
/// pattern as the blind-release facts. A quoted string has no length limit,
/// and custom `X-*` headers are not allowed on the wire (protocol red line);
/// the RFC 7433 UUI segment cannot carry this (256-octet cap vs 3.5 KB).
pub(super) const DISPATCH_USER_DATA_REASON_PROTOCOL: &str = "RustPBX-Dispatch-UserData";
/// Total carry cap for the dispatch user_data snapshot. A snapshot at or
/// below this size rides the dispatch INVITE as one or more RFC 3326 `Reason`
/// headers (see [`DISPATCH_USER_DATA_CHUNK_BYTES`]); anything larger is
/// simply not carried — the receiving node then resolves the call locally
/// (own → routing → root). 32 KB bounds the retransmission amplification of
/// a UDP dispatch INVITE while covering realistic screen-pop payloads
/// (the historical 3.5 KB cap dropped real CRM snapshots).
pub(crate) const DISPATCH_USER_DATA_MAX_BYTES: usize = 32_000;
/// Binary payload per `Reason` header. One ~2.4 KB header line stays within
/// the per-header limits of typical intermediary proxies; a single 32 KB
/// header line would not.
pub(crate) const DISPATCH_USER_DATA_CHUNK_BYTES: usize = 1800;

/// Freeze a dispatching session's resolved user_data into the dispatch
/// INVITE. Snapshots up to [`DISPATCH_USER_DATA_MAX_BYTES`] are carried:
/// within one chunk the header is exactly the historical single-header form
/// (no `part` parameter, so pre-chunking receivers still read it), larger
/// snapshots are split across several `Reason` headers carrying
/// `part=N/total` parameters. `None` when the object is empty or over the
/// size cap (the receiver then keeps its own resolution order — own →
/// routing → root).
pub(crate) fn dispatch_user_data_reason_headers(
    data: &serde_json::Map<String, serde_json::Value>,
) -> Vec<Header> {
    use base64::Engine as _;

    if data.is_empty() {
        return Vec::new();
    }
    let body = serde_json::Value::Object(data.clone()).to_string();
    if body.len() > DISPATCH_USER_DATA_MAX_BYTES {
        // Counted so the frequency shows whether the cap needs raising:
        // nothing else delivers an over-cap snapshot to the agent's node.
        metrics::counter!(
            "rwi_dispatch_user_data_carry_fallback_total",
            "reason" => "over_cap"
        )
        .increment(1);
        tracing::warn!(
            size = body.len(),
            cap = DISPATCH_USER_DATA_MAX_BYTES,
            "dispatch user_data over carry cap — not carried; the agent node resolves the call without it"
        );
        return Vec::new();
    }
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(body.as_bytes());
    if encoded.len() <= DISPATCH_USER_DATA_CHUNK_BYTES {
        return vec![Header::Reason(rsipstack::sip::Reason::new(format!(
            "{DISPATCH_USER_DATA_REASON_PROTOCOL};text=\"{encoded}\""
        )))];
    }
    let total = encoded.len().div_ceil(DISPATCH_USER_DATA_CHUNK_BYTES);
    (0..total)
        .map(|part| {
            let slice = &encoded[part * DISPATCH_USER_DATA_CHUNK_BYTES
                ..((part + 1) * DISPATCH_USER_DATA_CHUNK_BYTES).min(encoded.len())];
            Header::Reason(rsipstack::sip::Reason::new(format!(
                "{DISPATCH_USER_DATA_REASON_PROTOCOL};part={}/{total};text=\"{slice}\"",
                part + 1
            )))
        })
        .collect()
}

/// One carried chunk: its `part=N/total` position (1-based) and the base64url
/// text. `None` for the part pair on the single-header form (no parameters).
fn carried_dispatch_chunk(reason: &rsipstack::sip::Reason) -> Option<(Option<(usize, usize)>, String)> {
    let value = reason.value().trim_start();
    let text = value
        .split_once("text=\"")
        .map(|(_, rest)| rest.strip_suffix('"').unwrap_or(rest))?
        .trim()
        .to_string();
    let part = value.split(';').find_map(|param| {
        let (key, rest) = param.trim().split_once('=')?;
        if !key.eq_ignore_ascii_case("part") {
            return None;
        }
        let (current, total) = rest.split_once('/')?;
        Some((current.trim().parse::<usize>().ok()?, total.trim().parse::<usize>().ok()?))
    });
    Some((part, text))
}

/// Parse the carried user_data back out of a dispatch INVITE's `Reason`
/// headers: chunks of our protocol token reassembled in `part` order, else
/// `None` — the receiver keeps its existing resolution order (own → routing
/// → root). A single header without a `part` parameter is the historical
/// pre-chunking form and is accepted as-is.
pub(crate) fn carried_dispatch_user_data(
    headers: &rsipstack::sip::Headers,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    use base64::Engine as _;

    let mut chunks: Vec<(usize, usize, String)> = Vec::new();
    for header in headers.iter() {
        let Header::Reason(reason) = header else {
            continue;
        };
        if !reason.value().trim_start().starts_with(DISPATCH_USER_DATA_REASON_PROTOCOL) {
            continue;
        }
        let (part, text) = carried_dispatch_chunk(reason)?;
        match part {
            None => {
                // The single-header form: it must be the only chunk of ours.
                if !chunks.is_empty() {
                    return None;
                }
                chunks.push((1, 1, text));
            }
            Some((current, total)) => {
                if total == 0 || current == 0 || current > total {
                    return None;
                }
                chunks.push((current, total, text));
            }
        }
    }
    if chunks.is_empty() {
        return None;
    }
    // Every chunk must agree on the total and cover 1..=total exactly once.
    let total = chunks[0].1;
    if chunks.len() != total || chunks.iter().any(|(_, chunk_total, _)| *chunk_total != total) {
        return None;
    }
    chunks.sort_by_key(|(current, _, _)| *current);
    for (position, (current, _, _)) in chunks.iter().enumerate() {
        if *current != position + 1 {
            return None;
        }
    }
    let mut body: Vec<u8> = Vec::with_capacity(total * DISPATCH_USER_DATA_CHUNK_BYTES);
    for (_, _, text) in &chunks {
        body.extend_from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(text)
                .ok()?,
        );
    }
    if body.len() > DISPATCH_USER_DATA_MAX_BYTES {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_slice(&body).ok()?;
    let obj = parsed.as_object()?.clone();
    if obj.is_empty() {
        return None;
    }
    Some(obj)
}
/// Outgoing `Session-ID` header wire format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionIdHeaderMode {
    /// Stamp the internal id verbatim (`local;remote=NIL`). Ids shorter than
    /// 32 hex chars bypass rsipstack's RFC 7989 validation and are carried as
    /// a raw header; strict peers ignore the header (graceful degradation to
    /// Call-ID correlation).
    #[default]
    Native,
    /// Zero-pad the id on the left to 32 hex chars so the header always
    /// satisfies RFC 7989's UUID shape.
    Rfc7989,
}

/// Session-id generator settings, seeded from `[proxy]` config at startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionIdSettings {
    /// Length of freshly generated ids in hex chars (8..=32).
    pub length: usize,
    /// Wire format of the outgoing `Session-ID` header.
    pub header_mode: SessionIdHeaderMode,
    /// Reuse id-shaped incoming Call-IDs as session ids.
    pub inherit_callid: bool,
    /// Custom inbound correlation header (`proxy.session_id_default_header`,
    /// or the trunk-level `session_id_header` override at the proxy seam).
    /// Consulted after cluster child-leg adoption and BEFORE the standard
    /// `Session-ID` header. Trunk-sourced requests only.
    pub source_header: Option<String>,
}

impl Default for SessionIdSettings {
    fn default() -> Self {
        // Defaults mirror the historical behaviour exactly: 32-hex ids
        // (UUID v4 simple), native headers, Call-ID reuse enabled, no
        // custom source headers.
        Self {
            length: 32,
            header_mode: SessionIdHeaderMode::Native,
            inherit_callid: true,
            source_header: None,
        }
    }
}

/// Legal bounds for [`SessionIdSettings::length`].
pub const LENGTH_MIN: usize = 8;
pub const LENGTH_MAX: usize = 32;

// Classification: startup-immutable **configuration** — written exactly once
// by `init_settings` at server boot (proxy/server.rs), read-only afterwards.
// Injection candidates exist (SipServerInner.proxy_config carries the same
// values) but `settings()` is consumed deep inside SIP wire building
// (`build_wire_header`) and routing fallbacks; threading the settings there
// was judged higher-risk than the static (no leak surface, single writer).

/// Upper bound for CUSTOM session ids (explicit originate override,
/// `session_id_default_header`): fits the CDR `session_id` column
/// (VARCHAR(120)) and every artifact filename derived from it.
pub const CUSTOM_ID_MAX: usize = 120;

/// Normalize a CUSTOM session id — any caller-chosen string subject to
/// safety bounds only, NOT the hex/UUID shape of generated ids.
///
/// Rules: edge whitespace trimmed; must be non-empty, at most
/// [`CUSTOM_ID_MAX`] chars, and consist solely of visible ASCII word
/// characters (`A-Za-z0-9._@-`). That charset is safe everywhere the id
/// flows: as a SIP Call-ID user part (agent legs dial the root id verbatim),
/// as a recording-artifact filename component (no path separators / control
/// chars), and as a DB/event string. `None` → the caller skips the value
/// (custom channels are correlation hints, never hard constraints).
pub fn normalize_custom(candidate: &str) -> Option<String> {
    let v = candidate.trim();
    if v.is_empty() || v.len() > CUSTOM_ID_MAX {
        return None;
    }
    if !v
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'-'))
    {
        return None;
    }
    Some(v.to_string())
}

/// Additive consultation identity for cluster delivery — RFC 7433 UUI data
/// segments (`consult-parent=` / `consult-session=` parameters on the CC
/// UUI header, see `call::uui::set_uui_consult_params`). Callers must first
/// verify the source is a cluster peer with a declared child-leg intent;
/// the params are correlation hints, never hard constraints.
pub(crate) fn extract_peer_consultation_ids(request: &Request) -> Option<(String, String)> {
    let uui = crate::call::uui::extract_cc_uui(&request.headers)?;
    let parent = normalize_custom(uui.consult_parent.as_deref()?)?;
    let child = normalize_custom(uui.consult_session.as_deref()?)?;
    (child != parent).then_some((parent, child))
}

/// Attended-transfer commit facts ride the `consult-state=talk` UUI header
/// (RFC 7433) as parameters — never a custom header. The dispatching node
/// stamps them on the UPDATE toward the retained participant's registration
/// node; that node trusts them only from a cluster transport peer AND only
/// when they match the consult ids captured by the original cluster INVITE.
pub(crate) const COMMIT_ROOT: &str = "commit-root";
pub(crate) const COMMIT_CONSULT: &str = "commit-consult";
pub(crate) const COMMIT_DIRECTION: &str = "commit-direction";
pub(crate) const COMMIT_TRANSFEROR: &str = "commit-transferor";
pub(crate) const COMMIT_PARTIES: &str = "commit-parties";
pub(crate) const COMMIT_PARAMS: [&str; 5] = [
    COMMIT_ROOT,
    COMMIT_CONSULT,
    COMMIT_DIRECTION,
    COMMIT_TRANSFEROR,
    COMMIT_PARTIES,
];

/// The commit facts read from one `consult-state` UUI header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttendedCommit {
    pub root: String,
    pub consult: String,
    pub direction: String,
    pub transferor: Option<String>,
    /// JSON `RootCallInfo`, when the dispatching node captured the parties.
    pub parties: Option<String>,
}

/// Parse the commit facts: exactly one UUI header may carry them.
pub(crate) fn attended_commit_from_headers(
    headers: &rsipstack::sip::Headers,
) -> Option<AttendedCommit> {
    let commits: Vec<String> = headers
        .iter()
        .filter(|h| h.name().eq_ignore_ascii_case(crate::call::uui::UUI_HEADER_NAME))
        .map(|h| h.value().to_string())
        .filter(|v| crate::call::uui::uui_param(v, COMMIT_ROOT).is_some())
        .collect();
    if commits.len() != 1 {
        return None;
    }
    let value = &commits[0];
    Some(AttendedCommit {
        root: crate::call::uui::uui_param(value, COMMIT_ROOT)?,
        consult: crate::call::uui::uui_param(value, COMMIT_CONSULT)?,
        direction: crate::call::uui::uui_param(value, COMMIT_DIRECTION)?,
        transferor: crate::call::uui::uui_param(value, COMMIT_TRANSFEROR),
        parties: crate::call::uui::uui_param(value, COMMIT_PARTIES),
    })
}

/// Build the `consult-state=talk` UUI value carrying the commit facts.
pub(crate) fn attended_commit_uui_value(
    root: &str,
    consult: &str,
    direction: &str,
    transferor: &str,
    parties: Option<&serde_json::Value>,
) -> String {
    let mut params: Vec<(&str, &str)> = vec![
        (COMMIT_ROOT, root),
        (COMMIT_CONSULT, consult),
        (COMMIT_DIRECTION, direction),
        (COMMIT_TRANSFEROR, transferor),
    ];
    let parties_json = parties.map(serde_json::Value::to_string);
    if let Some(parties) = parties_json.as_deref() {
        params.push((COMMIT_PARTIES, parties));
    }
    crate::call::uui::append_uui_params("consult-state=talk", &params)
}

/// A From-header URI parameter (RFC 3261) by which a dispatching node opts
/// its routed consultation leg into the DATA JOIN: the registration node
/// then correlates the attended-transfer outcome with the selected peer
/// dialog (`call_consultation_outcome`). A URI parameter — not a header —
/// because older dispatchers copy custom headers from registrations and
/// could not produce the matching outcome.
pub(crate) const CONSULT_DATA_JOIN_PARAM: &str = "cc-consult-data-join-v1";

/// Whether the peer's INVITE opted into the consultation data join: exactly
/// one generated From marker (see [`generated_from_marker`]).
pub(crate) fn peer_consultation_uses_data_join(request: &Request) -> bool {
    generated_from_marker(request, CONSULT_DATA_JOIN_PARAM)
}

/// Whether the request's generated From header carries exactly one
/// valueless `marker` URI parameter (RFC 3261). Only the dispatcher that
/// generated the From can supply it: location-supplied headers can carry
/// arbitrary copied metadata from older nodes, so a header alone never
/// proves the origin.
fn generated_from_marker(request: &Request, marker: &str) -> bool {
    use rsipstack::sip::{Param, ToTypedHeader};

    let mut from_headers = request.headers.iter().filter(|header| {
        header.name().eq_ignore_ascii_case("From") || header.name().eq_ignore_ascii_case("f")
    });
    let Some(rsipstack::sip::Header::From(from)) = from_headers.next() else {
        return false;
    };
    if from_headers.next().is_some() {
        return false;
    }
    let Ok(from) = from.typed() else {
        return false;
    };
    let mut markers = from.params.iter().filter(|param| {
        matches!(param, Param::Other(name, _) if name.value().eq_ignore_ascii_case(marker))
    });
    matches!(markers.next(), Some(Param::Other(_, None))) && markers.next().is_none()
}

/// Logical root a peer dispatches an independently controlled trunk leg
/// under. It rides the CC UUI header as the `reentry-root=` data segment
/// (RFC 7433; the 0.5.1 X-RustPBX-Reentry-Root header is not absorbed) and
/// is trusted only behind the generated From marker
/// `rustpbx-reentry-v1`.
pub(crate) const PEER_REENTRY_FROM_PARAM: &str = "rustpbx-reentry-v1";
pub(crate) const PEER_REENTRY_ROOT_PARAM: &str = "reentry-root";

pub(crate) fn extract_peer_reentry_root(request: &Request) -> Option<String> {
    if !generated_from_marker(request, PEER_REENTRY_FROM_PARAM) {
        return None;
    }
    // The CC UUI header's raw value carries the data segments; the param is
    // read from it directly (exactly one CC UUI header, as everywhere).
    let mut values = request.headers.iter().filter(|header| {
        header.name().eq_ignore_ascii_case(crate::call::uui::UUI_HEADER_NAME)
            && crate::call::uui::parse_uui(&header.value()).is_some()
    }).map(|header| header.value().to_string());
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let root = crate::call::uui::uui_param(&value, PEER_REENTRY_ROOT_PARAM)?;
    normalize_custom(&root)
}

/// Stamp the logical root onto the CC UUI header for a peer-dispatched
/// trunk leg (the producer side of [`extract_peer_reentry_root`]). The
/// From marker is the caller's job (it must be on the generated From).
pub(crate) fn set_peer_reentry_root(headers: &mut Vec<rsipstack::sip::Header>, root: &str) {
    crate::call::uui::set_uui_param(headers, PEER_REENTRY_ROOT_PARAM, root);
}

/// A From-header parameter (RFC 3261) by which the node dispatching an agent
/// leg says that its own session has the call's full-call recorder running:
/// the node that takes the leg then makes no second recording of the call
/// (see `crate::call::cookie::OwnerRecordsCall`). Presence means yes. A leg
/// without the parameter is recorded by the receiving node by its own rules
/// — which is also what the legs of an older dispatcher get. Trusted only
/// from a cluster peer (`SipSession::from_cluster_peer`).
pub(crate) const OWNER_RECORDS_FROM_PARAM: &str = "rustpbx-owner-records-v1";

/// Whether the dispatcher's generated From says it records the call
/// (exactly one marker, see [`generated_from_marker`]).
pub(crate) fn owner_records_the_call(request: &Request) -> bool {
    generated_from_marker(request, OWNER_RECORDS_FROM_PARAM)
}

/// Serialisation lock for settings-swapping tests: the generator settings
/// are process-global, so tests in this crate that install their own
/// settings hold this lock for the whole test — sibling swaps (negative
/// assertions in particular) must not interleave.
#[cfg(test)]
pub(crate) fn settings_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

static SETTINGS: RwLock<SessionIdSettings> = RwLock::new(SessionIdSettings {
    length: 32,
    header_mode: SessionIdHeaderMode::Native,
    inherit_callid: true,
    source_header: None,
});

/// Install startup settings. Invalid lengths are clamped into
/// `[LENGTH_MIN, LENGTH_MAX]`; the effective value is returned.
pub fn init_settings(
    length: usize,
    header_mode: SessionIdHeaderMode,
    inherit_callid: bool,
    source_header: Option<String>,
) -> usize {
    let length = length.clamp(LENGTH_MIN, LENGTH_MAX);
    if let Ok(mut settings) = SETTINGS.write() {
        *settings = SessionIdSettings {
            length,
            header_mode,
            inherit_callid,
            source_header,
        };
    }
    length
}

/// Current settings (a cheap clone: one atomic refcount bump for the
/// source-header list; generation is per-call, not per-packet).
pub fn settings() -> SessionIdSettings {
    SETTINGS.read().map(|s| s.clone()).unwrap_or_default()
}

/// Generate a fresh global session id (`settings().length` random hex chars).
pub fn generate() -> String {
    generate_with(settings().length)
}

/// Generate a fresh id of exactly `length` random lowercase hex chars.
///
/// Drawn from a uniform 128-bit random value — unlike a truncated UUID v4
/// there is no fixed version/variant nibble at predictable positions.
pub fn generate_with(length: usize) -> String {
    let length = length.clamp(LENGTH_MIN, LENGTH_MAX);
    format!("{:032x}", rand::random::<u128>())[..length].to_string()
}

/// Normalize a candidate id to its canonical lowercase hex form.
///
/// Accepts bare 32 hex chars, ids of the configured length, and dashed
/// RFC 4122 UUIDs. Returns `None` for anything else (`Call-ID`s with a host
/// part, other lengths, all-zero (nil) values, garbage, ...).
pub fn normalize(candidate: &str) -> Option<String> {
    normalize_with(candidate, settings().length)
}

/// [`normalize`] against an explicit length (unit-testable variant).
pub fn normalize_with(candidate: &str, length: usize) -> Option<String> {
    let v: String = candidate
        .trim()
        .trim_start_matches("urn:uuid:")
        .replace('-', "")
        .to_ascii_lowercase();
    if v.len() != LENGTH_MAX && v.len() != length.clamp(LENGTH_MIN, LENGTH_MAX) {
        return None;
    }
    if !v.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    // Nil semantics at any accepted length (RFC 7989 §5 reserves all-zeros).
    if v.bytes().all(|b| b == b'0') {
        return None;
    }
    Some(v)
}

/// True when the candidate can serve as a global session id as-is.
pub fn is_session_id_like(candidate: &str) -> bool {
    normalize(candidate).is_some()
}

/// Resolve the global session id for an inbound request.
///
/// See the module docs for the resolution order. `fallback` is the SIP
/// Call-ID (or any caller-provided candidate).
pub fn resolve_incoming(request: &Request, fallback_call_id: &str) -> String {
    if let Some(local) = extract_inherited(request) {
        return local;
    }
    if let Some(id) = extract_configured_source_headers(request) {
        return id;
    }
    normalize_or_generate(fallback_call_id)
}

/// Consult the configured custom correlation header
/// (`proxy.session_id_default_header`) on an inbound request.
///
/// This channel OUTRANKS the standard `Session-ID` header — the proxy seam
/// checks the trunk-level override / this global default BEFORE
/// [`extract_inherited`]. The TRUNK-ONLY trust gate also lives at the proxy
/// seam: this function trusts whatever the caller already decided about the
/// source.
pub fn extract_configured_source_headers(request: &Request) -> Option<String> {
    let current = settings();
    let name = current.source_header.as_deref()?;
    extract_from_source_header(request, name)
}

/// Extract a global session id from an explicit correlation header name.
///
/// Header name matches case-insensitively (SIP grammar). The value goes
/// through [`normalize_custom`] — any safe caller-chosen string, no
/// hex/UUID shape requirement. A present header whose value is unusable
/// (empty, overlong, unsafe charset) is skipped with a warning — the
/// header is an explicit correlation channel, not a hard constraint, so a
/// malformed value degrades to the next channel instead of failing the
/// call.
pub fn extract_from_source_header(request: &Request, name: &str) -> Option<String> {
    for header in request.headers.iter() {
        let Header::Other(header_name, value) = header else {
            continue;
        };
        if !header_name.eq_ignore_ascii_case(name) {
            continue;
        }
        match normalize_custom(value.trim()) {
            Some(id) => return Some(id),
            None => {
                tracing::warn!(
                    header = %header_name,
                    "session_id source header value unusable (empty, over 120 chars, or \
                     characters outside A-Za-z0-9._@-); ignoring"
                );
            }
        }
    }
    None
}

/// Derive the session id for a call we originate, honouring
/// `session_id_inherit_callid`: when disabled the caller-provided id is never
/// reused and a fresh id is generated (the Call-ID keeps its wire role only).
/// Whether a NON-peer device INVITE's CC-UUI data part may seed root linkage
/// as a CUSTOM (non-hex) correlation string.
///
/// The operator must opt in (`proxy.session_id_device_custom_root`). The INVITE
/// cannot be trunk-sourced (external callers keep the UUID-shape entropy
/// gate — custom business ids are guessable), the source cannot be a cluster
/// peer (the peer seam has its own unconditional custom channel), and the
/// UUI must declare a known `leg=` dial intent (root linkage is a CC-leg
/// concept; arbitrary UUI data parts never root calls). The fixed
/// `self-dial` marker (restsend cannot echo its wire root) declares intent
/// WITHOUT carrying a root id and never links. The caller still applies
/// `normalize_custom` to the data part itself.
pub fn device_custom_root_linkage_allowed(
    enabled: bool,
    from_peer: bool,
    from_trunk: bool,
    leg: Option<&str>,
    data: &str,
) -> bool {
    enabled
        && !from_peer
        && !from_trunk
        && leg.is_some_and(crate::call::uui::is_known_leg_role)
        && !data.eq_ignore_ascii_case("self-dial")
}

pub fn derive_from_call_id(candidate: &str) -> String {
    if settings().inherit_callid {
        normalize_or_generate(candidate)
    } else {
        generate()
    }
}

/// Normalize a caller-provided id, generating a fresh id when it does not fit
/// the id format (e.g. Call-IDs longer than a UUID).
pub fn normalize_or_generate(candidate: &str) -> String {
    normalize(candidate).unwrap_or_else(generate)
}

/// Extract an upstream global session id from an inbound request's
/// `Session-ID` header, when present.
///
/// Unlike [`resolve_incoming`] this never falls back to the Call-ID and
/// never generates a fresh id — used to re-attach an inbound leg to an
/// existing logical call (root inheritance).
pub fn extract_inherited(request: &Request) -> Option<String> {
    request
        .session_id_header()
        .and_then(|header| parse_wire_header(header.value()))
}

/// Extract the local id from a raw `Session-ID` header value
/// (`local;remote=...` or the legacy `local;remote` form).
///
/// rsipstack's `SessionId::local_uuid()` only recognizes 32-hex values; this
/// parser is deliberately liberal (any hex id in `[LENGTH_MIN, LENGTH_MAX]`)
/// so natively stamped short ids round-trip between nodes configured with
/// different lengths. The header is an explicit correlation channel — unlike
/// Call-ID reuse there is no accidental-shape risk in accepting it.
pub fn parse_wire_header(raw: &str) -> Option<String> {
    let local = raw.split(';').next().unwrap_or("").trim();
    normalize_inherited(local)
}

/// Validate an explicitly inherited id independently of the local generator
/// length, so forwarding across differently configured nodes preserves it.
pub fn normalize_inherited(candidate: &str) -> Option<String> {
    let v: String = candidate
        .trim()
        .trim_start_matches("urn:uuid:")
        .replace('-', "")
        .to_ascii_lowercase();
    if !v.len().ge(&LENGTH_MIN) || !v.len().le(&LENGTH_MAX) {
        return None;
    }
    if !v.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    // Nil semantics at any accepted length (RFC 7989 §5 reserves all-zeros).
    if v.bytes().all(|b| b == b'0') {
        return None;
    }
    Some(v)
}

/// Wire representation for stamping a session id on an outgoing INVITE.
///
/// Returns `(InviteOption.session_id, extra_header)` — exactly one side is
/// set. Ids that satisfy rsipstack's 32-hex validation (plain 32-hex, or any
/// id under `rfc7989` mode after zero-padding) ride the regular
/// `InviteOption.session_id` field; native-mode short ids cannot pass that
/// validation (`invitation.rs` rejects the whole request), so they are
/// carried as a raw `Session-ID` header in `InviteOption.headers` instead
/// (`SessionId::new` does not validate).
pub fn build_wire_header(id: Option<&str>) -> (Option<String>, Option<Header>) {
    let Some(id) = id else {
        return (None, None);
    };
    let Some(clean) = normalize_inherited(id) else {
        // Defensive: never stamp a non-id-shaped candidate on the wire.
        return (None, None);
    };
    if clean.len() == LENGTH_MAX {
        return (Some(clean), None);
    }
    match settings().header_mode {
        SessionIdHeaderMode::Rfc7989 => {
            // Zero-pad on the left: deterministic, reversible shape, and
            // rsipstack accepts the result without any bypass.
            (Some(format!("{:0>32}", clean)), None)
        }
        SessionIdHeaderMode::Native => {
            use rsipstack::sip::headers::SessionId;
            let header = Header::from(SessionId::new(format!(
                "{};remote={}",
                clean,
                SessionId::NIL
            )));
            (None, Some(header))
        }
    }
}

/// Ensure exactly one outbound custom correlation header carries `value`.
///
/// The header is a system-level correlation channel: when a previous value is
/// already present (header passthrough, route rewrite, CTI-supplied headers),
/// the logical-call ROOT id wins — the peer must always see the retained root,
/// never a stale/legacy value. A standard typed header with the same name is
/// never overwritten (that would corrupt SIP framing); the caller gets a
/// warning instead of a broken message.
pub fn set_correlation_header(headers: &mut Vec<Header>, name: &str, value: &str) {
    // Custom correlation headers are X-* extensions. Refusing anything else
    // keeps a misconfigured trunk from replacing a standard SIP header
    // (Call-ID / User-to-User / ...) with an `Other` duplicate.
    let is_x_header = name
        .get(..2)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("X-"));
    if !is_x_header {
        tracing::warn!(
            header = %name,
            "session-id correlation header must be an X-* custom header; not stamping"
        );
        return;
    }
    if headers.iter().any(|header| {
        header.name().eq_ignore_ascii_case(name) && !matches!(header, Header::Other(_, _))
    }) {
        tracing::warn!(
            header = %name,
            "session-id correlation header name collides with a standard SIP header; not stamping"
        );
        return;
    }
    let previous = headers
        .iter()
        .find(|header| header.name().eq_ignore_ascii_case(name))
        .map(|header| header.value().to_string());
    headers.retain(|header| !header.name().eq_ignore_ascii_case(name));
    if let Some(previous) = previous
        && previous != value
    {
        tracing::warn!(
            header = %name,
            previous = %previous,
            value = %value,
            "replacing outbound session-id correlation header with the logical-call root id"
        );
    }
    headers.push(Header::Other(name.to_string(), value.to_string()));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The peer re-entry root rides the CC UUI `reentry-root=` segment and
    /// is trusted only behind the generated From marker; a copied
    /// X-RustPBX-Reentry-Root header never counts (0.5.1's wire shape is
    /// not absorbed).
    #[test]
    fn the_owner_records_marker_is_a_generated_from_parameter_exactly_once() {
        use rsipstack::sip::{Header, Param, ToTypedHeader};

        fn request(markers: usize) -> Request {
            let mut request = crate::proxy::tests::common::create_test_request(
                rsipstack::sip::Method::Invite,
                "dispatcher",
                None,
                "example.test",
                None,
            );
            for header in request.headers.iter_mut() {
                if let Header::From(from) = header {
                    let mut from = from.typed().unwrap();
                    from.params.extend((0..markers).map(|_| {
                        Param::Other(OWNER_RECORDS_FROM_PARAM.into(), None)
                    }));
                    *header = from.into();
                    break;
                }
            }
            request
        }

        assert!(!owner_records_the_call(&request(0)), "nothing said");
        assert!(owner_records_the_call(&request(1)));
        assert!(
            !owner_records_the_call(&request(2)),
            "a copied, duplicated parameter is not a generated From"
        );
        // The other generated From parameters do not count as this one.
        let mut other = request(0);
        for header in other.headers.iter_mut() {
            if let Header::From(from) = header {
                let mut from = from.typed().unwrap();
                from.params.push(Param::Other(PEER_REENTRY_FROM_PARAM.into(), None));
                *header = from.into();
            }
        }
        assert!(!owner_records_the_call(&other));
    }

    #[test]
    fn peer_reentry_root_requires_generated_from_marker_and_uui_segment() {
        use crate::call::uui::{UUI_HEADER_NAME, build_uui_header, set_uui_param};
        use rsipstack::sip::{Header, Param, ToTypedHeader};

        fn request(markers: usize, with_uui: bool, with_x_header: bool) -> Request {
            let mut request = crate::proxy::tests::common::create_test_request(
                rsipstack::sip::Method::Invite,
                "dispatcher",
                None,
                "example.test",
                None,
            );
            if with_uui {
                let mut headers = vec![build_uui_header(
                    "dispatch-call",
                    None,
                    None,
                    None,
                    Some("agent"),
                )];
                set_uui_param(&mut headers, PEER_REENTRY_ROOT_PARAM, "trunk-root");
                request.headers.extend(headers);
            }
            if with_x_header {
                request
                    .headers
                    .push(Header::Other("X-RustPBX-Reentry-Root".into(), "trunk-root".into()));
            }
            for header in request.headers.iter_mut() {
                if let Header::From(from) = header {
                    let mut from = from.typed().unwrap();
                    from.params.extend((0..markers).map(|_| {
                        Param::Other(PEER_REENTRY_FROM_PARAM.into(), None)
                    }));
                    *header = from.into();
                    break;
                }
            }
            request
        }

        assert_eq!(
            extract_peer_reentry_root(&request(1, true, false)).as_deref(),
            Some("trunk-root")
        );
        // No generated marker: never trusted, whatever headers are present.
        assert!(extract_peer_reentry_root(&request(0, true, true)).is_none());
        // Duplicated marker: not a generated From.
        assert!(extract_peer_reentry_root(&request(2, true, false)).is_none());
        // The 0.5.1 header alone (or beside the UUI segment) is not a channel.
        assert!(extract_peer_reentry_root(&request(1, false, true)).is_none());
        let mut both = request(1, false, true);
        both.headers.push(Header::Other(UUI_HEADER_NAME.into(), build_uui_header(
            "x", None, None, None, None,
        ).value().to_string()));
        assert!(extract_peer_reentry_root(&both).is_none());
    }

    #[test]
    fn device_custom_root_linkage_gates_every_dimension() {
        // Default off: a device-chosen string never plants a root.
        assert!(!device_custom_root_linkage_allowed(
            false, false, false, Some("consult"), "business-root"
        ));
        // On: a LAN device (not peer, not trunk) with a known leg= passes.
        assert!(device_custom_root_linkage_allowed(
            true, false, false, Some("consult"), "business-root"
        ));
        assert!(device_custom_root_linkage_allowed(
            true, false, false, Some("transfer"), "business-root"
        ));
        // Peers keep their own unconditional custom channel.
        assert!(!device_custom_root_linkage_allowed(
            true, true, false, Some("consult"), "business-root"
        ));
        // Trunk sources keep the entropy gate (guessable external strings).
        assert!(!device_custom_root_linkage_allowed(
            true, false, true, Some("consult"), "business-root"
        ));
        // No leg= / unknown leg= never passes (root linkage is a CC-leg concept).
        assert!(!device_custom_root_linkage_allowed(
            true, false, false, None, "business-root"
        ));
        assert!(!device_custom_root_linkage_allowed(
            true, false, false, Some("weird"), "business-root"
        ));
        // The reserved `self-dial` marker declares intent only — never a root
        // (restsend cannot echo its wire root on the consult INVITE).
        assert!(!device_custom_root_linkage_allowed(
            true, false, false, Some("consult"), "self-dial"
        ));
        assert!(!device_custom_root_linkage_allowed(
            true, false, false, Some("consult"), "Self-Dial"
        ));
    }

    #[test]
    fn bare_hex_is_normalized() {
        assert_eq!(
            normalize_with("0b9e6c1e1b404e8f9c212f5a8d3e7b61", 32).as_deref(),
            Some("0b9e6c1e1b404e8f9c212f5a8d3e7b61")
        );
        assert_eq!(
            normalize_with("0B9E6C1E1B404E8F9C212F5A8D3E7B61", 32).as_deref(),
            Some("0b9e6c1e1b404e8f9c212f5a8d3e7b61")
        );
    }

    #[test]
    fn dashed_uuid_is_normalized() {
        assert_eq!(
            normalize_with("0b9e6c1e-1b40-4e8f-9c21-2f5a8d3e7b61", 32).as_deref(),
            Some("0b9e6c1e1b404e8f9c212f5a8d3e7b61")
        );
    }

    #[test]
    fn short_id_of_configured_length_is_normalized() {
        assert_eq!(
            normalize_with("0b9e6c1e1b404e8f", 16).as_deref(),
            Some("0b9e6c1e1b404e8f")
        );
        // The same value is rejected when the configured length differs.
        assert_eq!(normalize_with("0b9e6c1e1b404e8f", 32), None);
    }

    #[test]
    fn callid_with_host_is_rejected() {
        // rsipstack default Call-ID format: <uuid>@suffix — longer than a UUID.
        assert_eq!(
            normalize_with("0b9e6c1e-1b40-4e8f-9c21-2f5a8d3e7b61@restsend.com", 32),
            None
        );
    }

    #[test]
    fn overlong_id_is_rejected() {
        assert_eq!(normalize_with("0b9e6c1e1b404e8f9c212f5a8d3e7b61ff", 32), None);
        assert_eq!(normalize_with("bleg-1001-1-0b9e6c1e1b404e8f", 16), None);
    }

    #[test]
    fn short_or_garbage_or_nil_is_rejected() {
        assert_eq!(normalize_with("", 16), None);
        assert_eq!(normalize_with("1001", 16), None);
        assert_eq!(normalize_with("urn:uuid:not-a-uuid", 32), None);
        // Off-by-one lengths and all-zero (nil) values never normalize.
        assert_eq!(normalize_with("0b9e6c1e1b404e8", 16), None);
        assert_eq!(normalize_with("0b9e6c1e1b404e8ff", 16), None);
        assert_eq!(normalize_with("0000000000000000", 16), None);
        assert_eq!(
            normalize_with("00000000-0000-0000-0000-000000000000", 32),
            None
        );
    }

    #[test]
    fn generated_matches_length() {
        let id = generate_with(32);
        assert_eq!(id.len(), 32);
        assert!(is_session_id_like(&id));

        let short = generate_with(16);
        assert_eq!(short.len(), 16);
        assert!(short.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(normalize_with(&short, 16).is_some());
        // Uniform nibbles: no structural constraint (a random char may
        // legitimately be '4' — the point is it is not FIXED at position 12).
        assert!(normalize_with(&short, 32).is_none());
    }

    #[test]
    fn generate_is_uniformly_shaped_across_lengths() {
        for length in [8, 12, 16, 24, 32] {
            let id = generate_with(length);
            assert_eq!(id.len(), length);
            assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
            assert!(normalize_with(&id, length).is_some());
        }
    }

    #[test]
    fn normalize_or_generate_keeps_valid_and_replaces_invalid() {
        assert_eq!(
            normalize_or_generate("0b9e6c1e-1b40-4e8f-9c21-2f5a8d3e7b61"),
            "0b9e6c1e1b404e8f9c212f5a8d3e7b61"
        );
        let generated = normalize_or_generate("session-with-host@pbx.example");
        assert!(generated.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!((LENGTH_MIN..=LENGTH_MAX).contains(&generated.len()));
        assert_ne!(generated, "session-with-host@pbx.example");
    }

    /// Swap the global settings for the duration of `f`, restoring before
    /// returning. Assertions in other tests stay settings-agnostic so brief
    /// interleavings under the parallel test runner stay harmless.
    fn with_settings<T>(
        length: usize,
        header_mode: SessionIdHeaderMode,
        inherit_callid: bool,
        f: impl FnOnce() -> T,
    ) -> T {
        with_source_settings(length, header_mode, inherit_callid, None, f)
    }

    /// [`with_settings`] variant that also installs custom source headers.
    ///
    /// Holds the process-wide settings test lock for the whole swap —
    /// sibling settings-dependent tests would otherwise interleave
    /// (negative assertions cannot tolerate a stale install).
    fn with_source_settings<T>(
        length: usize,
        header_mode: SessionIdHeaderMode,
        inherit_callid: bool,
        source_header: Option<&str>,
        f: impl FnOnce() -> T,
    ) -> T {
        let _serial = super::settings_test_lock();
        let prev = settings();
        init_settings(
            length,
            header_mode,
            inherit_callid,
            source_header.map(str::to_string),
        );
        let out = f();
        init_settings(
            prev.length,
            prev.header_mode,
            prev.inherit_callid,
            prev.source_header,
        );
        out
    }

    #[test]
    fn derive_from_call_id_honours_inherit_switch() {
        // Default settings inherit_callid == true: id-shaped Call-IDs reused.
        assert_eq!(
            derive_from_call_id("0b9e6c1e-1b40-4e8f-9c21-2f5a8d3e7b61"),
            "0b9e6c1e1b404e8f9c212f5a8d3e7b61"
        );
        // Disabled: every originate gets a fresh id, the Call-ID keeps only
        // its wire role.
        with_settings(16, SessionIdHeaderMode::Native, false, || {
            let derived = derive_from_call_id("0b9e6c1e-1b40-4e8f-9c21-2f5a8d3e7b61");
            assert_eq!(derived.len(), 16);
            assert_ne!(derived, "0b9e6c1e1b404e8f9c212f5a8d3e7b61");
        });
    }

    #[test]
    fn wire_header_32_hex_rides_invite_option() {
        let id = "0b9e6c1e1b404e8f9c212f5a8d3e7b61";
        let (session_id, header) = build_wire_header(Some(id));
        assert_eq!(session_id.as_deref(), Some(id));
        assert!(header.is_none());
    }

    #[test]
    fn wire_header_rfc7989_pads_short_ids() {
        let id = "0b9e6c1e1b404e8f";
        let padded = format!("{:0>32}", id);
        with_settings(16, SessionIdHeaderMode::Rfc7989, true, || {
            let (session_id, header) = build_wire_header(Some(id));
            // Rides the regular InviteOption field, zero-padded to 32 hex —
            // rsipstack accepts it without any bypass.
            assert_eq!(session_id.as_deref(), Some(padded.as_str()));
            assert!(header.is_none());
            assert_eq!(
                normalize_with(&padded, 32).as_deref(),
                Some(padded.as_str())
            );
        });
    }

    #[test]
    fn wire_header_native_short_id_bypasses_via_raw_header() {
        // Native mode + a 16-hex id: the id cannot pass rsipstack validation,
        // so it must ride the raw-header channel.
        let id = "0b9e6c1e1b404e8f";
        let (session_id, header) = with_settings(16, SessionIdHeaderMode::Native, true, || {
            build_wire_header(Some(id))
        });
        assert_eq!(session_id, None);
        let Some(Header::SessionId(sid)) = header else {
            panic!("expected a raw Session-ID header");
        };
        assert_eq!(
            sid.value(),
            &format!("{id};remote={}", rsipstack::sip::headers::SessionId::NIL)
        );
        // The raw header round-trips through our own liberal parser.
        assert_eq!(parse_wire_header(sid.value()).as_deref(), Some(id));
    }

    #[test]
    fn wire_header_none_and_garbage_are_noops() {
        assert_eq!(build_wire_header(None), (None, None));
        assert_eq!(build_wire_header(Some("junk@host")), (None, None));
    }

    #[test]
    fn parse_wire_header_handles_params_and_legacy_form() {
        assert_eq!(
            parse_wire_header("0b9e6c1e1b404e8f;remote=00000000000000000000000000000000")
                .as_deref(),
            Some("0b9e6c1e1b404e8f")
        );
        assert_eq!(
            parse_wire_header("0b9e6c1e1b404e8f9c212f5a8d3e7b61;remote=0b9e6c1e1b404e8f")
                .as_deref(),
            Some("0b9e6c1e1b404e8f9c212f5a8d3e7b61")
        );
        assert_eq!(parse_wire_header("0000000000000000;remote=x"), None);
        assert_eq!(parse_wire_header(""), None);
    }

    fn invite(headers: rsipstack::sip::Headers) -> Request {
        Request {
            method: rsipstack::sip::Method::Invite,
            uri: "sip:b@pbx".parse().unwrap(),
            version: rsipstack::sip::Version::V2,
            headers,
            body: Vec::new(),
        }
    }

    #[test]
    fn resolve_prefers_session_id_header() {
        let mut headers = rsipstack::sip::Headers::default();
        headers.push(
            rsipstack::sip::headers::SessionId::from_local("aabbccddeeff00112233445566778899")
                .unwrap()
                .into(),
        );
        assert_eq!(
            resolve_incoming(
                &invite(headers),
                "0b9e6c1e1b404e8f9c212f5a8d3e7b61"
            ),
            "aabbccddeeff00112233445566778899"
        );
    }

    #[test]
    fn resolve_accepts_short_native_session_id_header() {
        let mut headers = rsipstack::sip::Headers::default();
        // Natively stamped short id: rsipstack's local_uuid() would ignore
        // this header; our parser must accept it.
        headers.push(
            rsipstack::sip::headers::SessionId::new("aabbccddeeff0011;remote=00000000000000000000000000000000")
                .into(),
        );
        assert_eq!(
            resolve_incoming(
                &invite(headers),
                "0b9e6c1e1b404e8f9c212f5a8d3e7b61"
            ),
            "aabbccddeeff0011"
        );
    }

    #[test]
    fn resolve_falls_back_to_uuid_like_call_id() {
        assert_eq!(
            resolve_incoming(
                &invite(rsipstack::sip::Headers::default()),
                "0b9e6c1e-1b40-4e8f-9c21-2f5a8d3e7b61"
            ),
            "0b9e6c1e1b404e8f9c212f5a8d3e7b61"
        );
    }

    #[test]
    fn resolve_generates_for_overlong_call_id() {
        let id = resolve_incoming(
            &invite(rsipstack::sip::Headers::default()),
            "0b9e6c1e-1b40-4e8f-9c21-2f5a8d3e7b61@restsend.com",
        );
        // Settings-agnostic: hex-only, non-nil, within the legal length band.
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!((LENGTH_MIN..=LENGTH_MAX).contains(&id.len()));
        assert!(id.bytes().any(|b| b != b'0'));
    }

    fn invite_with_other_header(name: &str, value: &str) -> Request {
        let mut headers = rsipstack::sip::Headers::default();
        headers.push(Header::Other(name.to_string(), value.to_string()));
        invite(headers)
    }

    #[test]
    fn source_header_is_adopted() {
        // Any safe caller-chosen string — no hex/UUID shape requirement.
        let id = "call-2026-00042";
        with_source_settings(32, SessionIdHeaderMode::Native, true, Some("X-Call-Session-Id"), || {
            let resolved = resolve_incoming(
                &invite_with_other_header("X-Call-Session-Id", id),
                "ffffffffffffffffffffffffffffffff",
            );
            assert_eq!(resolved, id);
        });
    }

    #[test]
    fn session_id_header_precedes_source_header() {
        let root = "0b9e6c1e1b404e8f9c212f5a8d3e7b61";
        let mut headers = rsipstack::sip::Headers::default();
        headers.push(
            rsipstack::sip::headers::SessionId::from_local("aabbccddeeff00112233445566778899")
                .unwrap()
                .into(),
        );
        headers.push(Header::Other(
            "X-Call-Session-Id".to_string(),
            root.to_string(),
        ));
        with_source_settings(32, SessionIdHeaderMode::Native, true, Some("X-Call-Session-Id"), || {
            assert_eq!(
                resolve_incoming(&invite(headers), "ffffffffffffffffffffffffffffffff"),
                "aabbccddeeff00112233445566778899",
                "the standard Session-ID header must win over a custom source header"
            );
        });
    }

    #[test]
    fn unusable_source_header_value_falls_back_to_call_id() {
        let overlong = "a".repeat(crate::call::session_id::CUSTOM_ID_MAX + 1);
        for junk in ["", "  ", "path/traversal", "back\\slash", "has space", "a\nb", &overlong] {
            with_source_settings(32, SessionIdHeaderMode::Native, true, Some("X-Call-Session-Id"), || {
                let resolved = resolve_incoming(
                    &invite_with_other_header("X-Call-Session-Id", junk),
                    "0b9e6c1e1b404e8f9c212f5a8d3e7b61",
                );
                assert_eq!(
                    resolved, "0b9e6c1e1b404e8f9c212f5a8d3e7b61",
                    "unusable value {junk:?} must degrade to the next channel"
                );
            });
        }
    }

    #[test]
    fn source_header_value_kept_verbatim() {
        // No normalization: a dashed UUID (and any other safe string) is
        // adopted exactly as the sender wrote it.
        with_source_settings(32, SessionIdHeaderMode::Native, true, Some("X-Call-Session-Id"), || {
            assert_eq!(
                resolve_incoming(
                    &invite_with_other_header(
                        "X-Call-Session-Id",
                        "0b9e6c1e-1b40-4e8f-9c21-2f5a8d3e7b61"
                    ),
                    "ffffffffffffffffffffffffffffffff"
                ),
                "0b9e6c1e-1b40-4e8f-9c21-2f5a8d3e7b61"
            );
        });
    }

    #[test]
    fn source_header_value_ignores_generator_length() {
        // The generator length setting governs GENERATED ids only — a custom
        // value of any length (within the charset bound) is accepted.
        with_source_settings(32, SessionIdHeaderMode::Native, true, Some("X-Call-Session-Id"), || {
            assert_eq!(
                resolve_incoming(
                    &invite_with_other_header("X-Call-Session-Id", "0b9e6c1e1b404e8f"),
                    "ffffffffffffffffffffffffffffffff"
                ),
                "0b9e6c1e1b404e8f"
            );
        });
    }

    #[test]
    fn source_header_name_is_case_insensitive() {
        let id = "call-2026-00042";
        with_source_settings(32, SessionIdHeaderMode::Native, true, Some("x-call-session-id"), || {
            assert_eq!(
                resolve_incoming(
                    &invite_with_other_header("X-CALL-SESSION-ID", id),
                    "ffffffffffffffffffffffffffffffff"
                ),
                id
            );
        });
    }

    #[test]
    fn no_source_headers_configured_ignores_custom_header() {
        // Explicitly default settings (no source headers configured): a
        // planted header must not be adopted. The settings swap doubles as
        // the serialisation guard against settings-mutating sibling tests.
        with_source_settings(32, SessionIdHeaderMode::Native, true, None, || {
            let resolved = resolve_incoming(
                &invite_with_other_header("X-Call-Session-Id", "aabbccddeeff00112233445566778899"),
                "0b9e6c1e1b404e8f9c212f5a8d3e7b61",
            );
            assert_eq!(resolved, "0b9e6c1e1b404e8f9c212f5a8d3e7b61");
        });
    }

    #[test]
    fn only_one_header_value_adopted_per_name() {
        // The config carries ONE header name; a duplicate of that name on the
        // wire adopts the FIRST occurrence (headers keep wire order).
        let id = "call-2026-00042";
        with_source_settings(32, SessionIdHeaderMode::Native, true, Some("X-Call-Session-Id"), || {
            let mut headers = rsipstack::sip::Headers::default();
            headers.push(Header::Other("X-Call-Session-Id".to_string(), id.to_string()));
            headers.push(Header::Other(
                "X-Call-Session-Id".to_string(),
                "second-value".to_string(),
            ));
            assert_eq!(
                resolve_incoming(&invite(headers), "ffffffffffffffffffffffffffffffff"),
                id,
                "the first occurrence of the configured header wins"
            );
        });
    }

    #[test]
    fn callid_inherit_disabled_still_honours_source_header() {
        // Source headers are an explicit channel like the Session-ID header:
        // disabling Call-ID reuse must not disable them.
        with_source_settings(32, SessionIdHeaderMode::Native, false, Some("X-Call-Session-Id"), || {
            assert_eq!(
                resolve_incoming(
                    &invite_with_other_header("X-Call-Session-Id", "call-2026-00042"),
                    "0b9e6c1e1b404e8f9c212f5a8d3e7b61"
                ),
                "call-2026-00042"
            );
        });
    }

    #[test]
    fn all_zero_value_is_just_a_string() {
        // The nil-UUID exclusion is an RFC 7989 semantic for INHERITED hex
        // ids — a custom string id has no reserved values.
        with_source_settings(32, SessionIdHeaderMode::Native, true, Some("X-Call-Session-Id"), || {
            let resolved = resolve_incoming(
                &invite_with_other_header(
                    "X-Call-Session-Id",
                    "00000000-0000-0000-0000-000000000000",
                ),
                "0b9e6c1e1b404e8f9c212f5a8d3e7b61",
            );
            assert_eq!(resolved, "00000000-0000-0000-0000-000000000000");
        });
    }

    #[test]
    fn normalize_custom_bounds() {
        // Accepted: any word-char string, edge whitespace trimmed.
        assert_eq!(normalize_custom("call-2026_00042").as_deref(), Some("call-2026_00042"));
        assert_eq!(normalize_custom("  trimmed  ").as_deref(), Some("trimmed"));
        assert_eq!(normalize_custom("a@b.c").as_deref(), Some("a@b.c"));
        assert_eq!(
            normalize_custom(&"a".repeat(crate::call::session_id::CUSTOM_ID_MAX)).as_deref(),
            Some("a".repeat(crate::call::session_id::CUSTOM_ID_MAX).as_str())
        );
        // Rejected: empty, overlong, or unsafe charset (path separators,
        // whitespace inside, control chars, non-ASCII).
        assert_eq!(normalize_custom(""), None);
        assert_eq!(normalize_custom("   "), None);
        assert_eq!(
            normalize_custom(&"a".repeat(crate::call::session_id::CUSTOM_ID_MAX + 1)),
            None
        );
        assert_eq!(normalize_custom("a/b"), None);
        assert_eq!(normalize_custom("a\\b"), None);
        assert_eq!(normalize_custom("a b"), None);
        assert_eq!(normalize_custom("a\nb"), None);
        assert_eq!(normalize_custom("呼叫-2026"), None);
    }

    #[test]
    fn set_correlation_header_replaces_stale_value() {
        let mut headers = vec![
            Header::Other("X-GSession-ID".to_string(), "stale".to_string()),
            Header::Other("X-GSession-ID".to_string(), "duplicate".to_string()),
        ];
        set_correlation_header(&mut headers, "X-GSession-ID", "708fed201de7cbb");
        let values: Vec<_> = headers
            .iter()
            .filter(|header| header.name().eq_ignore_ascii_case("X-GSession-ID"))
            .map(|header| header.value().to_string())
            .collect();
        assert_eq!(values, vec!["708fed201de7cbb"]);
    }

    #[test]
    fn set_correlation_header_keeps_single_equal_value() {
        let mut headers = vec![Header::Other(
            "X-GSession-ID".to_string(),
            "708fed201de7cbb".to_string(),
        )];
        set_correlation_header(&mut headers, "X-GSession-ID", "708fed201de7cbb");
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].value(), "708fed201de7cbb");
    }

    #[test]
    fn set_correlation_header_preserves_unrelated_headers() {
        let mut headers = vec![
            Header::Other("X-Other-Correlation".to_string(), "keep-me".to_string()),
            Header::Other("X-GSession-ID".to_string(), "stale".to_string()),
            Header::Other("X-Trace-Id".to_string(), "trace-1".to_string()),
        ];
        set_correlation_header(&mut headers, "X-GSession-ID", "root-1");
        assert!(headers.iter().any(|header| {
            header.name().eq_ignore_ascii_case("X-Other-Correlation")
                && header.value() == "keep-me"
        }));
        assert!(headers.iter().any(|header| {
            header.name().eq_ignore_ascii_case("X-Trace-Id") && header.value() == "trace-1"
        }));
        assert_eq!(
            headers
                .iter()
                .filter(|header| header.name().eq_ignore_ascii_case("X-GSession-ID"))
                .count(),
            1
        );
    }

    #[test]
    fn set_correlation_header_never_overwrites_a_typed_header() {
        let mut headers = vec![Header::Other("X-GSession-ID".to_string(), "root".to_string())];
        // A standard `User-to-User` header must not be replaced even when the
        // configured correlation name collides with it.
        headers.push(crate::call::uui::build_uui_header("root", None, None, None, None));
        let before = headers
            .iter()
            .filter(|header| header.name().eq_ignore_ascii_case("User-to-User"))
            .count();
        set_correlation_header(&mut headers, "User-to-User", "root");
        let after = headers
            .iter()
            .filter(|header| header.name().eq_ignore_ascii_case("User-to-User"))
            .count();
        assert_eq!(before, after);
        assert_eq!(after, 1);
    }

    #[test]
    fn dispatch_user_data_header_roundtrips_and_caps() {
        let mut data = serde_json::Map::new();
        data.insert("kz_GVPID".into(), serde_json::json!("s_1700000634"));
        data.insert("kz_connid".into(), serde_json::json!("conn-1"));
        let headers = dispatch_user_data_reason_headers(&data);
        assert_eq!(headers.len(), 1, "a small snapshot is a single header");
        // RFC 3326 Reason header with our protocol token (no custom X-*).
        let rsipstack::sip::Header::Reason(reason) = &headers[0] else {
            panic!("dispatch carry must be a Reason header");
        };
        assert!(reason
            .value()
            .starts_with(DISPATCH_USER_DATA_REASON_PROTOCOL));
        // No `part` parameter on the single-header form: pre-chunking
        // receivers keep reading it unchanged (mixed-version safety).
        assert!(!reason.value().contains("part="));
        let carried = carried_dispatch_user_data(&rsipstack::sip::Headers::from(
            headers.clone(),
        ))
        .expect("roundtrip");
        assert_eq!(&carried, &data);

        // Empty object: nothing to carry.
        assert!(dispatch_user_data_reason_headers(&serde_json::Map::new()).is_empty());

        // Over the carry cap: not carried (the metric counts it).
        let mut huge = serde_json::Map::new();
        huge.insert(
            "blob".into(),
            serde_json::json!("x".repeat(DISPATCH_USER_DATA_MAX_BYTES)),
        );
        assert!(dispatch_user_data_reason_headers(&huge).is_empty());
        assert!(
            carried_dispatch_user_data(&rsipstack::sip::Headers::from(vec![])).is_none(),
            "no carry header = no user data"
        );
    }

    /// A snapshot between the old 3.5 KB cap and the new one is split across
    /// `part=N/total` Reason headers and reassembled in order.
    #[test]
    fn oversize_dispatch_user_data_carries_in_chunks() {
        let mut data = serde_json::Map::new();
        data.insert(
            "blob".into(),
            serde_json::json!("x".repeat(12_000)),
        );
        let headers = dispatch_user_data_reason_headers(&data);
        assert!(
            headers.len() > 1,
            "a 12 KB snapshot must not fit one chunk header"
        );
        for (position, header) in headers.iter().enumerate() {
            let rsipstack::sip::Header::Reason(reason) = header else {
                panic!("chunks are Reason headers");
            };
            let expected = format!("part={}/{}", position + 1, headers.len());
            assert!(
                reason.value().contains(&expected),
                "chunk {} carries its position: {}",
                position + 1,
                reason.value()
            );
        }
        let carried = carried_dispatch_user_data(&rsipstack::sip::Headers::from(headers))
            .expect("chunked roundtrip");
        assert_eq!(&carried, &data);
    }

    /// A dropped chunk leaves the reassembly incomplete: the receiver refuses
    /// the whole snapshot rather than installing a truncated one.
    #[test]
    fn an_incomplete_chunk_set_is_refused() {
        let mut data = serde_json::Map::new();
        data.insert("blob".into(), serde_json::json!("y".repeat(8_000)));
        let headers = dispatch_user_data_reason_headers(&data);
        assert!(headers.len() > 2);
        // Drop the middle chunk.
        let mut broken: Vec<rsipstack::sip::Header> = headers.clone();
        broken.remove(1);
        assert!(carried_dispatch_user_data(&rsipstack::sip::Headers::from(broken)).is_none());
        // Duplicate the first chunk (wrong count and duplicated position).
        let duplicated: Vec<rsipstack::sip::Header> = vec![
            headers[0].clone(),
            headers[0].clone(),
            headers[headers.len() - 1].clone(),
        ];
        assert!(
            carried_dispatch_user_data(&rsipstack::sip::Headers::from(duplicated)).is_none(),
            "duplicated chunks are not a reassembly"
        );
    }
}
