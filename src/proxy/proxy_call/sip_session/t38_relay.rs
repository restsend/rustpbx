//! Mode-B T.38 UDPTL relay (DEC-6): when a trunk enables `t38_relay`, the
//! `m=image` UDPTL m-lines of both anchored legs terminate on PBX-owned relay
//! sockets; datagrams are pumped between the far ends so the T.30 session
//! runs end to end through the PBX. The relay is datagram-level: no IFP or
//! T.30 state lives here, so either endpoint's retransmission/redundancy
//! behavior stays authoritative for its own side.
//!
//! Lifecycle: the caller-side socket is created when the caller's anchored
//! answer carries an image m-line; the callee-side socket when the re-INVITE
//! offer toward the callee is rewritten. The pump task spawns once both
//! sockets exist and is aborted on session cleanup.

use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;

/// One side of the relay: the socket whose address is advertised to that
/// leg's far end in the SDP, plus the far end's address learned from the
/// first datagram (refreshed on source change — NAT rebinds move it).
struct RelaySide {
    socket: Arc<UdpSocket>,
    peer: parking_lot::Mutex<Option<SocketAddr>>,
}

impl RelaySide {
    async fn new(bind_ip: std::net::IpAddr) -> anyhow::Result<Self> {
        let socket = Arc::new(UdpSocket::bind((bind_ip, 0)).await?);
        Ok(Self {
            socket,
            peer: parking_lot::Mutex::new(None),
        })
    }

    fn advertised_port(&self) -> u16 {
        self.socket.local_addr().map(|a| a.port()).unwrap_or(0)
    }
}

/// Both relay sides plus the pump task's cancellation handle.
pub(crate) struct T38Relay {
    caller: Arc<RelaySide>,
    callee: Arc<RelaySide>,
    cancel: CancellationToken,
}

impl T38Relay {
    /// Create the relay pair on `bind_ip` and spawn the pump. The task dies
    /// with `cancel` (session cleanup) or when either socket is closed.
    pub(crate) async fn new(
        bind_ip: std::net::IpAddr,
        cancel: CancellationToken,
    ) -> anyhow::Result<Self> {
        let caller = Arc::new(RelaySide::new(bind_ip).await?);
        let callee = Arc::new(RelaySide::new(bind_ip).await?);
        let pump = tokio::spawn(pump_loop(caller.clone(), callee.clone(), cancel.clone()));
        let _ = pump;
        Ok(Self {
            caller,
            callee,
            cancel,
        })
    }

    /// Get-or-create: acquires the relay on the existing slot (Option in the
    /// session's media state) so every rewrite in one call shares the pair.
    pub(crate) async fn acquire(
        slot: &mut Option<Arc<T38Relay>>,
        cancel: CancellationToken,
        bind_ip: Option<&str>,
    ) -> anyhow::Result<Arc<T38Relay>> {
        if let Some(relay) = slot {
            return Ok(relay.clone());
        }
        let ip = bind_ip
            .and_then(|ip| ip.parse().ok())
            .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
        let relay = Arc::new(Self::new(ip, cancel).await?);
        *slot = Some(relay.clone());
        Ok(relay)
    }

    pub(crate) fn caller_port(&self) -> u16 {
        self.caller.advertised_port()
    }

    pub(crate) fn callee_port(&self) -> u16 {
        self.callee.advertised_port()
    }

    pub(crate) fn abort(&self) {
        self.cancel.cancel();
    }
}

async fn pump_loop(
    caller: Arc<RelaySide>,
    callee: Arc<RelaySide>,
    cancel: CancellationToken,
) {
    let mut caller_buf = vec![0u8; 2048];
    let mut callee_buf = vec![0u8; 2048];
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            received = caller.socket.recv_from(&mut caller_buf) => {
                match received {
                    Ok((len, source)) => {
                        let target = {
                            *caller.peer.lock() = Some(source);
                            callee.peer.lock().clone()
                        };
                        if let Some(peer) = target {
                            let _ = callee
                                .socket
                                .send_to(&caller_buf[..len], peer)
                                .await;
                        }
                    }
                    Err(error) => {
                        tracing::debug!(%error, "t38 relay caller socket error");
                        return;
                    }
                }
            }
            received = callee.socket.recv_from(&mut callee_buf) => {
                match received {
                    Ok((len, source)) => {
                        let target = {
                            *callee.peer.lock() = Some(source);
                            caller.peer.lock().clone()
                        };
                        if let Some(peer) = target {
                            let _ = caller
                                .socket
                                .send_to(&callee_buf[..len], peer)
                                .await;
                        }
                    }
                    Err(error) => {
                        tracing::debug!(%error, "t38 relay callee socket error");
                        return;
                    }
                }
            }
        }
    }
}
