use crate::handler::middleware::clientaddr::ClientAddr;
use crate::proxy::drain::DrainConns;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};
use rsipstack::sip::{
    SipMessage,
    prelude::HeadersExt,
    headers::Via as UntypedVia,
    ToTypedHeader,
};
use rsipstack::{
    transaction::endpoint::EndpointInnerRef,
    transport::{SipAddr, SipConnection, TransportEvent, channel::ChannelConnection},
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::{select, sync::mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, trace, warn};

/// A bridged WS session with no inbound frames for this long is torn down:
/// clients auto-pong our 25s pings, so silence means the connection is
/// half-open (client vanished without FIN — network drop, NAT rebinding,
/// nginx killing the client leg without closing upstream cleanly). Without
/// this bound, half-open sockets pin the handler task and the transport
/// table entry for as long as the kernel tolerates the dead TCP peer.
const WS_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// RAII cleanup for a bridged WebSocket session: drops of the handler future
/// (axum/hyper tearing the connection task down mid-flight — client races,
/// `nginx -s reload` killing worker connections in bulk) and panics inside
/// the loops would otherwise skip the cleanup after the `select!`, leaving
/// the transport-table entry behind. Every exit path — normal completion,
/// future drop, unwind — runs this `Drop`.
///
/// WARNING: hold the `EndpointInnerRef` here — NEVER a
/// `rsipstack::transport::TransportLayer` clone. rsipstack implements
/// `Drop for TransportLayer` by cancelling the *shared* cancel token, and
/// every clone shares the same `Arc<TransportLayerInner>`/token: a guard that
/// owned a clone tore down the whole SIP stack (all listeners and serve
/// loops) the first time any WS session ended. `EndpointInnerRef` is a plain
/// `Arc` with no `Drop` side effects and reaches the same `TransportLayer`.
struct WsChannelCleanupGuard {
    endpoint: EndpointInnerRef,
    sip_connection: SipConnection,
    ws_token: CancellationToken,
    addr: SipAddr,
    /// Rolling-mode extras: drop the drain-time eviction close handle.
    rolling: Option<std::sync::Arc<crate::rolling::RollingRuntime>>,
    conn_kind: &'static str,
    peer: SocketAddr,
    /// Drain-time eviction registry entry: the connection's close handle
    /// and Call-ID attributions must not outlive the connection.
    drain: Option<Arc<DrainConns>>,
    conn_id: Option<u64>,
}

impl Drop for WsChannelCleanupGuard {
    fn drop(&mut self) {
        // Idempotent by construction: token cancellation is idempotent and
        // `remove_connection` is a no-op once the entry is gone.
        self.ws_token.cancel();
        self.endpoint
            .transport_layer
            .remove_connection(&self.sip_connection);
        if let Some(r) = self.rolling.as_ref() {
            r.unregister_real_close(self.conn_kind, self.peer);
        }
        if let (Some(drain), Some(conn_id)) = (self.drain.as_ref(), self.conn_id) {
            drain.unregister(conn_id);
        }
        debug!(addr = %self.addr, "ws channel cleanup: transport entry removed");
    }
}


/// Force-stamp the first Via of a WebSocket-received SIP message with the
/// axum channel identity (transport + received/rport), unconditionally.
///
/// [`SipConnection::update_msg_received`] mirrors the UDP NAT behavior and
/// SKIPS stamping when the Via sent-by host equals the connection source
/// host. For SIP-over-WS that skip is wrong whenever a TLS-terminating
/// proxy (socat / nginx / LB) sits between the UA and us: the Via sent-by
/// is the UA's own socket (unroutable from our side), while the channel is
/// keyed by the proxy's peer address. Without the stamp the registrar's
/// location.destination and the B-leg INVITE delivery both resolve to the
/// unreachable UA socket and every call to that callee 408s.
///
/// The stamped transport is the CHANNEL's transport (the plaintext leg as
/// seen by this process), so `transport_layer.lookup` finds the registered
/// channel by its exact key.
fn force_channel_via_stamp(
    msg: &mut rsipstack::sip::SipMessage,
    channel_addr: std::net::SocketAddr,
    transport: rsipstack::sip::transport::Transport,
) -> Result<(), rsipstack::Error> {
    use rsipstack::sip::param::Received;
    use rsipstack::sip::Param;
    let via = match msg {
        rsipstack::sip::SipMessage::Request(req) => req.via_header_mut()?,
        rsipstack::sip::SipMessage::Response(res) => res.via_header_mut()?,
    };
    let ip = channel_addr.ip().to_string();
    let port = channel_addr.port();
    let typed_via = via
        .typed()
        .map_err(|e| rsipstack::Error::Error(format!("via typed: {}", e)))?;
    let mut params = typed_via.params.clone();
    params.retain(|p| {
        !matches!(
            p,
            Param::Rport(_) | Param::Received(_) | Param::Transport(_)
        )
    });
    params.push(Param::Transport(transport));
    params.push(Param::Received(Received::new(ip)));
    params.push(Param::Rport(Some(port)));
    // Rebuild the full Via value: the params Display carries the leading
    // ';' for each parameter, so it concatenates cleanly after host:port.
    let params_str = params
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join("");
    via.replace(format!("SIP/2.0/{transport} {}{}", typed_via.uri.host_with_port, params_str));
    let _ = UntypedVia;
    Ok(())
}

/// Record a frame's wire Call-ID on this connection for the drain-time
/// eviction. Every parsed frame in BOTH directions is attributed: WSS UAs
/// put a random domain in Contact (RFC 7118 §5.2), so frame sniffing is
/// the only way to tell which connection carries a dialog — a missed
/// attribution makes a call-carrying connection look idle and evictable.
fn note_call_owner(
    drain: Option<&Arc<DrainConns>>,
    conn_id: Option<u64>,
    sip_msg: &SipMessage,
) {
    if let (Some(drain), Some(conn_id)) = (drain, conn_id)
        && rides_invite_dialog(sip_msg)
        && let Some(call_id) = sip_msg.call_id_header().ok().map(|c| c.value().to_string())
    {
        drain.note_call(&call_id, conn_id);
    }
}

/// Whether a frame can carry an INVITE dialog: its CSeq method (the
/// request line's method, or a response's) is one of the methods that ride
/// a dialog INVITE created. A call that carries media without signaling
/// sends no frame to refresh its entry, so REGISTER/OPTIONS/presence churn
/// from other connections must not be allowed to push it out of the
/// bounded owner table (review 2026-12-14 #3: keepalive churn used to
/// evict silent live calls' attributions).
fn rides_invite_dialog(sip_msg: &SipMessage) -> bool {
    use rsipstack::sip::Method;
    sip_msg
        .cseq_header()
        .ok()
        .and_then(|cseq| cseq.value().split_whitespace().next_back())
        .and_then(|method| method.parse::<Method>().ok())
        .is_some_and(|method| {
            matches!(
                method,
                Method::Invite
                    | Method::Ack
                    | Method::Bye
                    | Method::Update
                    | Method::Info
                    | Method::PRack
                    | Method::Refer
            )
        })
}

/// The axum upgrade entry for the SIP WebSocket route (shared by the app's
/// router and the proxy tests, so the harness exercises the production gate
/// and per-connection token wiring).
///
/// A draining node accepts NO new connections: evicted clients would
/// reconnect here, re-register and be evicted again — a connect/evict loop
/// whose register/unregister event pairs storm the event consumers.
///
/// The upgrade installs a FRESH per-connection token (deliberately NOT a
/// child of the app token) instead of handing the shared app token to the
/// handler: the rolling handover cancels the app token at engage while
/// established calls are supposed to keep running on the predecessor, and
/// the drain-time eviction closes exactly one connection by cancelling that
/// fresh token — a child of the app token would hard-kill every in-flight
/// browser call at rolling engage (dev_1 2026-12-11), and sharing the app
/// token would kill every connection on the first eviction.
pub(crate) async fn sip_ws_upgrade(
    _app_token: CancellationToken,
    rolling: Option<std::sync::Arc<crate::rolling::RollingRuntime>>,
    drain: Option<Arc<DrainConns>>,
    endpoint_ref: EndpointInnerRef,
    client_addr: ClientAddr,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(code) = crate::shutdown::ws_upgrade_reject_code() {
        return (code, "draining").into_response();
    }
    let conn_token = CancellationToken::new();
    ws.protocols(["sip"]).on_upgrade(async move |socket| {
        sip_ws_handler(
            conn_token,
            client_addr,
            socket,
            endpoint_ref,
            rolling,
            drain,
        )
        .await
    })
}

pub async fn sip_ws_handler(
    token: CancellationToken,
    client_addr: ClientAddr,
    socket: WebSocket,
    endpoint_ref: EndpointInnerRef,
    rolling: Option<std::sync::Arc<crate::rolling::RollingRuntime>>,
    drain: Option<Arc<DrainConns>>,
) {
    let (mut ws_sink, mut ws_read) = socket.split();
    let (from_ws_tx, from_ws_rx) = mpsc::unbounded_channel();
    let (to_ws_tx, mut to_ws_rx) = mpsc::unbounded_channel();

    let transport_type = if client_addr.is_secure {
        rsipstack::sip::transport::Transport::Wss
    } else {
        rsipstack::sip::transport::Transport::Ws
    };
    let conn_kind: &'static str = if client_addr.is_secure { "Wss" } else { "Ws" };
    let local_addr = SipAddr {
        r#type: Some(transport_type),
        addr: client_addr.addr.into(),
    };
    let ws_token = token.child_token();
    let connection = match ChannelConnection::create_connection(
        from_ws_rx,
        to_ws_tx,
        local_addr.clone(),
        Some(ws_token.clone()),
    )
    .await
    {
        Ok(conn) => conn,
        Err(e) => {
            warn!(addr = %local_addr, "failed to create channel connection: {}", e);
            return;
        }
    };

    let sip_connection = SipConnection::Channel(connection.clone());
    info!(
        addr = %local_addr,
        "created WebSocket channel connection"
    );

    // Rolling handover: register the drain-time eviction close handle so
    // the predecessor can disconnect idle WS clients (they reconnect onto
    // the successor). Live-dialog conns are skipped by the eviction loop.
    //
    // ⚠️ Must cancel the HANDLER token (`token`), not the child `ws_token`:
    // only the parent is watched by the tail `select!` of this handler, and
    // nothing in the frame path (read loop / ChannelConnection / transport
    // layer) consumes `ws_token`. Cancelling the child silently kills future
    // transactions on this connection while the socket stays open — the
    // client sits on a half-open connection and every request it sends is
    // dropped without a reply (the 2026-12-11 dev_1 black-hole: AI outbound
    // INVITEs swallowed for the whole drain window after eviction).
    // Cancelling the parent fires the select! → cleanup guard → the WS
    // stream and TCP connection actually close, so the client reconnects.
    if let Some(r) = rolling.as_ref() {
        let handler_token_for_close = token.clone();
        let kind = conn_kind;
        let peer = client_addr.addr;
        r.register_real_close(
            kind,
            peer,
            std::sync::Arc::new(move || handler_token_for_close.cancel()),
        );
    }

    endpoint_ref
        .transport_layer
        .add_connection(sip_connection.clone());

    // Drain-time eviction handle: closing exactly ONE connection means
    // cancelling THIS token — the one the tail `select!` below watches.
    // Cancelling only the child `ws_token` instead leaves the socket
    // half-open, silently black-holing every later request on it (UPDATE /
    // BYE dropped without a reply, dev-1 2026-12-11).
    let conn_id = drain.as_ref().map(|d| d.register(token.clone()));

    // From here on, every exit path (client Close/EOF, ping failure, idle
    // timeout, token cancellation, handler future being dropped mid-flight,
    // panic unwind) runs the cleanup — the transport-table entry cannot
    // outlive this future. The guard is intentionally unused: it exists so
    // its Drop runs when this future ends.
    let _cleanup_guard = WsChannelCleanupGuard {
        endpoint: endpoint_ref.clone(),
        sip_connection: sip_connection.clone(),
        ws_token: ws_token.clone(),
        addr: local_addr.clone(),
        rolling: rolling.clone(),
        conn_kind,
        peer: client_addr.addr,
        drain: drain.clone(),
        conn_id,
    };

    const WS_PING_INTERVAL: Duration = Duration::from_secs(25);
    let local_addr_clone = local_addr.clone();
    let sip_connection_clone = sip_connection.clone();
    let drain_for_read = drain.clone();
    let read_from_websocket_loop = async move {
        let conn_id_for_read = conn_id;
        loop {
            // Bound the wait for the next inbound frame: a healthy client
            // answers our 25s pings with auto-pongs, so 90s of silence means
            // the connection is half-open — tear it down instead of pinning
            // the handler task (and the transport entry) for hours.
            let next_frame =
                tokio::time::timeout(WS_IDLE_TIMEOUT, ws_read.next()).await;
            match next_frame {
                Err(_elapsed) => {
                    debug!(
                        addr = %local_addr_clone,
                        idle_secs = WS_IDLE_TIMEOUT.as_secs(),
                        "WebSocket idle timeout, closing connection"
                    );
                    break;
                }
                Ok(None) => {
                    debug!(addr = %local_addr_clone, "WebSocket stream ended");
                    break;
                }
                Ok(Some(Err(e))) => {
                    debug!(addr = %local_addr_clone, "WebSocket read error: {}", e);
                    break;
                }
                Ok(Some(Ok(message))) => {
                    match message {
                        Message::Text(text) => {
                            let text = text.to_string();
                            // Scheme-lenient ingest (same contract as the UDP
                            // transport): legacy clients put bare host:port in
                            // the Request-Line; rsipstack 0.8 drops those.
                            // keep the raw text for the (TRACE) wire log — the
                            // parse buffer gets the scheme inserted in place
                            let mut bytes = text.clone().into_bytes();
                            let raw_len = bytes.len();
                            let len = crate::proxy::scheme_lenient_udp::normalize_scheme_less_request_uri(
                                &mut bytes,
                                raw_len,
                            );
                            match SipMessage::try_from(&bytes[..len]) {
                                Ok(sip_msg) => {
                                    // Full SIP dumps are extremely chatty on a
                                    // busy proxy; TRACE keeps them available
                                    // without flooding DEBUG.
                                    trace!(
                                        addr = %local_addr_clone,
                                        cseq = sip_msg.cseq_header().ok().map(|c| c.value()).unwrap_or_default(),
                                        raw_message = text,
                                        "WebSocket received"
                                    );
                                    // Record which connection carries this
                                    // Call-ID — the drain-time eviction needs
                                    // the attribution (RFC 7118 puts a random
                                    // domain in Contact, so the address of the
                                    // peer cannot be derived from the dialog).
                                    if let Some(rolling) = rolling.as_ref() {
                                        if let Some(call_id) = sip_msg
                                            .call_id_header()
                                            .ok()
                                            .map(|c| c.value().to_string())
                                        {
                                            rolling.register_call_owner(
                                                &call_id,
                                                conn_kind,
                                                client_addr.addr,
                                            );
                                        }
                                    }
                                    note_call_owner(
                                        drain_for_read.as_ref(),
                                        conn_id_for_read,
                                        &sip_msg,
                                    );
                                    let mut msg = sip_msg;
                                    if let Err(e) =
                                        force_channel_via_stamp(&mut msg, client_addr.addr, transport_type)
                                    {
                                        warn!(addr = %local_addr_clone, "error stamping via: {}", e);
                                        continue;
                                    }
                                    let msg = match SipConnection::update_msg_received(
                                        msg,
                                        client_addr.addr,
                                        transport_type,
                                    ) {
                                        Ok(msg) => msg,
                                        Err(e) => {
                                            warn!(addr = %local_addr_clone, "error updating SIP via: {}", e);
                                            continue;
                                        }
                                    };
                                    if let Err(e) = from_ws_tx.send(TransportEvent::Incoming(
                                        msg,
                                        sip_connection_clone.clone(),
                                        local_addr_clone.clone(),
                                    )) {
                                        warn!(addr = %local_addr_clone, "error forwarding message to transport: {}", e);
                                        break;
                                    }
                                }
                                Err(e) => {
                                    warn!(addr = %local_addr_clone, "error parsing SIP message from WebSocket: {}", e);
                                }
                            }
                        }
                        Message::Binary(bin) => {
                            let mut bin = bin.to_vec();
                            let raw_bin_len = bin.len();
                            let bin_len =
                                crate::proxy::scheme_lenient_udp::normalize_scheme_less_request_uri(
                                    &mut bin,
                                    raw_bin_len,
                                );
                            match SipMessage::try_from(&bin[..bin_len]) {
                            Ok(sip_msg) => {
                                debug!(
                                    addr = %local_addr_clone,
                                    "WebSocket received binary SIP message: \n{}",
                                    sip_msg.to_string()
                                );
                                note_call_owner(
                                    drain_for_read.as_ref(),
                                    conn_id_for_read,
                                    &sip_msg,
                                );
                                let msg = match SipConnection::update_msg_received(
                                    sip_msg,
                                    client_addr.addr,
                                    transport_type,
                                ) {
                                    Ok(msg) => msg,
                                    Err(e) => {
                                        warn!(addr = %local_addr_clone, "error updating binary SIP via: {}", e);
                                        continue;
                                    }
                                };
                                if let Err(e) = from_ws_tx.send(TransportEvent::Incoming(
                                    msg,
                                    sip_connection_clone.clone(),
                                    local_addr_clone.clone(),
                                )) {
                                    warn!(addr = %local_addr_clone, "error forwarding binary message to transport: {:?}", e);
                                    break;
                                }
                            }
                            Err(e) => {
                                warn!(addr = %local_addr_clone, "error parsing binary SIP message from WebSocket: {}", e);
                            }
                            }
                        },
                        Message::Close(_) => {
                            debug!(addr = %local_addr_clone, "WebSocket connection closed by client");
                            break;
                        }
                        // Activity timestamp refreshed above.  We do not respond
                        // to Ping here because `ws_sink` is owned by the write
                        // loop; tokio-tungstenite's default auto-pong handles
                        // it at the protocol level.
                        Message::Ping(_) => {}
                        Message::Pong(_) => {} // activity already tracked
                    }
                }
            }
        }
    };
    let local_addr_clone = local_addr.clone();
    let write_to_websocket_loop = async move {
        let drain_for_write = drain.clone();
        let conn_id_for_write = conn_id;
        let mut ping_ticker = tokio::time::interval(WS_PING_INTERVAL);
        ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                event = to_ws_rx.recv() => {
                    let Some(event) = event else { break; };
                    match event {
                        TransportEvent::Incoming(sip_msg, _, _) => {
                            // Attribute BEFORE writing: a dispatch INVITE to
                            // a WSS agent must mark its connection busy the
                            // moment the frame goes out, or the eviction
                            // sees an idle connection during the whole
                            // ring-until-first-response window.
                            note_call_owner(
                                drain_for_write.as_ref(),
                                conn_id_for_write,
                                &sip_msg,
                            );
                            let raw_message = sip_msg.to_string();
                            let cseq = sip_msg.cseq_header().ok();
                            trace!(
                                addr = %local_addr_clone,
                                cseq = cseq.map(|c| c.value()).unwrap_or_default(),
                                raw_message,
                                "ws forwarding ",
                            );
                            if let Err(e) = ws_sink.send(Message::Text(raw_message.into())).await {
                                warn!(
                                addr = %local_addr_clone, "error sending message to WebSocket: {}", e);
                                break;
                            }
                        }
                        TransportEvent::New(_) => {}
                        TransportEvent::Closed(_) => {
                            info!(addr = %local_addr_clone, "transport connection closed");
                            break;
                        }
                    }
                }
                _ = ping_ticker.tick() => {
                    if let Err(e) = ws_sink.send(Message::Ping(bytes::Bytes::new())).await {
                        warn!(addr = %local_addr_clone, "error sending WebSocket ping: {}", e);
                        break;
                    }
                }
            }
        }
    };

    select! {
        _ = token.cancelled() => {
            info!(addr = %local_addr, "WebSocket connection cancelled");
        }
        _ = read_from_websocket_loop => {
            info!(addr = %local_addr, "WebSocket read loop exited");
        }
        _ = write_to_websocket_loop => {
            info!(addr = %local_addr, "WebSocket write loop exited");
        }
    }
    // Cleanup is owned by `cleanup_guard` (Drop): it runs here on normal
    // completion as well as when the handler future is dropped mid-flight or
    // unwinds through a panic — the paths that used to skip this block and
    // leak the transport-table entry.
}

