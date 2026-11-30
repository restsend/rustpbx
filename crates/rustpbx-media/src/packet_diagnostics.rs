//! Application-owned snapshots from existing RTP observers and transport stats.
//! Lower-level socket/decrypt/drop totals are not exposed by official rustrtc.
//! Vendor RTP observer callbacks report correlated transport errors.
use crate::leg::{Leg, LegInner};
use rustrtc::stats::StatsProvider;
use serde::Serialize;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize)]
pub struct LegPacketSnapshot {
    pub observed_unix_ms: u64,
    pub snapshot_scope: &'static str,
    pub leg_id: String,
    pub accepted_rtp: u64,
    pub pipeline_ingress: u64,
    /// Existing plaintext egress observation, before protect/socket submission.
    pub pipeline_egress: u64,
    pub recording_queue_drops: u64,
    pub advertised_addr: Option<String>,
    pub peer_advertised_addr: Option<String>,
    pub peer_state: String,
    pub ice_state: String,
    pub signaling_state: String,
    pub gated: bool,
    pub app_paused: bool,
    pub transceiver_directions: Vec<String>,
    pub egress_mode: crate::media_health::MediaEgressMode,
    /// Vendor stats retain their original meanings. In particular txPackets
    /// is not a completion total for the direct/deferred relay fast path.
    pub transport_stats: Vec<serde_json::Value>,
    pub unmeasured_boundaries: [&'static str; 3],
}
impl LegPacketSnapshot {
    pub(crate) fn capture(leg: &LegInner) -> Self {
        let tap = leg.stats();
        let mut transports = Vec::new();
        for transceiver in leg.pc().get_transceivers() {
            if let Some(transport) = transceiver.sender().and_then(|sender| sender.transport()) {
                if !transports
                    .iter()
                    .any(|existing| std::sync::Arc::ptr_eq(existing, &transport))
                {
                    transports.push(transport);
                }
            }
        }
        let transport_stats = transports
            .iter()
            .flat_map(|transport| match transport.ice_conn().collect() {
                Ok(entries) => entries
                    .into_iter()
                    .map(|entry| serde_json::json!(entry.values))
                    .collect(),
                Err(error) => {
                    vec![serde_json::json!({"unavailable": true, "error": error.to_string()})]
                }
            })
            .collect();
        Self {
            observed_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            snapshot_scope: "live",
            leg_id: leg.id().to_string(),
            accepted_rtp: leg.pc().received_rtp_packets(),
            pipeline_ingress: tap.ingress_packets,
            pipeline_egress: tap.egress_packets,
            recording_queue_drops: tap.recording_queue_drops,
            advertised_addr: leg.advertised_addr(),
            peer_advertised_addr: leg.peer_advertised_addr(),
            peer_state: format!("{:?}", *leg.pc().subscribe_peer_state().borrow()),
            ice_state: format!("{:?}", *leg.pc().subscribe_ice_connection_state().borrow()),
            signaling_state: format!("{:?}", leg.pc().signaling_state()),
            gated: leg.is_gated(),
            app_paused: leg
                .rtp_timeout_state()
                .app_paused
                .load(std::sync::atomic::Ordering::Relaxed),
            transceiver_directions: leg
                .pc()
                .get_transceivers()
                .into_iter()
                .map(|t| format!("{:?}", t.direction()))
                .collect(),
            egress_mode: if leg.egress_is_relay() {
                crate::media_health::MediaEgressMode::DirectRtpForwarding
            } else {
                crate::media_health::MediaEgressMode::PcmPacing
            },
            transport_stats,
            unmeasured_boundaries: [
                "raw_socket_reads",
                "socket_send_completion",
                "parse_decrypt_drop_totals",
            ],
        }
    }
}

struct TransportErrorDiagnostics {
    session_id: String,
    leg_id: String,
    interval: std::time::Duration,
    last_log: parking_lot::Mutex<[Option<Instant>; 4]>,
    dispatch: tracing::Dispatch,
}

impl TransportErrorDiagnostics {
    fn log(&self, index: usize, stage: &'static str, direction: &'static str) {
        let now = Instant::now();
        {
            let mut history = self.last_log.lock();
            let last = &mut history[index];
            if last.is_some_and(|previous| now.duration_since(previous) < self.interval) {
                return;
            }
            *last = Some(now);
        }
        tracing::dispatcher::with_default(&self.dispatch, || {
            tracing::info!(target: "rustpbx_media::packet_diagnostics", parent: None,
                session_id = %self.session_id, leg_id = %self.leg_id,
                direction, stage, "media.transport_error");
        });
    }
}

impl rustrtc::peer_connection::RtpObserver for TransportErrorDiagnostics {
    fn on_ingress_parse_error(&self, _source: std::net::SocketAddr, protected: bool) {
        let stage = if protected { "srtp_parse_failed" } else { "rtp_parse_failed" };
        self.log(usize::from(protected), stage, "peer_to_local");
    }

