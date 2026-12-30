use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use tracing::warn;

use crate::callrecord::{CallRecord, CallRecordSender, RecordEnqueuedAt, format_call_record};
use crate::config::CallRecordConfig;
use crate::utils::sanitize_id;

/// Pluggable sink for CDRs rejected when the primary bounded
/// `CallRecordManager` channel is full or closed.
///
/// Core provides [`LocalFileOverflowHandler`] (writes one `{YYYYMMDD}/{call_id}.json`
/// file directly, or through a bounded writer for async encryption). Addons such as
/// `wholesale` can override this via `Addon::call_record_overflow_handler`
/// (e.g. with a dedicated single-thread buffered JSONL writer).
pub trait CallRecordOverflowHandler: Send + Sync {
    fn on_overflow(&self, record: CallRecord);

    /// Flush any buffered overflow records to durable storage (called on
    /// `CallRecordManager` shutdown). Default is a no-op for handlers that
    /// write synchronously on every `on_overflow`.
    fn flush(&self) {}
}

/// Default core overflow handler: writes each rejected [`CallRecord`] directly
/// to `{fallback_dir}/{YYYYMMDD}/{call_id}.json` (matching `LocalCallRecordSaver`).
pub struct LocalFileOverflowHandler {
    root: String,
    encrypted: Option<mpsc::SyncSender<ArchiveJob>>,
}

const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(5);

enum ArchiveJob {
    Record(Box<CallRecord>),
    Flush(mpsc::Sender<()>),
}

impl LocalFileOverflowHandler {
    pub fn from_config(config: &CallRecordConfig) -> Option<Arc<Self>> {
        Some(Self::new(PathBuf::from(config.resolved_fallback_dir()?)))
    }

    pub fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            root: dir.to_string_lossy().into_owned(),
            encrypted: None,
        })
    }

    // The producer is synchronous, but cipher implementations may need a
    // Tokio reactor. Keep one bounded writer only when encryption is enabled.
    pub(super) fn configured(
        dir: PathBuf,
        cipher: Arc<dyn rustpbx_crypto::FieldCipher>,
        capacity: usize,
    ) -> std::io::Result<Arc<Self>> {
        let sink = Self::new(dir);
        if !cipher.is_enabled() {
            return Ok(sink);
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (tx, rx) = mpsc::sync_channel(capacity);
        let root = sink.root.clone();
        std::thread::Builder::new()
            .name("cdr-archive".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    match job {
                        ArchiveJob::Record(record) => {
                            let content = runtime.block_on(async {
                                tokio::time::timeout(
                                    ARCHIVE_TIMEOUT,
                                    super::format_call_record_ciphered(&record, cipher.as_ref()),
                                )
                                .await
                                .map_err(anyhow::Error::from)
                                .and_then(|result| result)
                            });
                            sink.write_record(&record, content);
                        }
                        ArchiveJob::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })?;
        Ok(Arc::new(Self {
            root,
            encrypted: Some(tx),
        }))
    }
}

/// Build a safe filename stem (without `.json`) for a local overflow CDR file.
///
/// - Applies `sanitize_id` and strips NUL bytes.
/// - Falls back to `"unknown"` when empty/whitespace-only.
/// - Truncates on a UTF-8 char boundary to at most 200 bytes so appending
///   `_{n}.json` on conflict never exceeds `NAME_MAX` (255 bytes).
fn overflow_file_stem(call_id: &str) -> String {
    const MAX_STEM_BYTES: usize = 200;
    let sanitized: String = sanitize_id(call_id)
        .chars()
        .map(|c| if c == '\0' { '_' } else { c })
        .collect();
    let trimmed = sanitized.trim();
    if trimmed.is_empty() {
        return "unknown".to_string();
    }
    if trimmed.len() <= MAX_STEM_BYTES {
        return trimmed.to_string();
    }
    let mut end = MAX_STEM_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = trimmed[..end].trim();
    if truncated.is_empty() {
        "unknown".to_string()
    } else {
        truncated.to_string()
    }
}

impl CallRecordOverflowHandler for LocalFileOverflowHandler {
    fn on_overflow(&self, mut record: CallRecord) {
        // Release runtime guards immediately. Only ownership survives archival.
        record.extensions = super::cloned_row_ownership(&record.extensions);
        if let Some(tx) = &self.encrypted {
            if let Err(error) = tx.try_send(ArchiveJob::Record(Box::new(record))) {
                crate::metrics::cdr::fallback_failed(1, "write_error");
                if let mpsc::TrySendError::Full(ArchiveJob::Record(record))
                | mpsc::TrySendError::Disconnected(ArchiveJob::Record(record)) = error
                {
                    warn!(call_id = %record.call_id, session_id = ?record.session_id,
                          "CDR archive writer full or disconnected, record not archived");
                }
            }
        } else {
            self.write_record(&record, format_call_record(&record));
        }
    }