#[cfg(test)]
mod channel_cleanup_tests {
    use super::*;
    use rsipstack::transaction::endpoint::EndpointBuilder;
    use rsipstack::transport::TransportLayer;

    /// Regression test for the transport-connection table leak: every axum-WS
    /// session is bridged as a `SipConnection::Channel` and registered in the
    /// transport layer's connection table keyed by the peer address. When the
    /// socket ends, identity-based `remove_connection` MUST remove the entry.
    /// Upstream rsipstack 0.7.7 silently skips Channel connections in
    /// `retire_connection` (non-stream early return), which made
    /// `connections_count` grow with every WS session ever served; the local
    /// fork ([patch.crates-io]) includes Channel in identity-based removal.
    /// This test replays the exact add/cleanup sequence from
    /// `sip_ws_handler`.
    #[tokio::test]
    async fn channel_connection_removed_from_transport_table_on_cleanup() {
        let tl = TransportLayer::new(CancellationToken::new());

        // Same construction as sip_ws_handler: the peer addr (browser
        // ip:ephemeral-port) is what `add_connection` will use as the map key.
        let peer_addr = SipAddr {
            r#type: Some(transport_type_for_test()),
            addr: "203.0.113.7:54321"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
        };
        let (_from_ws_tx, from_ws_rx) = mpsc::unbounded_channel();
        let (to_ws_tx, _to_ws_rx) = mpsc::unbounded_channel();
        let connection = ChannelConnection::create_connection(
            from_ws_rx,
            to_ws_tx,
            peer_addr.clone(),
            None,
        )
        .await
        .unwrap();

        // Register — exactly what ws.rs does on every accepted WS session.
        tl.add_connection(SipConnection::Channel(connection.clone()));
        assert_eq!(tl.connections_count(), 1, "channel entry not tracked");

        // Cleanup — the fixed identity-based path (fork): only this
        // connection's entry is removed.
        tl.remove_connection(&SipConnection::Channel(connection));
        assert_eq!(
            tl.connections_count(),
            0,
            "channel entry leaked after remove_connection — transport table would grow unbounded"
        );
    }

