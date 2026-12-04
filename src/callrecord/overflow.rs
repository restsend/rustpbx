use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use tracing::warn;

use crate::callrecord::{
    CallRecord, CallRecordSender, RecordEnqueuedAt, format_call_record, format_file_name,
};
use crate::config::CallRecordConfig;

/// Pluggable sink for CDRs rejected when the primary bounded
/// `CallRecordManager` channel is full or closed.
///
/// Core provides [`LocalFileOverflowHandler`] (writes one `{YYYYMMDD}/{call_id}.json`
/// file directly on reject, with no extra thread or channel). Addons such as
/// `wholesale` can override this via `Addon::call_record_overflow_handler`
/// (e.g. with a dedicated single-thread buffered JSONL writer).
pub trait CallRecordOverflowHandler: Send + Sync {
    fn on_overflow(&self, record: CallRecord);
}

/// Default core overflow handler: writes each rejected [`CallRecord`] directly
/// to `{fallback_dir}/{YYYYMMDD}/{call_id}.json` (matching `LocalCallRecordSaver`).
pub struct LocalFileOverflowHandler {
    root: String,
}

impl LocalFileOverflowHandler {
    pub fn from_config(config: &CallRecordConfig) -> Option<Arc<Self>> {
        let dir = config
            .fallback_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        Some(Self::new(PathBuf::from(dir)))
    }

    pub fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            root: dir.to_string_lossy().into_owned(),
        })
    }
}

impl CallRecordOverflowHandler for LocalFileOverflowHandler {
    fn on_overflow(&self, mut record: CallRecord) {
        // Drop non-serializable extensions (e.g. `RwiCallRecordGuard`) before writing.
        record.extensions.clear();

        let file_name = format_file_name(&self.root, &record);
        let content = match format_call_record(&record) {
            Ok(c) => c,
            Err(err) => {
                crate::metrics::cdr::fallback_failed(1, "serialize_error");
                warn!(
                    call_id = %record.call_id,
                    error = %err,
                    "CDR overflow failed to serialize record"
                );
                return;
            }
        };

        let path = Path::new(&file_name);
        if let Some(parent) = path.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                crate::metrics::cdr::fallback_failed(1, "write_error");
                warn!(
                    call_id = %record.call_id,
                    path = %file_name,
                    error = %err,
                    "CDR overflow failed to create directory"
                );
                return;
            }
        }

        match std::fs::write(path, content.as_bytes()) {
            Ok(()) => crate::metrics::cdr::fallback_written(1),
            Err(err) => {
                crate::metrics::cdr::fallback_failed(1, "write_error");
                warn!(
                    call_id = %record.call_id,
                    path = %file_name,
                    error = %err,
                    "CDR overflow failed to write local file"
                );
            }
        }
    }
}

/// Shared non-blocking send helper used by every CDR producer (`CallReporter`,
/// RWI originate cleanup, etc.).
pub fn send_call_record(
    sender: &CallRecordSender,
    overflow: Option<&dyn CallRecordOverflowHandler>,
    mut record: CallRecord,
) {
    record.extensions.insert(RecordEnqueuedAt(Instant::now()));
    match sender.try_send(record) {
        Ok(()) => crate::metrics::cdr::enqueued(),
        Err(tokio::sync::mpsc::error::TrySendError::Full(rec)) => {
            crate::metrics::cdr::dropped();
            warn!(
                call_id = %rec.call_id,
                session_id = ?rec.session_id,
                status_code = rec.status_code,
                hangup_reason = ?rec.hangup_reason,
                overflow_handler = overflow.is_some(),
                "call record channel full; dropping record to bound memory"
            );
            if let Some(handler) = overflow {
                handler.on_overflow(rec);
            }
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(rec)) => {
            crate::metrics::cdr::dropped();
            warn!(
                call_id = %rec.call_id,
                session_id = ?rec.session_id,
                status_code = rec.status_code,
                hangup_reason = ?rec.hangup_reason,
                overflow_handler = overflow.is_some(),
                "call record channel closed; dropping record"
            );
            if let Some(handler) = overflow {
                handler.on_overflow(rec);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::callrecord::CallDetails;
    use chrono::TimeZone;

    fn sample_record(call_id: &str) -> CallRecord {
        let start = chrono::Utc.with_ymd_and_hms(2026, 12, 2, 12, 30, 0).unwrap();
        CallRecord {
            call_id: call_id.to_string(),
            session_id: Some(call_id.to_string()),
            start_time: start,
            end_time: start + chrono::Duration::seconds(42),
            caller: "1001".to_string(),
            callee: "8613800138000".to_string(),
            status_code: 200,
            details: CallDetails {
                direction: "outbound".to_string(),
                status: "completed".to_string(),
                caller_peer: Some("10.0.0.12:5060".to_string()),
                callee_peer: Some("10.0.0.99:5060".to_string()),
                sip_trunk_id: Some(11),
                outbound_sip_trunk_id: Some(22),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn default_overflow_handler_writes_per_call_json_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let handler = LocalFileOverflowHandler::new(tmp.path().to_path_buf());

        let (tx, _rx) = tokio::sync::mpsc::channel::<CallRecord>(1);
        tx.try_send(sample_record("queued-1")).unwrap();

        send_call_record(&tx, Some(handler.as_ref()), sample_record("overflow-1"));

        let path = tmp.path().join("20261202").join("overflow-1.json");
        let content = std::fs::read_to_string(&path).expect("per-call json file written");
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(parsed["callId"], "overflow-1");
        assert_eq!(parsed["callerPeer"], "10.0.0.12:5060");
        assert_eq!(parsed["outboundSipTrunkId"], 22);
    }

    #[test]
    fn custom_overflow_handler_receives_extensions() {
        struct CaptureExt(std::sync::Mutex<Vec<u32>>);
        impl CallRecordOverflowHandler for CaptureExt {
            fn on_overflow(&self, record: CallRecord) {
                if let Some(&v) = record.extensions.get::<u32>() {
                    self.0.lock().unwrap().push(v);
                }
            }
        }

        let handler = CaptureExt(std::sync::Mutex::new(Vec::new()));
        let (tx, _rx) = tokio::sync::mpsc::channel::<CallRecord>(1);
        tx.try_send(sample_record("queued-1")).unwrap();

        let mut rec = sample_record("ext-1");
        rec.extensions.insert(42u32);
        send_call_record(&tx, Some(&handler), rec);

        assert_eq!(*handler.0.lock().unwrap(), vec![42]);
    }
}