    fn on_relay_send_result(
        &self,
        _ssrc: u32,
        _payload_type: u8,
        outcome: rustrtc::peer_connection::RtpRelaySendOutcome,
    ) {
        if let rustrtc::peer_connection::RtpRelaySendOutcome::NotDelivered { deferred } = outcome {
            let stage = if deferred { "relay_deferred_send_failed" } else { "relay_send_rejected" };
            self.log(2 + usize::from(deferred), stage, "pbx_to_peer");
        }
    }
}

pub(crate) struct LegPacketDiagnostics {
    session_id: String,
    root_session_id: String,
    started: Instant,
    latest: Option<LegPacketSnapshot>,
}
impl LegPacketDiagnostics {
    pub(crate) fn finish(&mut self, leg: &LegInner) {
        if self.latest.is_some() {
            return;
        }
        let mut snapshot = LegPacketSnapshot::capture(leg);
        snapshot.snapshot_scope = "leg_stopping";
        tracing::info!(target: "rustpbx_media::packet_diagnostics",
            session_id = %self.session_id, root_session_id = %self.root_session_id,
            leg_id = %leg.id(), direction = "peer_to_pbx_and_pbx_to_peer", event = "final",
            elapsed_ms = self.started.elapsed().as_millis() as u64,
            lower_level_evidence = "rustrtc ICE/RTP logs; raw socket/decrypt/drop totals are unmeasured",
            snapshot = %serde_json::to_string(&snapshot).unwrap_or_default(), "media.packet_stages");
        self.latest = Some(snapshot);
    }
}
impl LegInner {
    pub(crate) fn start_packet_diagnostics(leg: &Leg, cfg: &crate::leg::LegConfig) {
        let Some(session_id) = cfg.call_id.clone().filter(|id| !id.is_empty()) else {
            return;
        };
        let root_session_id = cfg
            .root_session_id
            .clone()
            .unwrap_or_else(|| session_id.clone());
        tracing::info!(target: "rustpbx_media::packet_diagnostics",
            %session_id, %root_session_id, leg_id = %leg.id(),
            direction = "peer_to_pbx_and_pbx_to_peer", event = "initial",
            transport = ?cfg.transport, "media.packet_stages");
        leg.pc().add_observer(std::sync::Arc::new(TransportErrorDiagnostics {
            session_id: session_id.clone(),
            leg_id: leg.id().to_string(),
            interval: std::time::Duration::from_millis(cfg.quality_stats.log_interval_ms),
            last_log: parking_lot::Mutex::new([None; 4]),
            dispatch: tracing::dispatcher::get_default(Clone::clone),
        }));
        *leg.packet_diagnostics.lock() = Some(LegPacketDiagnostics {
            session_id,
            root_session_id,
            started: Instant::now(),
            latest: None,
        });
    }
    pub fn packet_diagnostic_snapshot(&self) -> Option<LegPacketSnapshot> {
        self.packet_diagnostics.lock().as_ref().map(|state| {
            state
                .latest
                .clone()
                .unwrap_or_else(|| LegPacketSnapshot::capture(self))
        })
    }
}