    /// The reason identity-based removal is used instead of the deprecated
    /// address-scoped `del_connection`: when a new session reuses one remote
    /// ip:port (NAT port reuse), `add_connection` OVERWRITES the cached entry
    /// (connectionless slot, single handle per peer). The OLD connection's
    /// cleanup must then NOT evict the NEW one that replaced it — identity
    /// matching fails silently and the replacement survives. An
    /// address-scoped delete would tear the live replacement down.
    #[tokio::test]
    async fn channel_replacement_survives_stale_connection_cleanup() {
        let tl = TransportLayer::new(CancellationToken::new());
        let shared_addr = SipAddr {
            r#type: Some(transport_type_for_test()),
            addr: "198.51.100.9:5060"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
        };

        // Old session registers first.
        let (_from_tx_a, from_rx_a) = mpsc::unbounded_channel();
        let (to_tx_a, _to_rx_a) = mpsc::unbounded_channel();
        let old_conn = ChannelConnection::create_connection(
            from_rx_a,
            to_tx_a,
            shared_addr.clone(),
            None,
        )
        .await
        .unwrap();
        tl.add_connection(SipConnection::Channel(old_conn.clone()));
        assert_eq!(tl.connections_count(), 1);

        // NAT port reuse: a new session takes over the same remote ip:port.
        let (_from_tx_b, from_rx_b) = mpsc::unbounded_channel();
        let (to_tx_b, _to_rx_b) = mpsc::unbounded_channel();
        let new_conn = ChannelConnection::create_connection(
            from_rx_b,
            to_tx_b,
            shared_addr.clone(),
            None,
        )
        .await
        .unwrap();
        tl.add_connection(SipConnection::Channel(new_conn.clone()));
        // Connectionless slot: single handle per peer — the newcomer replaced
        // the old entry (still exactly one slot).
        assert_eq!(tl.connections_count(), 1);

        // The OLD session now ends and cleans up. Identity-based removal
        // must leave the replacement alone (an address-scoped delete would
        // evict it and blackhole the live session).
        tl.remove_connection(&SipConnection::Channel(old_conn));
        assert_eq!(
            tl.connections_count(),
            1,
            "stale connection cleanup must not evict its live replacement"
        );

        // The new session ends later: the slot is finally reclaimed.
        tl.remove_connection(&SipConnection::Channel(new_conn));
        assert_eq!(tl.connections_count(), 0);
    }

