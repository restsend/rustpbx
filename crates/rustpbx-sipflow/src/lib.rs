pub mod backend;
use std::io::Read;
pub mod config;
pub mod diag;
pub mod flusher;
pub mod perf;
pub mod protocol;
pub mod rtp_stats;
pub mod sdp_utils;
pub mod shard;
pub mod sqlite_metrics;
pub mod storage;
pub mod wav_utils;

use bytes::Bytes;
use serde::{Deserialize, Serialize};

pub use backend::{SipFlowBackend, create_backend};
pub use protocol::{MsgType, Packet, parse_packet};
pub use sdp_utils::{extract_call_id, extract_rtp_addr, extract_sdp};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum SipFlowMsgType {
    Sip,
    Rtp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SipFlowItem {
    pub timestamp: u64,
    #[serde(default)]
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg: Option<i32>,
    #[serde(default = "default_msg_type")]
    pub msg_type: SipFlowMsgType,
    #[serde(default)]
    pub src_addr: String,
    #[serde(default)]
    pub dst_addr: String,
    pub payload: Bytes,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SipFlowMediaStats {
    pub leg: i32,
    pub src: String,
    #[serde(default, alias = "count")]
    pub packet_count: usize,
    #[serde(default)]
    pub lost_packets: u64,
    #[serde(default)]
    pub expected_packets: u64,
    #[serde(default)]
    pub loss_percent: f64,
    #[serde(default)]
    pub jitter_ms: Option<f64>,
    #[serde(default)]
    pub ssrc: Option<u32>,
    #[serde(default)]
    pub payload_type: Option<u8>,
    #[serde(default)]
    pub clock_rate: Option<u32>,
}

/// RTP observations at the end of an occupied time bucket, not endpoint RTCP reports.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SipFlowQualityPoint {
    pub timestamp_micros: u64,
    pub bucket_start_micros: u64,
    pub leg: i32,
    pub src: String,
    pub dst: String,
    /// Captured remote endpoint; older recordings may have no socket address.
    pub peer_addr: Option<String>,
    pub ssrc: u32,
    pub payload_type: u8,
    pub clock_rate: Option<u32>,
    pub rtp_timestamp: u32,
    pub packet_count: usize,
    /// Captured RTP bytes in this bucket, including the RTP header.
    pub packet_bytes: usize,
    pub cumulative_packets: usize,
    /// Monotonic loss confirmed after the existing RTP reorder window.
    pub confirmed_lost_packets: u64,
    /// Gaps still recoverable by late packets; never reported as confirmed loss.
    pub pending_missing: usize,
    pub jitter_ms: Option<f64>,
}

fn default_msg_type() -> SipFlowMsgType {
    SipFlowMsgType::Sip
}

impl SipFlowItem {
}

pub struct SipFlowQuery {
}

impl SipFlowQuery {
    pub fn export_jsonl(flow: &[SipFlowItem]) -> String {
        flow.iter()
            .filter_map(|item| {
                // The storage layer is expected to hand out decompressed
                // payloads, but a corrupted record (concurrent-writer
                // overlap, partial write) arrives as opaque compressed or
                // binary bytes. Two guards keep the export readable:
                // 1. gzip/zstd payloads are decompressed here (idempotent
                //    defensive pass — see maybe_decompress_payload_bytes);
                // 2. anything still non-UTF-8 is exported base64-encoded
                //    with an explicit payload_encoding marker, so the
                //    consumer sees intact evidence instead of mojibake
                //    (field 2026-12-09: 3 of 10 rows of call bd0ai4 were
                //    unreadable U+FFFD soup in the OSS jsonl).
                let payload = maybe_decompress_payload_bytes(&item.payload);
                let (payload_field, encoding) = match std::str::from_utf8(&payload) {
                    Ok(text) => (text.to_string(), None),
                    Err(_) => (
                        base64_encode(&payload),
                        Some("base64".to_string()),
                    ),
                };
                let mut obj = serde_json::json!({
                    "timestamp": item.timestamp,
                    "seq": item.seq,
                    "leg": item.leg,
                    "msg_type": item.msg_type,
                    "src_addr": item.src_addr,
                    "dst_addr": item.dst_addr,
                    "payload": payload_field,
                });
                if let Some(enc) = encoding {
                    obj["payload_encoding"] = serde_json::Value::String(enc);
                }
                serde_json::to_string(&obj).ok()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Decompress gzip or zstd framed payloads; pass anything else through.
/// Mirrors the storage reader's decompression for defensive exports.
fn maybe_decompress_payload_bytes(buf: &[u8]) -> Vec<u8> {
    const GZIP: [u8; 2] = [0x1F, 0x8B];
    const ZSTD: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
    if buf.starts_with(&GZIP) {
        let mut out = Vec::new();
        if flate2::read::GzDecoder::new(buf).read_to_end(&mut out).is_ok() {
            return out;
        }
        return buf.to_vec();
    }
    if buf.starts_with(&ZSTD) {
        if let Ok(mut decoder) = ruzstd::decoding::StreamingDecoder::new(buf) {
            let mut out = Vec::new();
            if decoder.read_to_end(&mut out).is_ok() {
                return out;
            }
        }
        return buf.to_vec();
    }
    buf.to_vec()
}

fn base64_encode(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(data)
}

#[cfg(test)]
mod export_jsonl_tests {
    use super::*;
    use flate2::write::GzEncoder;
    use std::io::Write as _;

    fn item(payload: Bytes) -> SipFlowItem {
        SipFlowItem {
            timestamp: 1796811841827768,
            seq: 0,
            leg: None,
            msg_type: SipFlowMsgType::Sip,
            src_addr: "1.2.3.4:5060".into(),
            dst_addr: "5.6.7.8:5060".into(),
            payload,
        }
    }

    /// Field 2026-12-09 (call bd0ai4): three of ten rows in the exported
    /// sipflow jsonl were unreadable U+FFFD soup because the query layer
    /// handed back gzip payloads and export_jsonl ran them through
    /// from_utf8_lossy. A compressed payload must export as plain SIP text.
    #[test]
    fn export_jsonl_decompresses_gzip_payloads_instead_of_mojibake() {
        let sip = "SIP/2.0 200 OK\r\nVia: SIP/2.0/WSS x.invalid\r\n\r\nv=0\r\nm=audio 9 RTP/AVP 0\r\n";
        let mut gz = GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(sip.as_bytes()).unwrap();
        let compressed = Bytes::from(gz.finish().unwrap());
        assert!(compressed.starts_with(&[0x1F, 0x8B]), "fixture must be gzip");

        let jsonl = SipFlowQuery::export_jsonl(&[item(compressed)]);
        assert!(
            jsonl.contains("SIP/2.0 200 OK"),
            "exported payload must be readable SIP, got: {jsonl}"
        );
        assert!(
            !jsonl.contains('\u{FFFD}'),
            "exported payload must not contain replacement chars"
        );
    }

    /// A payload that is neither UTF-8 nor a known compression frame
    /// (corrupted record, e.g. concurrent-writer overlap) must be exported
    /// base64-encoded with an explicit payload_encoding marker — intact
    /// evidence beats mojibake.
    #[test]
    fn export_jsonl_marks_non_utf8_payloads_as_base64() {
        let binary = Bytes::from(vec![0xFF, 0x00, 0xC3, 0x28, 0xA5, 0x01]);
        let jsonl = SipFlowQuery::export_jsonl(&[item(binary)]);
        assert!(
            jsonl.contains("\"payload_encoding\":\"base64\""),
            "non-UTF-8 payload must be flagged base64, got: {jsonl}"
        );
        // Decoding the exported field round-trips to the original bytes.
        let parsed: serde_json::Value =
            serde_json::from_str(&jsonl).expect("jsonl line must parse");
        use base64::Engine as _;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(parsed["payload"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded, vec![0xFF, 0x00, 0xC3, 0x28, 0xA5, 0x01]);
    }

    /// Plain UTF-8 SIP payloads keep exporting verbatim with no encoding
    /// marker (no behavior change on the healthy path).
    #[test]
    fn export_jsonl_keeps_plain_text_payloads_untouched() {
        let sip = Bytes::from_static(b"SIP/2.0 100 Trying\r\n\r\n");
        let jsonl = SipFlowQuery::export_jsonl(&[item(sip)]);
        assert!(jsonl.contains("SIP/2.0 100 Trying"));
        assert!(!jsonl.contains("payload_encoding"));
    }
}
