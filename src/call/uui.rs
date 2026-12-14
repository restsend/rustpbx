//! RFC 7433 SIP User-to-User (UUI) header handling for call-center session
//! correlation.
//!
//! Line format used by rustpbx (CC addon):
//!
//! ```text
//! User-to-User: <session_id>;encoding=hex;purpose=call-center;queue=<id>;qn=<urlencoded-name>;skill=<group>;leg=<role>
//! ```
//!
//! - `session_id` — the root session identifier (first INVITE Call-ID of the
//!   call, or a generated root id for originates). Constant across all child
//!   legs (queue dispatch, REFER transfers, consultations).
//! - `purpose=call-center` — the RFC 7433 registered purpose for call-center
//!   data. Headers without this purpose are ignored by the CC integration.
//! - `queue` / `qn` / `skill` — optional CC context (queue canonical key,
//!   human-readable queue name, skill-group id).
//! - `leg` — optional declared dial intent of this leg (`agent` for
//!   queue/skill-group dispatch, `consult` for attended-transfer consult,
//!   `transfer` for REFER transfer targets). A downstream cluster node that
//!   terminates the INVITE as its own session uses it to tell a child leg of
//!   an existing logical call apart from a new call. Only trusted from
//!   cluster peers; old peers ignore the unknown param.
//!
//! Plain P2P calls do not inject this header. Besides CC dispatch, originate
//! and transfer paths, opt-in RFC7989 padding uses it to retain a short root
//! id's original length without changing the Session-ID wire format.

use rsipstack::sip::Header;

pub const UUI_HEADER_NAME: &str = "User-to-User";
pub const UUI_PURPOSE: &str = "call-center";

/// Parsed CC UUI information.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CcUui {
    /// Root session id — correlates every leg of one logical call.
    pub session_id: String,
    /// Queue canonical key (machine identifier).
    pub queue_id: Option<String>,
    /// Human-readable queue name (URL-decoded).
    pub queue_name: Option<String>,
    /// Skill-group id.
    pub skill_group: Option<String>,
    /// Declared dial intent of this leg (see the module docs). Whitespace
    /// values are dropped; unknown roles are kept as-is — the consuming node
    /// decides what to do with them.
    pub leg: Option<String>,
    /// Customer number attached by the consulting agent's client
    /// (`caller=<digits>`) — rides the consult relay onto dispatched agent
    /// legs so the consulted side can render the customer, not the
    /// consulting extension.
    pub caller: Option<String>,
    /// Verified business parent of a device-dialed consultation
    /// (`consult-parent=<session id>`). Stamped only toward another
    /// configured PBX (home-proxy routing); see
    /// `call::session_id::extract_peer_consultation_ids`.
    pub consult_parent: Option<String>,
    /// Originator's consultation ID (`consult-session=<session id>`).
    pub consult_session: Option<String>,
}

/// Leg roles the `leg=` UUI parameter may carry. Each maps to a dial intent
/// the owner session declares on the outgoing INVITE.
pub const LEG_ROLES: [&str; 3] = ["agent", "consult", "transfer"];

/// True when `role` is a known `leg=` UUI parameter value.
pub fn is_known_leg_role(role: &str) -> bool {
    LEG_ROLES.contains(&role)
}