    fn transport_type_for_test() -> rsipstack::sip::transport::Transport {
        rsipstack::sip::transport::Transport::Ws
    }

    /// The handler future can be dropped mid-flight (hyper tears the
    /// connection task down on a client race, `nginx -s reload` kills worker
    /// connections in bulk): the `select!` at the tail of `sip_ws_handler`
    /// never completes and the pre-guard code skipped cleanup entirely. The
    /// guard's `Drop` must reclaim the transport-table entry on that path.
    #[tokio::test]
    async fn cleanup_guard_reclaims_entry_when_handler_future_is_dropped() {
        let endpoint = EndpointBuilder::new()
            .with_transport_layer(TransportLayer::new(CancellationToken::new()))
            .build();
        let tl = &endpoint.inner.transport_layer;
        let peer_addr = SipAddr {
            r#type: Some(transport_type_for_test()),
            addr: "203.0.113.7:54322"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
        };
        let (_from_ws_tx, from_ws_rx) = mpsc::unbounded_channel();
        let (to_ws_tx, _to_ws_rx) = mpsc::unbounded_channel();
        let connection = ChannelConnection::create_connection(
            from_ws_rx,
            to_ws_tx,
            peer_addr.clone(),
            None,
        )
        .await
        .unwrap();
        let sip_connection = SipConnection::Channel(connection);
        tl.add_connection(sip_connection.clone());
        assert_eq!(tl.connections_count(), 1);

        let token = CancellationToken::new();
        let ws_token = token.child_token();
        // Simulate the aborted handler: only the guard survives the drop.
        let guard = WsChannelCleanupGuard {
            endpoint: endpoint.inner.clone(),
            sip_connection: sip_connection.clone(),
            ws_token: ws_token.clone(),
            addr: peer_addr,
            rolling: None,
            conn_kind: "Ws",
            peer: "203.0.113.7:54323".parse().unwrap(),
            drain: None,
            conn_id: None,
        };
        drop(guard);

        assert_eq!(
            tl.connections_count(),
            0,
            "guard must reclaim the entry when the handler future is dropped"
        );
        assert!(
            ws_token.is_cancelled(),
            "guard must cancel the session token so flow affinity stops routing to it"
        );
    }

