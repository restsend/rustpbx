//! End-to-end regression test for the `siprouted` (local gateway) -> `rustpbx`
//! -> public carrier topology with a single global `external_ip` and no `[[network_profile]]`:
//!
//! - `external_ip = "198.51.100.44"`
//! - `[proxy]` `addr = "0.0.0.0"`, `trusted_proxies = ["<siprouted_ip>"]`,
//!   `media_proxy = "all"`, `enable_latching = true`
//! - No `[[network_profile]]` entries, top-level `contact_lan_use_bind = true`
//!
//! Verifies BOTH legs:
//! - A-leg (caller <-> siprouted <-> rustpbx):
//!   - SDP `c=IN IP4` in 183 / 200 OK is `external_ip` (`198.51.100.44`), never
//!     a private/loopback IP (regression guard for `a034b8bd` / `a7f439da`).
//!   - `Contact` in 183 / 200 OK uses rustpbx's local interface IP toward
//!     `siprouted` (`127.0.0.1:<pbx_port>`) so in-dialog ACK/BYE traverse the
//!     private link.
//!   - `Record-Route` added by `siprouted` is preserved verbatim in 183 / 200 OK
//!     and honored as `Route` headers on rustpbx-originated in-dialog BYE, while
//!     the caller's original public `Contact` is left untouched (trusted proxy).
//! - B-leg (rustpbx <-> public carrier):
//!   - SDP `c=IN IP4` in outbound INVITE is `external_ip` (`198.51.100.44`).
//!   - `Contact` in outbound INVITE is `198.51.100.44:<pbx_port>` (public leg).
//!   - A-leg `Record-Route` from `siprouted` does NOT leak into B-leg INVITE.

use crate::common::test_helpers;
use crate::common::wait::wait_for_value;
use anyhow::{Result, anyhow};
use rustpbx::config::{Config, MediaProxyMode, ProxyConfig};
use rustpbx::proxy::routing::{
    DestConfig, RouteAction, RouteRule, TrunkConfig, TrunkDirection,
};
use rustpbx::proxy::sip_contact::pick_local_interface_ip;
use rustpbx::proxy::{
    acl::AclModule, auth::AuthModule, call::CallModule, locator::MemoryLocator,
    registrar::RegistrarModule, server::SipServerBuilder, user::MemoryUserBackend,
};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const EXTERNAL_IP: &str = "198.51.100.44";
const CALLER_PUBLIC_IP: &str = "203.0.113.55";
const CALLER_PUBLIC_PORT: u16 = 5070;

/// First value of header `name` (case-insensitive) in a raw SIP message.
fn header(msg: &str, name: &str) -> String {
    msg.lines()
        .find_map(|line| {
            let (n, v) = line.split_once(':')?;
            n.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_string())
        })
        .unwrap_or_default()
}

/// All values of header `name` (case-insensitive), splitting comma-separated
/// entries where present (e.g. `Record-Route` or `Route`).
fn header_values(msg: &str, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in msg.lines() {
        if let Some((n, v)) = line.split_once(':') {
            if n.trim().eq_ignore_ascii_case(name) {
                for part in v.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_string());
                    }
                }
            }
        }
    }
    out
}

/// Extract the IPv4 address from SDP `c=IN IP4 <ip>`.
fn sdp_connection_ip(msg: &str) -> Option<String> {
    let (_, body) = msg.split_once("\r\n\r\n")?;
    body.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("c=IN IP4 ")?;
        Some(rest.trim().to_string())
    })
}

/// URI inside the first `<...>` of a header value.
fn angle_uri(value: &str) -> String {
    value
        .split_once('<')
        .and_then(|(_, rest)| rest.split_once('>'))
        .map(|(uri, _)| uri.to_string())
        .unwrap_or_else(|| value.trim().to_string())
}

/// Extract `host:port` from a SIP URI like `sip:user@host:port;param=1` or `sip:host:port`.
fn uri_host_port(uri: &str) -> String {
    let stripped = uri
        .strip_prefix("sip:")
        .or_else(|| uri.strip_prefix("sips:"))
        .unwrap_or(uri);
    let after_at = stripped
        .split_once('@')
        .map(|(_, rest)| rest)
        .unwrap_or(stripped);
    after_at
        .split([';', '?', '>'])
        .next()
        .unwrap_or(after_at)
        .trim()
        .to_string()
}

/// Extract the Request-URI from the first line of a SIP request.
fn request_uri(msg: &str) -> String {
    msg.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default()
        .to_string()
}