/// Parse a `User-to-User` header value into [`CcUui`].
///
/// Returns `None` when the header is not a CC UUI (missing
/// `purpose=call-center`) or the UUI data is empty.
pub fn parse_uui(value: &str) -> Option<CcUui> {
    let mut parts = value.split(';');
    let data = parts.next().unwrap_or_default().trim();
    if data.is_empty() {
        return None;
    }

    let mut is_call_center = false;
    let mut queue_id = None;
    let mut queue_name = None;
    let mut skill_group = None;
    let mut leg = None;
    let mut caller = None;
    let mut consult_parent = None;
    let mut consult_session = None;
    for param in parts {
        let param = param.trim();
        let (k, v) = match param.split_once('=') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), v.trim()),
            None => (param.to_ascii_lowercase(), ""),
        };
        match k.as_str() {
            "purpose" => is_call_center = v.eq_ignore_ascii_case(UUI_PURPOSE),
            "queue" => queue_id = Some(v.to_string()),
            "qn" => {
                queue_name = Some(
                    urlencoding::decode(v)
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| v.to_string()),
                )
            }
            "skill" => skill_group = Some(v.to_string()),
            "leg" if !v.is_empty() => leg = Some(v.to_string()),
            "caller" if !v.is_empty() => caller = Some(v.to_string()),
            "consult-parent" if !v.is_empty() => {
                consult_parent = Some(
                    urlencoding::decode(v)
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| v.to_string()),
                )
            }
            "consult-session" if !v.is_empty() => {
                consult_session = Some(
                    urlencoding::decode(v)
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| v.to_string()),
                )
            }
            _ => {}
        }
    }

    if !is_call_center {
        return None;
    }
    Some(CcUui {
        session_id: data.to_string(),
        queue_id,
        queue_name,
        skill_group,
        leg,
        caller,
        consult_parent,
        consult_session,
    })
}

/// Extract the first CC UUI (`purpose=call-center`) from a header list.
pub fn extract_cc_uui(headers: &rsipstack::sip::Headers) -> Option<CcUui> {
    headers.iter().find_map(|h| {
        if !h.name().eq_ignore_ascii_case(UUI_HEADER_NAME) {
            return None;
        }
        parse_uui(&h.value())
    })
}

/// [`extract_cc_uui`] over a raw header slice (the queue-enrich context
/// carries the caller dialog's initial INVITE headers as a slice).
pub fn extract_cc_uui_from_slice(headers: &[Header]) -> Option<CcUui> {
    headers.iter().find_map(|h| {
        if !h.name().eq_ignore_ascii_case(UUI_HEADER_NAME) {
            return None;
        }
        parse_uui(h.value())
    })
}