    /// Regression test for the premature-shutdown bug: rsipstack implements
    /// `Drop for TransportLayer` by cancelling the *shared* cancel token, and
    /// every clone shares the same `Arc<TransportLayerInner>`/token. A cleanup
    /// guard that owned a `TransportLayer` clone therefore tore down the whole
    /// SIP stack (all listeners and serve loops) the first time any WS session
    /// ended. The guard must reach the transport layer through the
    /// `EndpointInnerRef` (a plain `Arc` with no `Drop` side effects) instead:
    /// dropping it reclaims the table entry and cancels only the session
    /// token, while the shared transport token stays live.
    #[tokio::test]
    async fn cleanup_guard_does_not_cancel_shared_transport_token() {
        let token = CancellationToken::new();
        let endpoint = EndpointBuilder::new()
            .with_transport_layer(TransportLayer::new(token.clone()))
            .build();
        let tl = &endpoint.inner.transport_layer;

        let peer_addr = SipAddr {
            r#type: Some(transport_type_for_test()),
            addr: "203.0.113.7:54323"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
        };
        let (_from_ws_tx, from_ws_rx) = mpsc::unbounded_channel();
        let (to_ws_tx, _to_ws_rx) = mpsc::unbounded_channel();
        let connection = ChannelConnection::create_connection(
            from_ws_rx,
            to_ws_tx,
            peer_addr.clone(),
            None,
        )
        .await
        .unwrap();
        let sip_connection = SipConnection::Channel(connection);
        tl.add_connection(sip_connection.clone());
        assert_eq!(tl.connections_count(), 1);

        let ws_token = token.child_token();
        let guard = WsChannelCleanupGuard {
            endpoint: endpoint.inner.clone(),
            sip_connection,
            ws_token: ws_token.clone(),
            addr: peer_addr,
            rolling: None,
            conn_kind: "Ws",
            peer: "203.0.113.7:54323".parse().unwrap(),
            drain: None,
            conn_id: None,
        };
        drop(guard);

        assert!(
            !token.is_cancelled(),
            "guard drop cancelled the shared transport token — the whole SIP stack would shut down on the first WS session end"
        );
        assert_eq!(tl.connections_count(), 0);
        assert!(
            ws_token.is_cancelled(),
            "guard must still cancel the per-session token"
        );
    }