/// Build a SIP response echoing Via, Record-Route (optional), From, To, Call-ID, CSeq.
fn build_response(
    req: &str,
    status: &str,
    to_tag: Option<&str>,
    contact_sdp: Option<(&str, &str)>,
) -> String {
    let mut out = format!("SIP/2.0 {status}\r\n");
    for line in req.lines() {
        let name = line.split(':').next().unwrap_or_default().trim();
        if name.eq_ignore_ascii_case("Via") || name.eq_ignore_ascii_case("Record-Route") {
            out.push_str(line);
            out.push_str("\r\n");
        }
    }
    let to = header(req, "To");
    let to = match to_tag {
        Some(tag) if !to.contains(";tag=") => format!("{to};tag={tag}"),
        _ => to,
    };
    out.push_str(&format!("From: {}\r\n", header(req, "From")));
    out.push_str(&format!("To: {to}\r\n"));
    out.push_str(&format!("Call-ID: {}\r\n", header(req, "Call-ID")));
    out.push_str(&format!("CSeq: {}\r\n", header(req, "CSeq")));
    match contact_sdp {
        Some((contact, sdp)) => {
            out.push_str(&format!("Contact: <{contact}>\r\n"));
            out.push_str("Content-Type: application/sdp\r\n");
            out.push_str(&format!("Content-Length: {}\r\n\r\n{sdp}", sdp.len()));
        }
        None => out.push_str("Content-Length: 0\r\n\r\n"),
    }
    out
}

/// Split raw SIP message into (head_lines, body_with_empty_if_none).
fn split_sip(msg: &str) -> (&str, &str) {
    msg.split_once("\r\n\r\n").unwrap_or((msg, ""))
}