    fn flush(&self) {
        if let Some(tx) = &self.encrypted {
            let (done, wait) = mpsc::channel();
            let deadline = Instant::now() + ARCHIVE_TIMEOUT;
            let mut job = ArchiveJob::Flush(done);
            loop {
                match tx.try_send(job) {
                    Ok(()) => {
                        if wait
                            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                            .is_ok()
                        {
                            return;
                        }
                        break;
                    }
                    Err(mpsc::TrySendError::Full(pending)) if Instant::now() < deadline => {
                        job = pending;
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            warn!("CDR archive flush did not complete before shutdown");
        }
    }
}

impl LocalFileOverflowHandler {
    fn write_record(&self, record: &CallRecord, content: anyhow::Result<String>) {
        let content = match content {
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

        let trimmed_root = self.root.trim_end_matches('/');
        let date_dir = if trimmed_root.is_empty() {
            PathBuf::new()
        } else {
            PathBuf::from(trimmed_root).join(record.start_time.format("%Y%m%d").to_string())
        };

        if !date_dir.as_os_str().is_empty() {
            if let Err(err) = std::fs::create_dir_all(&date_dir) {
                crate::metrics::cdr::fallback_failed(1, "write_error");
                warn!(
                    call_id = %record.call_id,
                    path = %date_dir.display(),
                    error = %err,
                    "CDR overflow failed to create directory"
                );
                return;
            }
        }

        const MAX_CONFLICT_ATTEMPTS: u32 = 10_000;
        let stem = overflow_file_stem(&record.call_id);
        // Preserve the peer fragment for diagnosis, outside the replay
        // namespace. Only the minting session can create the canonical row.
        let suffix = if record.owns_cdr_row() {
            "json"
        } else {
            "carried"
        };
        let mut opened = None;
        for attempt in 0..=MAX_CONFLICT_ATTEMPTS {
            let file_name = if attempt == 0 {
                format!("{stem}.{suffix}")
            } else {
                format!("{stem}_{attempt}.{suffix}")
            };
            let path = date_dir.join(file_name);
            let mut options = std::fs::OpenOptions::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.write(true).create_new(true).open(&path) {
                Ok(file) => {
                    opened = Some((file, path));
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    crate::metrics::cdr::fallback_failed(1, "write_error");
                    warn!(
                        call_id = %record.call_id,
                        path = %path.display(),
                        error = %err,
                        "CDR overflow failed to create local file"
                    );
                    return;
                }
            }
        }

        let Some((mut file, path)) = opened else {
            crate::metrics::cdr::fallback_failed(1, "write_error");
            warn!(
                call_id = %record.call_id,
                stem = %stem,
                "CDR overflow exhausted filename conflict retries"
            );
            return;
        };

        match file.write_all(content.as_bytes()) {
            Ok(()) => crate::metrics::cdr::fallback_written(1),
            Err(err) => {
                crate::metrics::cdr::fallback_failed(1, "write_error");
                warn!(
                    call_id = %record.call_id,
                    path = %path.display(),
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
        Err(tokio::sync::mpsc::error::TrySendError::Full(mut rec)) => {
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
                crate::callrecord::stamp_node_identity(&mut rec);
                handler.on_overflow(rec);
            }
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(mut rec)) => {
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
                crate::callrecord::stamp_node_identity(&mut rec);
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

    #[test]
    fn stalled_archive_does_not_block_the_call_producer() {
        let (tx, rx) = mpsc::sync_channel(1);
        let sink = LocalFileOverflowHandler {
            root: String::new(),
            encrypted: Some(tx),
        };
        sink.on_overflow(sample_record("queued"));
        let (sent, received) = mpsc::channel();
        let producer = std::thread::spawn(move || {
            sink.on_overflow(sample_record("rejected"));
            let _ = sent.send(());
        });
        let result = received.recv_timeout(std::time::Duration::from_secs(1));
        drop(rx);
        producer.join().unwrap();
        result.expect("full archive blocked the producer");
    }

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

    #[test]
    fn filename_conflict_appends_numeric_suffix_without_overwrite() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let handler = LocalFileOverflowHandler::new(tmp.path().to_path_buf());
        let (tx, _rx) = tokio::sync::mpsc::channel::<CallRecord>(1);
        tx.try_send(sample_record("queued-1")).unwrap();

        // "call:1", "call/1", and "call.1" all sanitize to "call_1".
        send_call_record(&tx, Some(handler.as_ref()), sample_record("call:1"));
        send_call_record(&tx, Some(handler.as_ref()), sample_record("call/1"));
        send_call_record(&tx, Some(handler.as_ref()), sample_record("call.1"));

        let dir = tmp.path().join("20261202");
        let p0: CallRecord =
            serde_json::from_str(&std::fs::read_to_string(dir.join("call_1.json")).unwrap())
                .unwrap();
        let p1: CallRecord =
            serde_json::from_str(&std::fs::read_to_string(dir.join("call_1_1.json")).unwrap())
                .unwrap();
        let p2: CallRecord =
            serde_json::from_str(&std::fs::read_to_string(dir.join("call_1_2.json")).unwrap())
                .unwrap();

        assert_eq!(p0.call_id, "call:1");
        assert_eq!(p1.call_id, "call/1");
        assert_eq!(p2.call_id, "call.1");
    }

    #[test]
    fn empty_and_overlong_call_ids_are_handled_safely() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let handler = LocalFileOverflowHandler::new(tmp.path().to_path_buf());
        let (tx, _rx) = tokio::sync::mpsc::channel::<CallRecord>(1);
        tx.try_send(sample_record("queued-1")).unwrap();

        // Empty and whitespace-only call_ids fall back to "unknown" with conflict suffixing.
        send_call_record(&tx, Some(handler.as_ref()), sample_record(""));
        send_call_record(&tx, Some(handler.as_ref()), sample_record("   "));

        let dir = tmp.path().join("20261202");
        let u0: CallRecord =
            serde_json::from_str(&std::fs::read_to_string(dir.join("unknown.json")).unwrap())
                .unwrap();
        let u1: CallRecord =
            serde_json::from_str(&std::fs::read_to_string(dir.join("unknown_1.json")).unwrap())
                .unwrap();
        assert_eq!(u0.call_id, "");
        assert_eq!(u1.call_id, "   ");

        // >255-byte ASCII call_id is truncated safely (no ENAMETOOLONG), JSON preserves full call_id.
        let long_ascii = "x".repeat(300);
        send_call_record(&tx, Some(handler.as_ref()), sample_record(&long_ascii));
        let ascii_path = dir.join(format!("{}.json", "x".repeat(200)));
        let parsed_ascii: CallRecord =
            serde_json::from_str(&std::fs::read_to_string(&ascii_path).unwrap()).unwrap();
        assert_eq!(parsed_ascii.call_id, long_ascii);

        // >255-byte multi-byte UTF-8 call_id truncates on a valid char boundary.
        let long_utf8 = "电".repeat(100); // 300 bytes (3 bytes/char)
        send_call_record(&tx, Some(handler.as_ref()), sample_record(&long_utf8));
        let expected_utf8_stem = "电".repeat(66); // 198 bytes <= 200
        let utf8_path = dir.join(format!("{expected_utf8_stem}.json"));
        let parsed_utf8: CallRecord =
            serde_json::from_str(&std::fs::read_to_string(&utf8_path).unwrap()).unwrap();
        assert_eq!(parsed_utf8.call_id, long_utf8);
    }

    #[tokio::test]
    async fn concurrent_filename_collisions_preserve_all_records() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let handler = LocalFileOverflowHandler::new(tmp.path().to_path_buf());
        let (tx, _rx) = tokio::sync::mpsc::channel::<CallRecord>(1);
        tx.try_send(sample_record("queued-1")).unwrap();

        let mut handles = Vec::new();
        for _ in 0..8 {
            let tx = tx.clone();
            let handler = handler.clone();
            handles.push(tokio::spawn(async move {
                send_call_record(&tx, Some(handler.as_ref()), sample_record("same-id"));
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        let dir = tmp.path().join("20261202");
        let files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 8);
        for path in files {
            let parsed: CallRecord =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(parsed.call_id, "same-id");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_timeout_drains_remaining_queued_records_to_overflow_and_flushes() {
        use crate::callrecord::{CallRecordHook, CallRecordManagerBuilder};
        use crate::config::{CallRecordConfig, CallRecordStorageConfig};
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio_util::sync::CancellationToken;

        struct SlowHook;
        #[async_trait::async_trait]
        impl CallRecordHook for SlowHook {
            async fn on_record_enrich(&self, _records: &mut [CallRecord]) -> anyhow::Result<()> {
                std::future::pending::<()>().await;
                Ok(())
            }
        }

        struct RecordingOverflow {
            records: Mutex<Vec<CallRecord>>,
            flushes: AtomicUsize,
        }
        impl CallRecordOverflowHandler for RecordingOverflow {
            fn on_overflow(&self, record: CallRecord) {
                self.records.lock().unwrap().push(record);
            }
            fn flush(&self) {
                self.flushes.fetch_add(1, Ordering::SeqCst);
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let primary_dir = tmp.path().join("primary");
        let cancel = CancellationToken::new();
        let overflow = Arc::new(RecordingOverflow {
            records: Mutex::new(Vec::new()),
            flushes: AtomicUsize::new(0),
        });

        let mut manager = CallRecordManagerBuilder::new()
            .with_cancel_token(cancel.clone())
            .with_config(CallRecordConfig {
                channel_capacity: 4,
                batch_size: 1,
                track_queue_latency: false,
                fallback_replay_interval_secs: 0,
                fallback_replay_batch: 1,
                fallback_dir: None,
                storage: CallRecordStorageConfig::Local {
                    root: primary_dir.to_string_lossy().into_owned(),
                },
            })
            .with_hook(Box::new(SlowHook))
            .with_overflow_handler(overflow.clone())
            .build()
            .await
            .unwrap();

        let sender = manager.sender.clone();
        let serve_handle = tokio::spawn(async move {
            manager.serve().await;
        });

        let all_ids = ["sd-1", "sd-2", "sd-3", "sd-4"];
        for id in all_ids {
            send_call_record(&sender, Some(overflow.as_ref()), sample_record(id));
        }

        tokio::task::yield_now().await;
        assert_eq!(sender.capacity(), 1, "first record is in flight");
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(6), serve_handle)
            .await
            .expect("serve did not exit after shutdown timeout")
            .unwrap();
        drop(sender);

        let primary_ids: Vec<&str> = all_ids
            .iter()
            .copied()
            .filter(|id| primary_dir.join(format!("20261202/{id}.json")).exists())
            .collect();
        let overflow_records = overflow.records.lock().unwrap();
        let overflow_ids: Vec<String> = overflow_records.iter().map(|r| r.call_id.clone()).collect();
        for rec in overflow_records.iter() {
            let meta = rec
                .details
                .metadata
                .as_ref()
                .expect("shutdown-drained overflow record should have metadata");
            assert!(
                meta.get("self_ip")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty()),
                "self_ip must be stamped on shutdown-drained overflow record"
            );
            assert!(
                meta.get("hostname")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty()),
                "hostname must be stamped on shutdown-drained overflow record"
            );
        }

        assert!(
            primary_ids.len() < all_ids.len(),
            "expected shutdown timeout before draining all records, got primary={primary_ids:?}"
        );
        assert!(
            !overflow_ids.is_empty(),
            "expected remaining queued records to drain to overflow on shutdown timeout"
        );
        assert_eq!(
            primary_ids.len() + overflow_ids.len(),
            all_ids.len(),
            "no records should be lost: primary={primary_ids:?}, overflow={overflow_ids:?}"
        );
        assert_eq!(
            overflow.flushes.load(Ordering::SeqCst),
            1,
            "overflow.flush() must be called once before serve() exits"
        );
    }

    #[test]
    fn overflowed_records_have_node_identity_stamped() {
        struct Capture(std::sync::Mutex<Vec<CallRecord>>);
        impl CallRecordOverflowHandler for Capture {
            fn on_overflow(&self, record: CallRecord) {
                self.0.lock().unwrap().push(record);
            }
        }

        let handler = Capture(std::sync::Mutex::new(Vec::new()));

        // Full channel path
        let (tx_full, _rx_full) = tokio::sync::mpsc::channel::<CallRecord>(1);
        tx_full.try_send(sample_record("queued-1")).unwrap();
        send_call_record(&tx_full, Some(&handler), sample_record("overflow-full"));

        // Closed channel path
        let (tx_closed, rx_closed) = tokio::sync::mpsc::channel::<CallRecord>(1);
        drop(rx_closed);
        send_call_record(&tx_closed, Some(&handler), sample_record("overflow-closed"));

        let captured = handler.0.lock().unwrap();
        assert_eq!(captured.len(), 2);
        for rec in captured.iter() {
            let meta = rec
                .details
                .metadata
                .as_ref()
                .expect("overflowed record should have metadata");
            assert!(
                meta.get("self_ip")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty()),
                "self_ip must be stamped on {}",
                rec.call_id
            );
            assert!(
                meta.get("hostname")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty()),
                "hostname must be stamped on {}",
                rec.call_id
            );
        }
    }
}
