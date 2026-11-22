//! Scheme-lenient UDP ingest (0.5.1 compatibility).
//!
//! Legacy soft clients (restsend-cli tier_stress harness, some hardcoded
//! handsets) put a bare `host:port` in the Request-Line instead of the
//! RFC 3261-mandated absolute URI: `REGISTER 127.0.0.1:15070 SIP/2.0`. The
//! 0.5.1 line tolerated that (fork-rsipstack 0.7 parsed it leniently);
//! rsipstack 0.8 rejects a scheme-less Request-URI and silently drops the
//! datagram, which starves those clients of every challenge/response.
//!
//! The fix stays inside our dependency red line (rsipstack 0.8.6, no fork):
//! rustpbx owns both UDP socket implementations handed to
//! `UdpConnection::attach`, so [`normalize_scheme_less_request_uri`] rewrites
//! the datagram in place while it crosses our recv path. Compliant messages
//! (Request-URI already carries a scheme; responses start with `SIP/2.0`)
//! pass through byte-for-byte unchanged.

use std::net::SocketAddr;
use std::sync::Arc;

/// Prepend the default `sip:` scheme to a scheme-less Request-URI, in place.
///
/// Examines the first line only. Rewrites `METHOD host:port SIP/2.0` into
/// `METHOD sip:host:port SIP/2.0` (needs 4 bytes of headroom after `len` in
/// `buf`) and returns the new length. Anything that does not look like a
/// request with a scheme-less URI is returned untouched.
pub(crate) fn normalize_scheme_less_request_uri(buf: &mut [u8], len: usize) -> usize {
    let packet = &buf[..len];
    let Some(line_end) = packet.iter().position(|&b| b == b'\r' || b == b'\n') else {
        return len;
    };
    let line = match core::str::from_utf8(&packet[..line_end]) {
        Ok(line) => line,
        Err(_) => return len,
    };
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let uri = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or_default();
    // Requests only: the method token is uppercase ASCII, and the third token
    // is the protocol version (responses start with `SIP/2.0`, so their first
    // token fails the uppercase-method check).
    if !version.eq_ignore_ascii_case("SIP/2.0")
        || method.is_empty()
        || uri.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
    {
        return len;
    }
    // Already absolute (sip:/sips:/tel:/<...>) — compliant, leave it alone.
    let lower = uri.to_ascii_lowercase();
    if uri.starts_with('<')
        || lower.starts_with("sip:")
        || lower.starts_with("sips:")
        || lower.starts_with("tel:")
    {
        return len;
    }
    // Byte offset of the URI token: skip the method token and the whitespace
    // run that separates it from the URI.
    let after_method = line.len() - line[method.len()..].len();
    let ws_run = line[after_method..].len() - line[after_method..].trim_start().len();
    let uri_offset = after_method + ws_run;
    if len + 4 > buf.len() {
        return len;
    }
    buf.copy_within(uri_offset..len, uri_offset + 4);
    buf[uri_offset..uri_offset + 4].copy_from_slice(b"sip:");
    len + 4
}

/// [`rsipstack::platform::net::UdpSocket`] decorator that normalizes
/// scheme-less Request-URIs on the recv path (see module docs).
pub(crate) struct SchemeLenientUdpSocket {
    inner: Arc<tokio::net::UdpSocket>,
}

impl SchemeLenientUdpSocket {
    pub fn new(inner: Arc<tokio::net::UdpSocket>) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait]
impl rsipstack::platform::net::UdpSocket for SchemeLenientUdpSocket {
    async fn recv_from(&self, buf: &mut [u8]) -> rsipstack::Result<(usize, SocketAddr)> {
        let (len, addr) = self.inner.recv_from(buf).await?;
        let len = normalize_scheme_less_request_uri(buf, len);
        Ok((
            len,
            rsipstack::platform::net::canonical_socket_addr(addr),
        ))
    }

    async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> rsipstack::Result<usize> {
        Ok(self.inner.send_to(buf, addr).await?)
    }

    fn local_addr(&self) -> rsipstack::Result<SocketAddr> {
        Ok(self.inner.local_addr()?)
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_scheme_less_request_uri as normalize;

    fn apply(bytes: &[u8]) -> String {
        let mut buf = vec![0u8; bytes.len() + 16];
        buf[..bytes.len()].copy_from_slice(bytes);
        let len = normalize(&mut buf, bytes.len());
        String::from_utf8_lossy(&buf[..len]).into_owned()
    }

    #[test]
    fn prepends_sip_scheme_to_schemeless_request_uri() {
        let out = apply(b"REGISTER 127.0.0.1:15070 SIP/2.0\r\nVia: SIP/2.0/UDP x\r\n\r\n");
        assert!(out.starts_with("REGISTER sip:127.0.0.1:15070 SIP/2.0\r\n"), "{out}");
    }

    #[test]
    fn compliant_request_uri_passes_unchanged() {
        let raw = b"INVITE sip:1002@pbx SIP/2.0\r\nVia: x\r\n\r\n";
        assert_eq!(apply(raw), String::from_utf8_lossy(raw));
    }

    #[test]
    fn sips_and_tel_and_angle_uris_pass_unchanged() {
        for uri in ["sips:a@b", "tel:+1234", "<sip:a@b>"] {
            let raw = format!("MESSAGE {uri} SIP/2.0\r\n\r\n");
            assert_eq!(apply(raw.as_bytes()), raw, "uri={uri}");
        }
    }

    #[test]
    fn responses_pass_unchanged() {
        let raw = b"SIP/2.0 200 OK\r\nVia: x\r\n\r\n";
        assert_eq!(apply(raw), String::from_utf8_lossy(raw));
    }

    #[test]
    fn lowercase_method_is_left_alone() {
        let raw = b"register 127.0.0.1:1 SIP/2.0\r\n\r\n";
        assert_eq!(apply(raw), String::from_utf8_lossy(raw));
    }

    #[test]
    fn multiline_datagrams_only_touch_the_first_line() {
        let out = apply(b"OPTIONS host:1 SIP/2.0\r\nContact: <sip:x@host:2>\r\n\r\n");
        assert!(out.starts_with("OPTIONS sip:host:1 SIP/2.0\r\n"), "{out}");
        assert!(out.contains("Contact: <sip:x@host:2>"), "{out}");
    }
}