/// Insert headers right after the start-line of a SIP request.
fn prepend_headers(msg: &str, extra_headers: &[String]) -> String {
    let (head, body) = split_sip(msg);
    let mut lines = head.split("\r\n");
    let start_line = lines.next().unwrap_or_default();
    let mut out = format!("{start_line}\r\n");
    for h in extra_headers {
        out.push_str(h);
        out.push_str("\r\n");
    }
    for line in lines {
        out.push_str(line);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    out.push_str(body);
    out
}

/// Strip the topmost `Via` header from a SIP response (as a proxy does).
fn strip_top_via(msg: &str) -> String {
    let (head, body) = split_sip(msg);
    let mut removed = false;
    let mut out = String::new();
    for line in head.split("\r\n") {
        let is_via = line
            .split_once(':')
            .is_some_and(|(n, _)| n.trim().eq_ignore_ascii_case("Via"));
        if is_via && !removed {
            removed = true;
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    out.push_str(body);
    out
}

/// Remove `Route` headers whose URI matches `local_uris` (mirrors
/// `siprouted`'s `consume_local_routes`), leaving other headers untouched.
fn strip_local_routes(msg: &str, local_uris: &[String]) -> (String, Vec<String>) {
    let (head, body) = split_sip(msg);
    let mut out = String::new();
    let mut consumed = Vec::new();
    for line in head.split("\r\n") {
        if let Some((n, v)) = line.split_once(':') {
            if n.trim().eq_ignore_ascii_case("Route") {
                let mut kept = Vec::new();
                for part in v.split(',') {
                    let trimmed = part.trim();
                    if local_uris.iter().any(|u| trimmed == u) {
                        consumed.push(trimmed.to_string());
                    } else if !trimmed.is_empty() {
                        kept.push(trimmed.to_string());
                    }
                }
                if !kept.is_empty() {
                    out.push_str(&format!("Route: {}\r\n", kept.join(", ")));
                }
                continue;
            }
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    out.push_str(body);
    (out, consumed)
}

/// Captured messages observed by the simulated `siprouted` gateway.
#[derive(Default)]
struct GatewayCapture {
    /// Raw SIP responses sent by `rustpbx` to `siprouted` (before Via-stripping).
    responses_from_pbx: Vec<String>,
    /// Raw SIP requests sent by `rustpbx` to `siprouted` (e.g. in-dialog BYE).
    requests_from_pbx: Vec<String>,
    /// Target addresses `siprouted` forwarded in-dialog caller requests to.
    caller_indialog_targets: Vec<(String, SocketAddr, Vec<String>)>,
}

/// Simulated `siprouted` SIP proxy sitting between the public caller and
/// `rustpbx` on the private network. Pure SIP-layer proxy: never modifies SDP.
struct FakeSiprouted {
    pub_addr: SocketAddr,
    rr_priv: String,
    rr_pub: String,
    capture: Arc<Mutex<GatewayCapture>>,
    cancel: CancellationToken,
}

impl Drop for FakeSiprouted {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl FakeSiprouted {
    async fn start(pbx_addr: SocketAddr, caller_real_addr: SocketAddr) -> Result<Self> {
        let pub_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
        let priv_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
        let pub_addr = pub_sock.local_addr()?;
        let priv_addr = priv_sock.local_addr()?;
        let rr_priv = format!("<sip:{priv_addr};lr>");
        let rr_pub = format!("<sip:{pub_addr};lr>");
        let capture = Arc::new(Mutex::new(GatewayCapture::default()));
        let cancel = CancellationToken::new();

        // Task 1: public side (caller -> siprouted -> rustpbx)
        {
            let pub_sock = pub_sock.clone();
            let priv_sock = priv_sock.clone();
            let capture = capture.clone();
            let cancel = cancel.clone();
            let rr_priv_c = rr_priv.clone();
            let rr_pub_c = rr_pub.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65535];
                let mut branch_seq: u64 = 0;
                loop {
                    let n = tokio::select! {
                        _ = cancel.cancelled() => break,
                        r = pub_sock.recv_from(&mut buf) => match r {
                            Ok((n, _)) => n,
                            Err(_) => break,
                        }
                    };
                    let msg = String::from_utf8_lossy(&buf[..n]).to_string();
                    if msg.starts_with("SIP/2.0 ") {
                        // Response from caller to a rustpbx-originated request (e.g. 200 OK to BYE).
                        let stripped = strip_top_via(&msg);
                        let _ = priv_sock.send_to(stripped.as_bytes(), pbx_addr).await;
                    } else if msg.starts_with("INVITE ") {
                        // Initial INVITE: prepend private Via + double Record-Route,
                        // leaving Contact and SDP untouched (matches siprouted).
                        branch_seq += 1;
                        let forwarded = prepend_headers(
                            &msg,
                            &[
                                format!(
                                    "Via: SIP/2.0/UDP {priv_addr};branch=z9hG4bK-gw-{branch_seq}"
                                ),
                                format!("Record-Route: {rr_priv_c}"),
                                format!("Record-Route: {rr_pub_c}"),
                            ],
                        );
                        let _ = priv_sock.send_to(forwarded.as_bytes(), pbx_addr).await;
                    } else {
                        // In-dialog request (ACK / BYE): consume local Route headers and
                        // forward to Request-URI (which must be rustpbx's LAN Contact).
                        let method = msg
                            .split_whitespace()
                            .next()
                            .unwrap_or_default()
                            .to_string();
                        let (cleaned, consumed) =
                            strip_local_routes(&msg, &[rr_pub_c.clone(), rr_priv_c.clone()]);
                        let target_hp = uri_host_port(&request_uri(&cleaned));
                        let target: SocketAddr = target_hp.parse().unwrap_or(pbx_addr);
                        capture.lock().await.caller_indialog_targets.push((
                            method,
                            target,
                            consumed,
                        ));
                        branch_seq += 1;
                        let forwarded = prepend_headers(
                            &cleaned,
                            &[format!(
                                "Via: SIP/2.0/UDP {priv_addr};branch=z9hG4bK-gw-{branch_seq}"
                            )],
                        );
                        let _ = priv_sock.send_to(forwarded.as_bytes(), target).await;
                    }
                }
            });
        }

        // Task 2: private side (rustpbx -> siprouted -> caller)
        {
            let pub_sock = pub_sock.clone();
            let priv_sock = priv_sock.clone();
            let capture = capture.clone();
            let cancel = cancel.clone();
            let rr_priv_c = rr_priv.clone();
            let rr_pub_c = rr_pub.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65535];
                let mut branch_seq: u64 = 1000;
                loop {
                    let n = tokio::select! {
                        _ = cancel.cancelled() => break,
                        r = priv_sock.recv_from(&mut buf) => match r {
                            Ok((n, _)) => n,
                            Err(_) => break,
                        }
                    };
                    let msg = String::from_utf8_lossy(&buf[..n]).to_string();
                    if msg.starts_with("SIP/2.0 ") {
                        capture.lock().await.responses_from_pbx.push(msg.clone());
                        let stripped = strip_top_via(&msg);
                        let _ = pub_sock.send_to(stripped.as_bytes(), caller_real_addr).await;
                    } else {
                        // In-dialog request from rustpbx (e.g. BYE) routed via Record-Route.
                        capture.lock().await.requests_from_pbx.push(msg.clone());
                        let (cleaned, _consumed) =
                            strip_local_routes(&msg, &[rr_priv_c.clone(), rr_pub_c.clone()]);
                        branch_seq += 1;
                        let forwarded = prepend_headers(
                            &cleaned,
                            &[format!(
                                "Via: SIP/2.0/UDP {pub_addr};branch=z9hG4bK-gw-out-{branch_seq}"
                            )],
                        );
                        let _ = pub_sock
                            .send_to(forwarded.as_bytes(), caller_real_addr)
                            .await;
                    }
                }
            });
        }

        Ok(Self {
            pub_addr,
            rr_priv,
            rr_pub,
            capture,
            cancel,
        })
    }
}