/// Consult-dispatch relay: merge the caller dialog's consult params onto a
/// dispatched agent-leg UUI value.
///
/// When an agent's consult INVITE (`leg=consult;caller=<customer>`) targets
/// an IVR/queue, the queue dispatches a NEW agent leg whose UUI is built by
/// the enricher (queue/skill context only) — the consult marker and the
/// customer number would be lost at the re-leg, and the consulted agent
/// could not render「求助通话」with the customer. Only these two params
/// relay (queue/skill/ivr/t/acw stay enricher-authoritative); ordinary
/// customer dispatches carry no consult UUI and are byte-for-byte unchanged.
///
/// Metadata (`encoding=` / `purpose=`) is re-appended at the tail; any
/// pre-existing `leg=` / `caller=` param on the base is replaced by the
/// relayed one (the enricher never emits them today — the filter is
/// belt-and-braces against future emitters).
pub fn merge_consult_relay(
    base: Option<String>,
    leg: Option<&str>,
    caller: Option<&str>,
) -> Option<String> {
    let is_meta = |p: &str| {
        let p = p.trim();
        p.starts_with("encoding=")
            || p.starts_with("purpose=")
            || p.starts_with("leg=")
            || p.starts_with("caller=")
    };
    let mut parts: Vec<String> = match base {
        Some(uui) if !uui.is_empty() => uui
            .split(';')
            .filter(|p| !is_meta(p))
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    if let Some(leg) = leg.map(str::trim).filter(|l| !l.is_empty()) {
        parts.push(format!("leg={leg}"));
    }
    if let Some(caller) = caller.map(str::trim).filter(|c| !c.is_empty()) {
        parts.push(format!("caller={caller}"));
    }
    if parts.is_empty() {
        return None;
    }
    parts.push("encoding=ascii".into());
    parts.push("purpose=isdn-uui".into());
    Some(parts.join(";"))
}

/// Device-declared dial intent for a SELF-dialed leg (restsend-call tags its
/// consult / Replaces transfer-target INVITEs) arrives on the SAME RFC 7433
/// `User-to-User` header as the cluster dispatch marker, with a fixed
/// NON-UUID data constant (`self-dial` — restsend cannot echo its wire
/// Call-ID at header-build time, and a UUID-shaped device id must NOT be
/// trusted as a correlation root):
///
/// ```text
/// User-to-User: self-dial;encoding=ascii;purpose=call-center;leg=consult
/// ```
///
/// (`X-*` headers are not allowed on the wire.) Trust is split by source in
/// the session constructor:
///
/// - from a **cluster peer** → `meta.child_leg_role` — a child leg of a
///   call dispatched by another node (lifecycle suppression + `leg_role`
///   stamping on RWI events);
/// - from anyone else (the agent's own device) → `meta.dial_leg_role` — a
///   stats marker: persisted into `cc_calls.leg_role` by the CC hook, and
///   the agent's today metrics exclude these legs (a consult/transfer leg
///   belongs to an existing logical call, not a new business call). It
///   never shapes the call lifecycle.
pub const LEG_ROLE_CONSULT: &str = "consult";
pub const LEG_ROLE_TRANSFER: &str = "transfer";

/// Build a `User-to-User` header value for the CC purpose.
pub fn build_uui_value(
    session_id: &str,
    queue_id: Option<&str>,
    queue_name: Option<&str>,
    skill_group: Option<&str>,
    leg: Option<&str>,
) -> String {
    let mut value = format!("{};encoding=hex;purpose={}", session_id, UUI_PURPOSE);
    if let Some(q) = queue_id.filter(|s| !s.is_empty()) {
        value.push_str(";queue=");
        value.push_str(q);
    }
    if let Some(qn) = queue_name.filter(|s| !s.is_empty()) {
        value.push_str(";qn=");
        value.push_str(&urlencoding::encode(qn));
    }
    if let Some(s) = skill_group.filter(|s| !s.is_empty()) {
        value.push_str(";skill=");
        value.push_str(s);
    }
    if let Some(role) = leg.filter(|s| !s.is_empty()) {
        value.push_str(";leg=");
        value.push_str(role);
    }
    value
}

/// Build the `User-to-User` SIP header.
pub fn build_uui_header(
    session_id: &str,
    queue_id: Option<&str>,
    queue_name: Option<&str>,
    skill_group: Option<&str>,
    leg: Option<&str>,
) -> Header {
    Header::Other(
        UUI_HEADER_NAME.to_string(),
        build_uui_value(session_id, queue_id, queue_name, skill_group, leg),
    )
}

/// Append URL-encoded parameters to a UUI header value (`k=v;k2=v2`).
pub fn append_uui_params(value: &str, params: &[(&str, &str)]) -> String {
    let mut out = value.to_string();
    for (key, value) in params {
        out.push(';');
        out.push_str(key);
        out.push('=');
        out.push_str(&urlencoding::encode(value));
    }
    out
}

/// Read one parameter from a (possibly non-CC) UUI header value such as
/// `consult-state=talk;k=v`. Values are URL-decoded like `qn`.
pub fn uui_param(value: &str, key: &str) -> Option<String> {
    value.split(';').skip(1).find_map(|param| {
        let (k, v) = param.trim().split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case(key)
            .then(|| {
                urlencoding::decode(v.trim())
                    .map(|s| s.into_owned())
                    .unwrap_or_else(|_| v.trim().to_string())
            })
    })
}

/// Whether any UUI header carries one of the named parameters.
pub fn uui_param_present(headers: &[Header], keys: &[&str]) -> bool {
    headers
        .iter()
        .filter(|h| h.name().eq_ignore_ascii_case(UUI_HEADER_NAME))
        .any(|h| keys.iter().any(|k| uui_param(&h.value(), k).is_some()))
}

/// Read one parameter from the first `User-to-User` header carrying it.
/// Generalization of [`uui_param_present`] for consumers that need the value
/// (e.g. the hold-music selection, `hold-music=`). Accepts any header
/// iterator — a slice's `iter()` or `rsipstack::sip::Headers::iter()` — so
/// hot paths need not clone the header list.
pub fn uui_param_from_headers<'a>(
    headers: impl IntoIterator<Item = &'a Header>,
    key: &str,
) -> Option<String> {
    headers.into_iter().find_map(|h| {
        h.name()
            .eq_ignore_ascii_case(UUI_HEADER_NAME)
            .then(|| uui_param(&h.value(), key))
            .flatten()
    })
}

