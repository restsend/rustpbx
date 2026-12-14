use axum::extract::{ConnectInfo, FromRequestParts};
use http::{HeaderMap, StatusCode, Uri, request::Parts};
use std::{
    fmt::{self, Formatter},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::atomic::{AtomicBool, Ordering},
};

/// Global switch: may `X-Forwarded-*` / `X-Real-IP` / `X-Client-IP` /
/// `CF-Connecting-IP` headers be trusted when deriving the client address and
/// request scheme?
///
/// Defaults to **false**. These headers are trivially spoofable by any direct
/// client, and the spoofed value feeds security decisions (AMI IP allowlist,
/// `Secure` cookie attribute, ban lists). Set `trust_forward_headers = true`
/// in the config only when RustPBX runs behind a reverse proxy that
/// unconditionally overwrites them. Wired from `Config::trust_forward_headers`
/// at startup (`src/builder/mod.rs`) and hot-reloaded by
/// `SipServerInner::reload_proxy_config` and `/reload/app`.
static TRUST_FORWARDED_HEADERS: AtomicBool = AtomicBool::new(false);

pub fn set_trust_forwarded_headers(trusted: bool) {
    TRUST_FORWARDED_HEADERS.store(trusted, Ordering::Relaxed);
}

pub fn forwarded_headers_trusted() -> bool {
    TRUST_FORWARDED_HEADERS.load(Ordering::Relaxed)
}

pub struct ClientAddr {
    pub addr: SocketAddr,
    pub is_secure: bool,
}

impl ClientAddr {
    pub fn new(addr: SocketAddr) -> Self {
        ClientAddr {
            addr,
            is_secure: false,
        }
    }
    pub fn ip(&self) -> IpAddr {
        self.addr.ip()
    }

    pub fn from_http_parts(
        uri: &Uri,
        headers: &HeaderMap,
        connect_info: Option<SocketAddr>,
    ) -> Self {
        let trust_forwarded = forwarded_headers_trusted();
        // The SCHEME header is a transport tag, not an identity claim: an
        // upstream TLS terminator (the standard WSS deployment) rewrites the
        // wire to plain WS while clients keep speaking WSS, so the endpoint's
        // transport table and the REGISTER's advertised transport must agree
        // on it. Unlike the FOR-family below it carries no source-IP trust —
        // a forged value only mislabels the attacker's own connection.
        let is_secure = match uri.scheme_str() {
            Some("wss") | Some("https") => true,
            _ => headers
                .get("x-forwarded-proto")
                .is_some_and(|v| v == "https"),
        };

        let mut remote_addr = connect_info
            .unwrap_or_else(|| SocketAddr::from((IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)), 0)));

        // Forwarding headers are only honored when the operator explicitly
        // declared a trusted proxy (see `trust_forward_headers`). Without that
        // opt-in they are ignored: otherwise `X-Forwarded-For: 127.0.0.1` would
        // let any remote caller pass IP allowlists (AMI, bans, rate limits).
        if trust_forwarded {
            for header in [
                "x-client-ip",
                "x-forwarded-for",
                "x-real-ip",
                "cf-connecting-ip",
            ] {
                if let Some(value) = headers.get(header)
                    && let Ok(ip) = value.to_str()
                {
                    let first_ip = ip.split(',').next().unwrap_or(ip).trim();
                    if let Ok(parsed_ip) = first_ip.parse::<IpAddr>() {
                        remote_addr.set_ip(parsed_ip);
                    }
                    break;
                }
            }
        }

        ClientAddr {
            addr: remote_addr,
            is_secure,
        }
    }
}

impl<S> FromRequestParts<S> for ClientAddr
where
    S: Send + Sync,
{
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let connect_info = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| *addr);

        Ok(ClientAddr::from_http_parts(
            &parts.uri,
            &parts.headers,
            connect_info,
        ))
    }
}

impl fmt::Display for ClientAddr {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.addr)
    }
}

#[cfg(test)]
pub(crate) struct TrustForwardedHeadersGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev: bool,
}

#[cfg(test)]
impl TrustForwardedHeadersGuard {
    pub(crate) fn set(trusted: bool) -> Self {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        let lock = LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = forwarded_headers_trusted();
        set_trust_forwarded_headers(trusted);
        Self { _lock: lock, prev }
    }
}

#[cfg(test)]
impl Drop for TrustForwardedHeadersGuard {
    fn drop(&mut self) {
        set_trust_forwarded_headers(self.prev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    #[test]
    fn trust_forward_headers_switch_takes_effect_immediately_per_request() {
        let _guard = TrustForwardedHeadersGuard::set(false);
        let uri: Uri = "http://pbx.local/ami/v1/health".parse().unwrap();
        let peer: SocketAddr = "10.0.0.5:43210".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.9, 10.0.0.5"));

        // Off: spoofable X-Forwarded-For is ignored; socket peer wins.
        let addr = ClientAddr::from_http_parts(&uri, &headers, Some(peer));
        assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)));

        // Flip on at runtime: the very next request reads the forwarded IP.
        set_trust_forwarded_headers(true);
        let addr = ClientAddr::from_http_parts(&uri, &headers, Some(peer));
        assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)));

        // Flip back off: immediately ignored again.
        set_trust_forwarded_headers(false);
        let addr = ClientAddr::from_http_parts(&uri, &headers, Some(peer));
        assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)));
    }
}