async fn recv_matching(
    sock: &UdpSocket,
    timeout: Duration,
    pred: impl Fn(&str) -> bool,
) -> Result<(String, SocketAddr)> {
    let deadline = Instant::now() + timeout;
    let mut buf = vec![0u8; 65535];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(anyhow!("timed out waiting for matching SIP message"));
        }
        let (n, src) = tokio::time::timeout(left, sock.recv_from(&mut buf))
            .await
            .map_err(|_| anyhow!("timed out waiting for matching SIP message"))??;
        let text = String::from_utf8_lossy(&buf[..n]).to_string();
        if pred(&text) {
            return Ok((text, src));
        }
    }
}

/// Start a `rustpbx` server configured with global `external_ip`, wildcard bind,
/// `trusted_proxies`, and no `[[network_profile]]` entries.
struct GatewayHarness {
    pbx_port: u16,
    pbx_addr: SocketAddr,
    caller_sock: UdpSocket,
    carrier_sock: UdpSocket,
    carrier_is_public: bool,
    gw: FakeSiprouted,
    cancel: CancellationToken,
}

impl Drop for GatewayHarness {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl GatewayHarness {
    /// When `use_default_local_networks` is false, bind the carrier on a
    /// non-loopback interface IP (if available) and narrow `local_networks` to
    /// `["127.0.0.1/32"]` so `siprouted` (`127.0.0.1`) is LAN and the carrier
    /// IP is treated as public WAN — exercising both LAN and WAN `Contact`
    /// resolution on a single host.
    ///
    /// When `use_default_local_networks` is true, leave `local_networks` empty
    /// (100% unmodified default `local_networks`).
    async fn start(use_default_local_networks: bool) -> Result<Self> {
        let caller_sock = UdpSocket::bind("127.0.0.1:0").await?;
        let caller_real_addr = caller_sock.local_addr()?;

        let non_loopback_v4 = pick_local_interface_ip().and_then(|ip| match ip {
            IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
            _ => None,
        });

        let (carrier_sock, carrier_dest, carrier_is_public, local_networks) =
            if !use_default_local_networks {
                if let Some(v4) = non_loopback_v4 {
                    let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(v4), 0)).await?;
                    let port = sock.local_addr()?.port();
                    (
                        sock,
                        format!("sip:{v4}:{port}"),
                        true,
                        vec!["127.0.0.1/32".to_string()],
                    )
                } else {
                    let sock = UdpSocket::bind("127.0.0.1:0").await?;
                    let port = sock.local_addr()?.port();
                    (sock, format!("sip:localhost:{port}"), true, Vec::new())
                }
            } else {
                let sock = UdpSocket::bind("127.0.0.1:0").await?;
                let port = sock.local_addr()?.port();
                (sock, format!("sip:127.0.0.1:{port}"), false, Vec::new())
            };

        let pbx_port = portpicker::pick_unused_port().expect("free port for rustpbx");
        let pbx_addr: SocketAddr = format!("127.0.0.1:{pbx_port}").parse()?;

        // Build full `Config` with global `external_ip`, wildcard bind,
        // `trusted_proxies`, and no `[[network_profile]]` entries:
        // - external_ip = "198.51.100.44"
        // - rtp_start_port = 10000, rtp_end_port = 50000
        // - NO [[network_profile]] entries
        // - top-level contact_lan_use_bind = true (Config::default())
        // - [proxy] addr = "0.0.0.0", udp_port = pbx_port,
        //   trusted_proxies = ["127.0.0.1"], media_proxy = "all",
        //   enable_latching = true
        let mut proxy_cfg = ProxyConfig {
            addr: "0.0.0.0".to_string(),
            udp_port: Some(pbx_port),
            tcp_port: None,
            tls_port: None,
            ws_port: None,
            modules: Some(vec![
                "acl".to_string(),
                "auth".to_string(),
                "registrar".to_string(),
                "call".to_string(),
            ]),
            trusted_proxies: vec!["127.0.0.1".to_string()],
            media_proxy: MediaProxyMode::All,
            enable_latching: true,
            ensure_user: Some(false),
            ..Default::default()
        };
        proxy_cfg.trunks.insert(
            "inbound_customer".to_string(),
            TrunkConfig {
                direction: Some(TrunkDirection::Inbound),
                inbound_hosts: vec![CALLER_PUBLIC_IP.to_string()],
                ..Default::default()
            },
        );
        proxy_cfg.trunks.insert(
            "carrier".to_string(),
            TrunkConfig {
                direction: Some(TrunkDirection::Outbound),
                dest: carrier_dest,
                ..Default::default()
            },
        );
        proxy_cfg.routes = Some(vec![RouteRule {
            direction: Default::default(),
            name: "inbound-to-carrier".to_string(),
            source_trunks: vec!["inbound_customer".to_string()],
            action: RouteAction {
                action: Some("forward".to_string()),
                dest: Some(DestConfig::Single("carrier".to_string())),
                ..Default::default()
            },
            ..Default::default()
        }]);