/// Drop the named parameters from every UUI header carrying them (in place).
pub fn remove_uui_params(headers: &mut Vec<Header>, keys: &[&str]) {
    for header in headers.iter_mut() {
        if !header.name().eq_ignore_ascii_case(UUI_HEADER_NAME) {
            continue;
        }
        let value = header.value().to_string();
        let parts: Vec<&str> = value.split(';').collect();
        let kept: Vec<&str> = parts
            .iter()
            .filter(|p| {
                let key = p.split('=').next().unwrap_or(p).trim();
                !keys.iter().any(|k| key.eq_ignore_ascii_case(k))
            })
            .copied()
            .collect();
        if kept.len() != parts.len() {
            *header = Header::Other(UUI_HEADER_NAME.to_string(), kept.join(";"));
        }
    }
}

/// Set (replace or append) one URL-encoded parameter on the existing CC UUI
/// header. A request without a CC UUI header is left untouched.
pub fn set_uui_param(headers: &mut Vec<Header>, key: &str, value: &str) {
    let existing = headers.iter().position(|h| {
        h.name().eq_ignore_ascii_case(UUI_HEADER_NAME) && parse_uui(&h.value()).is_some()
    });
    let Some(pos) = existing else {
        return;
    };
    let current = headers[pos].value().to_string();
    let kept: Vec<&str> = current
        .split(';')
        .filter(|p| {
            let k = p.split('=').next().unwrap_or(p).trim();
            !k.eq_ignore_ascii_case(key)
        })
        .collect();
    headers[pos] = Header::Other(
        UUI_HEADER_NAME.to_string(),
        format!(
            "{};{}={}",
            kept.join(";"),
            key,
            urlencoding::encode(value)
        ),
    );
}