    /// Regression test for the drain-time eviction black-hole (2026-12-11
    /// dev_1): the rolling `close_fn` used to cancel only the child
    /// `ws_token`, which nothing in the frame path consumes — the tail
    /// `select!` of `sip_ws_handler` watches the *handler* token, so the
    /// WebSocket stayed open after eviction while every new transaction on
    /// the connection (a child of the cancelled `ws_token`) was dropped
    /// without a reply. Clients sat on a half-open connection for the whole
    /// drain window. The registered closer must cancel the handler token so
    /// the select! fires, the cleanup guard runs, and the TCP connection
    /// actually closes (the client then reconnects onto the successor).
    #[tokio::test]
    async fn eviction_close_fn_cancels_handler_token() {
        let token = CancellationToken::new();
        let ws_token = token.child_token();

        // Mirror the registration in sip_ws_handler (post-fix).
        let close_fn: std::sync::Arc<dyn Fn() + Send + Sync> = {
            let handler_token = token.clone();
            std::sync::Arc::new(move || handler_token.cancel())
        };
        close_fn();

        assert!(
            token.is_cancelled(),
            "close_fn must cancel the handler token — the tail select! of sip_ws_handler watches it; cancelling only the child leaves the socket open"
        );
        assert!(
            ws_token.is_cancelled(),
            "cancelling the handler token must also reach the session token"
        );
    }
}