        let cfg = Config {
            external_ip: Some(EXTERNAL_IP.to_string()),
            rtp_start_port: Some(10000),
            rtp_end_port: Some(50000),
            local_networks,
            proxy: proxy_cfg,
            ..Default::default()
        };
        assert!(
            cfg.contact_lan_use_bind,
            "Config::default().contact_lan_use_bind must remain true"
        );
        assert!(
            cfg.network_profiles.is_empty() && cfg.default_network_profile.is_none(),
            "test config must have no [[network_profile]] entries"
        );

        let cancel = CancellationToken::new();
        let server = SipServerBuilder::new(Arc::new(cfg.proxy.clone()))
            .with_user_backend(Box::new(MemoryUserBackend::new(None)))
            .with_locator(Box::new(MemoryLocator::new()))
            .with_cancel_token(cancel.clone())
            .with_rtp_config(cfg.rtp_config())
            .with_sip_contact_config(cfg.sip_contact_config())
            .with_network_profiles(
                cfg.network_profiles.clone(),
                cfg.default_network_profile.clone(),
            )
            .register_module("acl", AclModule::create)
            .register_module("registrar", |inner, config| {
                Ok(Box::new(RegistrarModule::new(inner, config)))
            })
            .register_module("auth", |inner, _config| {
                Ok(Box::new(AuthModule::new(
                    inner.clone(),
                    inner.proxy_config.load_full(),
                )))
            })
            .register_module("call", |inner, config| {
                Ok(Box::new(CallModule::new(config, inner)))
            })
            .build()
            .await?;

        let token = cancel.clone();
        rustpbx::utils::spawn(async move {
            tokio::select! {
                _ = token.cancelled() => {}
                _ = server.serve() => {}
            }
        });
        tokio::task::yield_now().await;

        let gw = FakeSiprouted::start(pbx_addr, caller_real_addr).await?;

        Ok(Self {
            pbx_port,
            pbx_addr,
            caller_sock,
            carrier_sock,
            carrier_is_public,
            gw,
            cancel,
        })
    }

    fn caller_contact(&self) -> String {
        format!("sip:caller@{CALLER_PUBLIC_IP}:{CALLER_PUBLIC_PORT}")
    }

    fn build_caller_invite(&self, call_id: &str) -> String {
        let sdp = test_helpers::pcmu_sdp(CALLER_PUBLIC_IP, 40000);
        format!(
            "INVITE sip:8613800138000@{} SIP/2.0\r\n\
             Via: SIP/2.0/UDP {CALLER_PUBLIC_IP}:{CALLER_PUBLIC_PORT};branch=z9hG4bK-caller-inv;rport\r\n\
             Max-Forwards: 70\r\n\
             From: <sip:caller@{CALLER_PUBLIC_IP}>;tag=caller-tag-1\r\n\
             To: <sip:8613800138000@{EXTERNAL_IP}>\r\n\
             Call-ID: {call_id}\r\n\
             CSeq: 1 INVITE\r\n\
             Contact: <{contact}>\r\n\
             Content-Type: application/sdp\r\n\
             Content-Length: {len}\r\n\r\n{sdp}",
            self.gw.pub_addr,
            contact = self.caller_contact(),
            len = sdp.len(),
        )
    }

    fn build_caller_ack(&self, ok_200: &str, call_id: &str) -> String {
        let target = angle_uri(&header(ok_200, "Contact"));
        // RFC 3261: UAC reverses Record-Route list into Route headers.
        let mut rrs = header_values(ok_200, "Record-Route");
        rrs.reverse();
        let route_lines: String = rrs.iter().map(|r| format!("Route: {r}\r\n")).collect();
        format!(
            "ACK {target} SIP/2.0\r\n\
             Via: SIP/2.0/UDP {CALLER_PUBLIC_IP}:{CALLER_PUBLIC_PORT};branch=z9hG4bK-caller-ack;rport\r\n\
             {route_lines}\
             Max-Forwards: 70\r\n\
             From: {}\r\n\
             To: {}\r\n\
             Call-ID: {call_id}\r\n\
             CSeq: 1 ACK\r\n\
             Content-Length: 0\r\n\r\n",
            header(ok_200, "From"),
            header(ok_200, "To"),
        )
    }

    fn build_caller_bye(&self, ok_200: &str, call_id: &str) -> String {
        let target = angle_uri(&header(ok_200, "Contact"));
        let mut rrs = header_values(ok_200, "Record-Route");
        rrs.reverse();
        let route_lines: String = rrs.iter().map(|r| format!("Route: {r}\r\n")).collect();
        format!(
            "BYE {target} SIP/2.0\r\n\
             Via: SIP/2.0/UDP {CALLER_PUBLIC_IP}:{CALLER_PUBLIC_PORT};branch=z9hG4bK-caller-bye;rport\r\n\
             {route_lines}\
             Max-Forwards: 70\r\n\
             From: {}\r\n\
             To: {}\r\n\
             Call-ID: {call_id}\r\n\
             CSeq: 2 BYE\r\n\
             Content-Length: 0\r\n\r\n",
            header(ok_200, "From"),
            header(ok_200, "To"),
        )
    }
}