/// Stamp the additive consultation identity onto the CC UUI header
/// (`consult-parent=` / `consult-session=` data segments, URL-encoded like
/// `qn`). Merges into an existing CC UUI header, replacing any previous
/// consult params; a request without a CC UUI header is left untouched —
/// the consult chain then correlates through the Session-ID header alone,
/// and inventing a UUI header here would fork the root-adoption channel.
pub fn set_uui_consult_params(headers: &mut Vec<Header>, parent: &str, child: &str) {
    let existing = headers.iter().position(|h| {
        h.name().eq_ignore_ascii_case(UUI_HEADER_NAME) && parse_uui(&h.value()).is_some()
    });
    let Some(pos) = existing else {
        return;
    };
    let encode = |v: &str| urlencoding::encode(v).into_owned();
    let params = format!(
        ";consult-parent={};consult-session={}",
        encode(parent),
        encode(child)
    );
    let stripped = headers[pos]
        .value()
        .split(';')
        .filter(|p| {
            let key = p.split('=').next().unwrap_or(p).trim().to_ascii_lowercase();
            key != "consult-parent" && key != "consult-session"
        })
        .collect::<Vec<_>>()
        .join(";");
    headers[pos] = Header::Other(UUI_HEADER_NAME.to_string(), format!("{stripped}{params}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_roundtrip_full() {
        let value = build_uui_value(
            "abc123",
            Some("sales"),
            Some("Sales Hotline"),
            Some("sg-1"),
            None,
        );
        let uui = parse_uui(&value).expect("must parse");
        assert_eq!(uui.session_id, "abc123");
        assert_eq!(uui.queue_id.as_deref(), Some("sales"));
        assert_eq!(uui.queue_name.as_deref(), Some("Sales Hotline"));
        assert_eq!(uui.skill_group.as_deref(), Some("sg-1"));
        assert!(uui.leg.is_none());
    }

    /// The consultation identity merges into the existing CC UUI header
    /// (params replaced, never duplicated) and leaves a request without a
    /// CC UUI header untouched — the root-adoption channel is never forked.
    #[test]
    fn consult_params_merge_into_existing_cc_uui_only() {
        let mut headers = vec![
            Header::Other("Max-Forwards".into(), "70".into()),
            build_uui_header("root-1", Some("sales"), None, None, Some("agent")),
        ];
        set_uui_consult_params(&mut headers, "parent-1", "child-1");
        let uui = extract_cc_uui_from_slice(&headers).expect("CC UUI survives");
        assert_eq!(uui.session_id, "root-1");
        assert_eq!(uui.queue_id.as_deref(), Some("sales"));
        assert_eq!(uui.leg.as_deref(), Some("agent"));
        assert_eq!(uui.consult_parent.as_deref(), Some("parent-1"));
        assert_eq!(uui.consult_session.as_deref(), Some("child-1"));
        assert_eq!(
            headers.iter().filter(|h| h.name().eq_ignore_ascii_case(UUI_HEADER_NAME)).count(),
            1,
            "never a second UUI header"
        );
        // Re-stamping replaces instead of appending.
        set_uui_consult_params(&mut headers, "parent-2", "child-2");
        let uui = extract_cc_uui_from_slice(&headers).unwrap();
        assert_eq!(uui.consult_parent.as_deref(), Some("parent-2"));
        assert_eq!(uui.consult_session.as_deref(), Some("child-2"));

        let mut bare = vec![Header::Other("Max-Forwards".into(), "70".into())];
        set_uui_consult_params(&mut bare, "parent-1", "child-1");
        assert!(bare.iter().all(|h| !h.name().eq_ignore_ascii_case(UUI_HEADER_NAME)));
    }

    #[test]
    fn parse_minimal() {
        let uui = parse_uui("deadbeef;encoding=hex;purpose=call-center").unwrap();
        assert_eq!(uui.session_id, "deadbeef");
        assert!(uui.queue_id.is_none());
        assert!(uui.queue_name.is_none());
        assert!(uui.leg.is_none());
    }

    #[test]
    fn leg_param_roundtrip() {
        for role in LEG_ROLES {
            assert!(is_known_leg_role(role));
            let value = build_uui_value("root-1", None, None, None, Some(role));
            let uui = parse_uui(&value).expect("must parse");
            assert_eq!(uui.leg.as_deref(), Some(role), "role={role}");
            assert_eq!(uui.session_id, "root-1");
        }
    }

    #[test]
    fn leg_param_empty_is_dropped() {
        let value = build_uui_value("root-1", None, None, None, Some(""));
        let uui = parse_uui(&value).unwrap();
        assert!(uui.leg.is_none());
    }

    /// `parse_uui` keeps unknown roles (a newer node may introduce one); the
    /// consuming node applies its own whitelist.
    #[test]
    fn leg_param_unknown_role_is_kept() {
        let uui = parse_uui("root-1;encoding=hex;purpose=call-center;leg=whatever").unwrap();
        assert_eq!(uui.leg.as_deref(), Some("whatever"));
        assert!(!is_known_leg_role("whatever"));
    }

    /// Consult relay params (`caller=` / restsend consult INVITE 形态）：
    /// restsend-call 的 consult INVITE UUI（`self-dial;encoding=ascii;
    /// purpose=call-center;leg=consult;caller=<客户号码>`）解析出 leg 与
    /// caller；无 caller（旧 A 端）回落 None；非 call-center UUI 拒绝。
    #[test]
    fn parse_consult_relay_params() {
        let uui = parse_uui(
            "self-dial;encoding=ascii;purpose=call-center;leg=consult;caller=13800008000",
        )
        .expect("restsend consult UUI must parse");
        assert_eq!(uui.leg.as_deref(), Some("consult"));
        assert_eq!(uui.caller.as_deref(), Some("13800008000"));
        // 旧 A 端：无 caller 键。
        let uui = parse_uui("self-dial;encoding=ascii;purpose=call-center;leg=consult").unwrap();
        assert_eq!(uui.caller, None);
        // 空 caller 值视为缺失。
        let uui = parse_uui("self-dial;encoding=ascii;purpose=call-center;caller=").unwrap();
        assert_eq!(uui.caller, None);
        // enricher 自产的 isdn-uui UUI 不被 extract_cc_uui 采纳（caller/leg
        // 透传源只认 call-center）。
        assert!(
            extract_cc_uui_from_slice(&[Header::Other(
                UUI_HEADER_NAME.into(),
                "q=sales;sg=sg1;leg=consult;caller=10086;encoding=ascii;purpose=isdn-uui".into()
            )])
            .is_none()
        );
    }

    /// 派发腿 UUI 合并：relay 参数追加到 enricher 上下文之后，metadata
    /// 保持尾部；无 relay 时逐字节不变；base 缺失时产最小 relay UUI。
    #[test]
    fn merge_consult_relay_matrix() {
        // enricher 上下文 + relay。
        let merged = merge_consult_relay(
            Some("q=sales;sg=sg1;t=inbound;encoding=ascii;purpose=isdn-uui".into()),
            Some("consult"),
            Some("13800008000"),
        )
        .unwrap();
        assert_eq!(
            merged,
            "q=sales;sg=sg1;t=inbound;leg=consult;caller=13800008000;encoding=ascii;purpose=isdn-uui"
        );
        // 仅 caller（无 consult 标记的极端形态）也透传。
        let merged = merge_consult_relay(
            Some("q=sales;encoding=ascii;purpose=isdn-uui".into()),
            None,
            Some("10086"),
        )
        .unwrap();
        assert_eq!(
            merged,
            "q=sales;caller=10086;encoding=ascii;purpose=isdn-uui"
        );
        // base 已有 leg=（假想的未来 emitters）→ relay 替换不重复。
        let merged = merge_consult_relay(
            Some("q=sales;leg=agent;encoding=ascii;purpose=isdn-uui".into()),
            Some("consult"),
            None,
        )
        .unwrap();
        assert_eq!(
            merged,
            "q=sales;leg=consult;encoding=ascii;purpose=isdn-uui"
        );
        // base 缺失 + relay → 最小 UUI。
        let merged =
            merge_consult_relay(None, Some("consult"), Some("10086")).unwrap();
        assert_eq!(
            merged,
            "leg=consult;caller=10086;encoding=ascii;purpose=isdn-uui"
        );
        // 无 relay → base 逐字节不变。
        let base = "q=sales;sg=sg1;encoding=ascii;purpose=isdn-uui".to_string();
        assert_eq!(
            merge_consult_relay(Some(base.clone()), None, None).as_deref(),
            Some(base.as_str())
        );
        // 空 caller 值不透传。
        assert_eq!(
            merge_consult_relay(Some(base.clone()), Some("consult"), Some(""))
                .as_deref(),
            Some("q=sales;sg=sg1;leg=consult;encoding=ascii;purpose=isdn-uui")
        );
    }

    #[test]
    fn known_leg_roles_whitelist() {
        assert!(is_known_leg_role("agent"));
        assert!(is_known_leg_role("consult"));
        assert!(is_known_leg_role("transfer"));
        assert!(!is_known_leg_role(""));
        assert!(!is_known_leg_role("Agent"));
    }

    #[test]
    fn rejects_non_cc_purpose() {
        assert!(parse_uui("deadbeef;encoding=hex").is_none());
        assert!(parse_uui("deadbeef;encoding=hex;purpose=foo").is_none());
    }

    #[test]
    fn rejects_empty_data() {
        assert!(parse_uui(";encoding=hex;purpose=call-center").is_none());
        assert!(parse_uui("").is_none());
    }

    #[test]
    fn queue_name_url_decoded() {
        let value = build_uui_value("s1", None, Some("支持中心 中文"), None, None);
        let uui = parse_uui(&value).unwrap();
        assert_eq!(uui.queue_name.as_deref(), Some("支持中心 中文"));
    }

    #[test]
    fn extract_from_headers() {
        let mut headers = rsipstack::sip::Headers::default();
        headers.push(Header::Other("X-Ignored".into(), "1".into()));
        headers.push(Header::Other(
            UUI_HEADER_NAME.into(),
            build_uui_value("sid-1", Some("q1"), None, None, None),
        ));
        let uui = extract_cc_uui(&headers).expect("must find");
        assert_eq!(uui.session_id, "sid-1");
        assert_eq!(uui.queue_id.as_deref(), Some("q1"));
    }

    #[test]
    fn extract_missing_returns_none() {
        let mut headers = rsipstack::sip::Headers::default();
        headers.push(Header::Other("X-Other".into(), "v".into()));
        assert!(extract_cc_uui(&headers).is_none());
    }

    /// Device-declared dial intent (restsend-call consult / Replaces
    /// transfer INVITEs) rides the SAME UUI `leg=` parameter as the cluster
    /// dispatch marker; the session constructor splits by source (peer →
    /// child_leg_role, device → dial_leg_role).
    #[test]
    fn dial_leg_role_from_uui_marker() {
        let consult =
            parse_uui(&build_uui_value("self-call-id", None, None, None, Some("consult")))
                .unwrap();
        assert_eq!(consult.leg.as_deref(), Some("consult"));
        let transfer =
            parse_uui(&build_uui_value("self-call-id", None, None, None, Some("transfer")))
                .unwrap();
        assert_eq!(transfer.leg.as_deref(), Some("transfer"));
    }

    #[test]
    fn extract_skips_non_cc_uui_headers() {
        // An INVITE may carry several User-to-User headers; only the
        // purpose=call-center one belongs to the CC correlation.
        let mut headers = rsipstack::sip::Headers::default();
        headers.push(Header::Other(
            UUI_HEADER_NAME.into(),
            "otherdata;encoding=hex;purpose=foo".into(),
        ));
        headers.push(Header::Other(
            UUI_HEADER_NAME.into(),
            build_uui_value("root-1", None, None, None, None),
        ));
        let uui = extract_cc_uui(&headers).expect("must find the CC header");
        assert_eq!(uui.session_id, "root-1");
    }

    #[test]
    fn header_name_match_is_case_insensitive() {
        let mut headers = rsipstack::sip::Headers::default();
        headers.push(Header::Other(
            "user-to-user".into(),
            build_uui_value("root-2", None, None, None, None),
        ));
        let uui = extract_cc_uui(&headers).expect("lowercase header name must match");
        assert_eq!(uui.session_id, "root-2");
    }

    /// The inbound REFER transfer path stamps the target INVITE with exactly
    /// `build_uui_header(root, None, None, None, Some("transfer"))`; the
    /// inbound UAS leg must recover the root session id AND the leg role.
    #[test]
    fn transfer_target_uui_header_roundtrip() {
        let header = build_uui_header("root-transfer-1", None, None, None, Some("transfer"));
        let mut headers = rsipstack::sip::Headers::default();
        headers.push(rsipstack::sip::Header::MaxForwards("70".into()));
        headers.push(header);
        let uui = extract_cc_uui(&headers).expect("transfer UUI must be extracted");
        assert_eq!(uui.session_id, "root-transfer-1");
        assert_eq!(uui.leg.as_deref(), Some("transfer"));
        assert!(uui.queue_id.is_none());
        assert!(uui.queue_name.is_none());
        assert!(uui.skill_group.is_none());
    }
}