/// Full two-leg call through `siprouted` (local) -> `rustpbx` (global `external_ip`)
/// -> public carrier, with early media (183), answer (200 OK), ACK, and
/// carrier-initiated BYE.
#[tokio::test]
async fn siprouted_gateway_to_public_carrier_carrier_hangup_e2e() -> Result<()> {
    let h = GatewayHarness::start(false).await?;
    let call_id = "gateway-siprouted-carrier-bye@test";

    // 1. Caller sends INVITE -> siprouted -> rustpbx.
    let invite = h.build_caller_invite(call_id);
    h.caller_sock
        .send_to(invite.as_bytes(), h.gw.pub_addr)
        .await?;

    // 2. Carrier receives outbound INVITE from rustpbx.
    let (carrier_invite, carrier_pbx_src) =
        recv_matching(&h.carrier_sock, Duration::from_secs(5), |m| {
            m.starts_with("INVITE ")
        })
        .await?;

    // B-leg assertions on outbound INVITE:
    let b_sdp_ip = sdp_connection_ip(&carrier_invite)
        .ok_or_else(|| anyhow!("carrier INVITE missing SDP c= line:\n{carrier_invite}"))?;
    assert_eq!(
        b_sdp_ip, EXTERNAL_IP,
        "B-leg outbound INVITE SDP c= must be external_ip ({EXTERNAL_IP}), got {b_sdp_ip}\n{carrier_invite}"
    );
    let b_contact = angle_uri(&header(&carrier_invite, "Contact"));
    let b_contact_hp = uri_host_port(&b_contact);
    if h.carrier_is_public {
        assert_eq!(
            b_contact_hp,
            format!("{EXTERNAL_IP}:{}", h.pbx_port),
            "B-leg outbound INVITE Contact to public carrier must be external_ip:port, got {b_contact}\n{carrier_invite}"
        );
    }
    let b_rr = header_values(&carrier_invite, "Record-Route");
    assert!(
        b_rr.is_empty(),
        "A-leg Record-Route from siprouted must NOT leak into B-leg INVITE, got: {b_rr:?}"
    );

    // 3. Carrier sends 183 Session Progress (early media) then 200 OK.
    let carrier_local = h.carrier_sock.local_addr()?;
    let carrier_contact = format!("sip:carrier@{carrier_local}");
    let carrier_sdp = test_helpers::pcmu_sdp(&carrier_local.ip().to_string(), 40020);
    let r183 = build_response(
        &carrier_invite,
        "183 Session Progress",
        Some("carrier-tag-1"),
        Some((&carrier_contact, &carrier_sdp)),
    );
    h.carrier_sock
        .send_to(r183.as_bytes(), carrier_pbx_src)
        .await?;

    let (caller_183, _) = recv_matching(&h.caller_sock, Duration::from_secs(5), |m| {
        m.starts_with("SIP/2.0 183 ")
    })
    .await?;

    // A-leg assertions on 183 Session Progress:
    let a_183_sdp_ip = sdp_connection_ip(&caller_183)
        .ok_or_else(|| anyhow!("caller 183 missing SDP c= line:\n{caller_183}"))?;
    assert_eq!(
        a_183_sdp_ip, EXTERNAL_IP,
        "A-leg 183 SDP c= must be external_ip ({EXTERNAL_IP}), not private/loopback IP\n{caller_183}"
    );
    assert_eq!(
        uri_host_port(&angle_uri(&header(&caller_183, "Contact"))),
        format!("127.0.0.1:{}", h.pbx_port),
        "A-leg 183 Contact toward siprouted must be rustpbx local IP:port\n{caller_183}"
    );
    assert_eq!(
        header_values(&caller_183, "Record-Route"),
        vec![h.gw.rr_priv.clone(), h.gw.rr_pub.clone()],
        "A-leg 183 must preserve siprouted's double Record-Route verbatim\n{caller_183}"
    );

    // Carrier answers with 200 OK.
    let r200 = build_response(
        &carrier_invite,
        "200 OK",
        Some("carrier-tag-1"),
        Some((&carrier_contact, &carrier_sdp)),
    );
    h.carrier_sock
        .send_to(r200.as_bytes(), carrier_pbx_src)
        .await?;

    let (caller_200, _) = recv_matching(&h.caller_sock, Duration::from_secs(5), |m| {
        m.starts_with("SIP/2.0 200 ") && header(m, "CSeq").contains("INVITE")
    })
    .await?;

    // A-leg assertions on 200 OK:
    let a_200_sdp_ip = sdp_connection_ip(&caller_200)
        .ok_or_else(|| anyhow!("caller 200 OK missing SDP c= line:\n{caller_200}"))?;
    assert_eq!(
        a_200_sdp_ip, EXTERNAL_IP,
        "A-leg 200 OK SDP c= must be external_ip ({EXTERNAL_IP}), not private/loopback IP\n{caller_200}"
    );
    assert_eq!(
        uri_host_port(&angle_uri(&header(&caller_200, "Contact"))),
        format!("127.0.0.1:{}", h.pbx_port),
        "A-leg 200 OK Contact toward siprouted must be rustpbx local IP:port\n{caller_200}"
    );
    assert_eq!(
        header_values(&caller_200, "Record-Route"),
        vec![h.gw.rr_priv.clone(), h.gw.rr_pub.clone()],
        "A-leg 200 OK must preserve siprouted's double Record-Route verbatim\n{caller_200}"
    );

    // 4. Caller sends ACK via siprouted; carrier receives ACK from rustpbx.
    let ack = h.build_caller_ack(&caller_200, call_id);
    h.caller_sock.send_to(ack.as_bytes(), h.gw.pub_addr).await?;

    let (_carrier_ack, _) = recv_matching(&h.carrier_sock, Duration::from_secs(5), |m| {
        m.starts_with("ACK ")
    })
    .await?;

    // Verify siprouted forwarded ACK directly to rustpbx's LAN Contact.
    // Note: in a B2BUA rustpbx ACKs the carrier's 200 OK immediately on its own,
    // so wait briefly for FakeSiprouted's task to process the caller's ACK.
    let ack_entry = wait_for_value(Duration::from_secs(2), || async {
        h.gw.capture
            .lock()
            .await
            .caller_indialog_targets
            .iter()
            .find(|(method, _, _)| method == "ACK")
            .cloned()
    })
    .await
    .map_err(|_| anyhow!("siprouted never forwarded caller ACK"))?;
    assert_eq!(
        ack_entry.1, h.pbx_addr,
        "caller ACK must route to rustpbx's LAN Contact"
    );
    assert_eq!(
        ack_entry.2,
        vec![h.gw.rr_pub.clone(), h.gw.rr_priv.clone()],
        "caller ACK must carry reversed Record-Route set to siprouted"
    );

    // 5. Carrier hangs up (BYE -> rustpbx -> siprouted -> caller).
    let b_call_id = header(&carrier_invite, "Call-ID");
    let b_from = header(&carrier_invite, "From");
    let b_to = format!("{};tag=carrier-tag-1", header(&carrier_invite, "To"));
    let carrier_bye = format!(
        "BYE {b_contact} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {carrier_local};branch=z9hG4bK-carrier-bye;rport\r\n\
         Max-Forwards: 70\r\n\
         From: {b_to}\r\n\
         To: {b_from}\r\n\
         Call-ID: {b_call_id}\r\n\
         CSeq: 2 BYE\r\n\
         Content-Length: 0\r\n\r\n"
    );
    h.carrier_sock
        .send_to(carrier_bye.as_bytes(), carrier_pbx_src)
        .await?;

    // Caller receives BYE relayed via siprouted.
    let (caller_bye, _) = recv_matching(&h.caller_sock, Duration::from_secs(5), |m| {
        m.starts_with("BYE ")
    })
    .await?;

    // Inspect the raw BYE rustpbx sent to siprouted's private socket:
    {
        let cap = h.gw.capture.lock().await;
        let pbx_bye = cap
            .requests_from_pbx
            .iter()
            .find(|m| m.starts_with("BYE "))
            .expect("rustpbx must send BYE to siprouted's private socket");
        assert_eq!(
            request_uri(pbx_bye),
            h.caller_contact(),
            "rustpbx BYE Request-URI must preserve caller's original Contact (trusted proxy must not NAT-rewrite)\n{pbx_bye}"
        );
        assert_eq!(
            header_values(pbx_bye, "Route"),
            vec![h.gw.rr_priv.clone(), h.gw.rr_pub.clone()],
            "rustpbx BYE must include Route headers matching siprouted's INVITE Record-Route set\n{pbx_bye}"
        );
    }

    // Caller answers BYE with 200 OK -> siprouted -> rustpbx -> carrier.
    let caller_bye_ok = build_response(&caller_bye, "200 OK", None, None);
    h.caller_sock
        .send_to(caller_bye_ok.as_bytes(), h.gw.pub_addr)
        .await?;

    let (_carrier_bye_ok, _) = recv_matching(&h.carrier_sock, Duration::from_secs(5), |m| {
        m.starts_with("SIP/2.0 200 ") && header(m, "CSeq").contains("BYE")
    })
    .await?;

    Ok(())
}

/// Same gateway topology with 100% unmodified `Config::default()`
/// (`local_networks` empty -> `default_local_networks()`), testing
/// caller-initiated BYE routed through `siprouted` to `rustpbx`'s LAN Contact.
#[tokio::test]
async fn siprouted_gateway_default_local_networks_caller_hangup_e2e() -> Result<()> {
    let h = GatewayHarness::start(true).await?;
    let call_id = "gateway-siprouted-caller-bye@test";

    let invite = h.build_caller_invite(call_id);
    h.caller_sock
        .send_to(invite.as_bytes(), h.gw.pub_addr)
        .await?;

    let (carrier_invite, carrier_pbx_src) =
        recv_matching(&h.carrier_sock, Duration::from_secs(5), |m| {
            m.starts_with("INVITE ")
        })
        .await?;

    assert_eq!(
        sdp_connection_ip(&carrier_invite).as_deref(),
        Some(EXTERNAL_IP),
        "B-leg INVITE SDP c= must be external_ip ({EXTERNAL_IP})\n{carrier_invite}"
    );
    assert!(
        header_values(&carrier_invite, "Record-Route").is_empty(),
        "A-leg Record-Route must not leak to B-leg"
    );

    let carrier_local = h.carrier_sock.local_addr()?;
    let carrier_contact = format!("sip:carrier@{carrier_local}");
    let carrier_sdp = test_helpers::pcmu_sdp(&carrier_local.ip().to_string(), 40030);
    let r200 = build_response(
        &carrier_invite,
        "200 OK",
        Some("carrier-tag-2"),
        Some((&carrier_contact, &carrier_sdp)),
    );
    h.carrier_sock
        .send_to(r200.as_bytes(), carrier_pbx_src)
        .await?;

    let (caller_200, _) = recv_matching(&h.caller_sock, Duration::from_secs(5), |m| {
        m.starts_with("SIP/2.0 200 ") && header(m, "CSeq").contains("INVITE")
    })
    .await?;

    assert_eq!(
        sdp_connection_ip(&caller_200).as_deref(),
        Some(EXTERNAL_IP),
        "A-leg 200 OK SDP c= must be external_ip ({EXTERNAL_IP}) under default_local_networks()\n{caller_200}"
    );
    assert_eq!(
        uri_host_port(&angle_uri(&header(&caller_200, "Contact"))),
        format!("127.0.0.1:{}", h.pbx_port),
        "A-leg 200 OK Contact toward siprouted must be rustpbx local IP:port\n{caller_200}"
    );
    assert_eq!(
        header_values(&caller_200, "Record-Route"),
        vec![h.gw.rr_priv.clone(), h.gw.rr_pub.clone()],
        "A-leg 200 OK must preserve siprouted's double Record-Route\n{caller_200}"
    );

    // Caller sends ACK, then caller initiates BYE through siprouted.
    let ack = h.build_caller_ack(&caller_200, call_id);
    h.caller_sock.send_to(ack.as_bytes(), h.gw.pub_addr).await?;
    let (_carrier_ack, _) = recv_matching(&h.carrier_sock, Duration::from_secs(5), |m| {
        m.starts_with("ACK ")
    })
    .await?;

    let caller_bye = h.build_caller_bye(&caller_200, call_id);
    h.caller_sock
        .send_to(caller_bye.as_bytes(), h.gw.pub_addr)
        .await?;

    let (carrier_bye, carrier_bye_src) =
        recv_matching(&h.carrier_sock, Duration::from_secs(5), |m| {
            m.starts_with("BYE ")
        })
        .await?;
    let carrier_bye_ok = build_response(&carrier_bye, "200 OK", None, None);
    h.carrier_sock
        .send_to(carrier_bye_ok.as_bytes(), carrier_bye_src)
        .await?;

    let (_caller_bye_ok, _) = recv_matching(&h.caller_sock, Duration::from_secs(5), |m| {
        m.starts_with("SIP/2.0 200 ") && header(m, "CSeq").contains("BYE")
    })
    .await?;

    // Verify siprouted forwarded caller's BYE to rustpbx's LAN Contact after
    // consuming its two local Route headers.
    let cap = h.gw.capture.lock().await;
    let bye_entry = cap
        .caller_indialog_targets
        .iter()
        .find(|(method, _, _)| method == "BYE")
        .expect("siprouted must have forwarded caller BYE");
    assert_eq!(
        bye_entry.1, h.pbx_addr,
        "caller BYE must route to rustpbx's LAN Contact"
    );
    assert_eq!(
        bye_entry.2,
        vec![h.gw.rr_pub.clone(), h.gw.rr_priv.clone()],
        "caller BYE must carry reversed Record-Route set to siprouted"
    );

    Ok(())
}
