use crate::{
    config::{
        CallRecordConfig, CallRecordStorageConfig, DEFAULT_CALL_RECORD_BATCH_SIZE,
        DEFAULT_CALL_RECORD_CHANNEL_CAPACITY,
    },
    utils::sanitize_id,
};
use anyhow::Result;
use chrono::Utc;
use futures::future::try_join_all;
use rustpbx_models::DatabasePoolConfig;
use sea_orm::{
    ConnectionTrait, DatabaseConnection,
    prelude::DateTimeUtc,
    sea_query::{Alias, Query},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    future::{Future, pending},
    path::Path,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    fs::{self, File},
    io::AsyncWriteExt,
    time::sleep,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

pub mod database;
pub mod fallback_replay;
pub mod overflow;
pub mod recording_artifacts;
pub mod recording_upload;
pub mod sipflow;
pub mod sipflow_remote_upload;
pub mod sipflow_upload;
pub mod storage;
pub use overflow::{CallRecordOverflowHandler, LocalFileOverflowHandler, send_call_record};
#[cfg(test)]
mod tests;

pub use recording_artifacts::{
    ActiveRecording, RecordingSegment, RecordingSource, RecordingSubdir, UploadFailedMarker,
    is_direct_child_of_root, local_archive_path, predicted_archive_path, segmented_wav_path,
    upload_failed_marker_path, write_upload_failed_marker_ex,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CallRecordEventType {
    Event,
    Command,
    Sip,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallRecordEvent {
    pub r#type: CallRecordEventType,
    pub timestamp: u64,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallRecordStats {
    pub backlog: usize,
    pub processed: u64,
    pub failed: u64,
    pub avg: f64,
}

impl Default for CallRecordStats {
    fn default() -> Self {
        Self::new()
    }
}

impl CallRecordStats {
    pub fn new() -> Self {
        Self {
            backlog: 0,
            processed: 0,
            failed: 0,
            avg: 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[serde_with::skip_serializing_none]
pub struct CallDetails {
    pub direction: String,
    pub status: String,
    pub from_number: Option<String>,
    pub to_number: Option<String>,
    pub caller_name: Option<String>,
    pub agent_name: Option<String>,
    pub queue: Option<String>,
    pub department_id: Option<i64>,
    pub extension_id: Option<i64>,
    pub sip_trunk_id: Option<i64>,
    pub outbound_sip_trunk_id: Option<i64>,
    pub route_id: Option<i64>,
    pub sip_gateway: Option<String>,
    /// A-leg (caller side) SIP peer `ip:port` — the transport source of the
    /// inbound INVITE. Serialized as `callerPeer`.
    pub caller_peer: Option<String>,
    /// B-leg (callee side) SIP destination `ip:port` — where the outbound
    /// INVITE was sent. Serialized as `calleePeer`. Not populated for RWI
    /// originates (PBX-initiated, no inbound leg pairing at report time).
    pub callee_peer: Option<String>,
    pub recording_url: Option<String>,
    pub recording_duration_secs: Option<i32>,
    pub has_transcript: bool,
    pub transcript_status: Option<String>,
    pub transcript_language: Option<String>,
    pub tags: Option<Value>,

    #[serde(default)]
    pub rewrite: CallRecordRewrite,
    pub last_error: Option<CallRecordLastError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<HashMap<String, serde_json::Value>>,
    /// Transient (never serialized into the CDR JSON): the storage path
    /// returned by the saver. Threaded into the DB hook so the persisted
    /// record remembers where its CDR file lives, surviving later storage
    /// root changes (issue #237).
    #[serde(skip)]
    pub cdr_file_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CallRecordRewrite {
    pub caller_original: String,
    pub caller_final: String,
    pub callee_original: String,
    pub callee_final: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallRecordLastError {
    pub code: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CallRecord {
    pub call_id: String,
    /// Root session id of the whole logical call (first INVITE's Call-ID,
    /// inherited by every child leg — queue dispatch, REFER transfer,
    /// consultation). Equal to `call_id` for root sessions. This replaces
    /// the former `root_call_id` correlation mechanism.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub session_id: Option<String>,
    pub start_time: DateTimeUtc,
    pub ring_time: Option<DateTimeUtc>,
    pub answer_time: Option<DateTimeUtc>,
    pub end_time: DateTimeUtc,
    pub caller: String,
    pub callee: String,
    pub status_code: u16,
    pub hangup_reason: Option<CallRecordHangupReason>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[serde(default)]
    pub hangup_messages: Vec<CallRecordHangupMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[serde(default)]
    pub recorder: Vec<CallRecordMedia>,
    #[serde(skip_serializing_if = "HashMap::is_empty", default)]
    pub sip_leg_roles: HashMap<String, String>,
    #[serde(skip_serializing_if = "LegTimeline::is_empty", default)]
    pub leg_timeline: LegTimeline,
    #[serde(flatten, default)]
    pub details: CallDetails,
    #[serde(skip_serializing, skip_deserializing, default)]
    pub extensions: http::Extensions,
}

impl CallRecord {
    /// Whether this record INSERTs its `call_id` row; see [`CdrRowOwner`].
    pub fn owns_cdr_row(&self) -> bool {
        self.extensions
            .get::<CdrRowOwner>()
            .map_or(true, |owner| owner.0)
    }

    fn persistence_metadata(&self) -> HashMap<String, Value> {
        let mut metadata_map = self.details.metadata.clone().unwrap_or_default();
        // SQL timestamp columns can round to seconds; retain the call's original precision.
        metadata_map.insert(
            "start_time".to_string(),
            serde_json::Value::String(self.start_time.to_rfc3339()),
        );
        metadata_map.insert(
            "end_time".to_string(),
            serde_json::Value::String(self.end_time.to_rfc3339()),
        );
        if !self.sip_leg_roles.is_empty() {
            let json = serde_json::to_string(&self.sip_leg_roles).unwrap_or_default();
            metadata_map.insert("sip_leg_roles".to_string(), serde_json::Value::String(json));
        }
        if let Some(ring_time) = self.ring_time {
            metadata_map.insert(
                "ring_time".to_string(),
                serde_json::Value::String(ring_time.to_rfc3339()),
            );
        }
        if let Some(answer_time) = self.answer_time {
            metadata_map.insert(
                "answer_time".to_string(),
                serde_json::Value::String(answer_time.to_rfc3339()),
            );
        }
        metadata_map
    }
}

/// Extension key stashing the enqueue instant on a `CallRecord` so the
/// manager can measure queueing wait (enqueued → dequeued) for the
/// opt-in `cdr_queue_latency_seconds` histogram without changing the
/// channel item type. Never serialized.
#[derive(Debug, Clone, Copy)]
pub struct RecordEnqueuedAt(pub Instant);

/// Built-in database row identity. The public call ID remains the one used by
/// call control, capture and recording notifications.
#[derive(Clone)]
pub(crate) struct StoredCallRecordId(pub String);

#[derive(Clone)]
struct DatabaseSaveFailed;

impl CallRecord {
    pub(crate) fn stored_call_id(&self) -> &str {
        self.extensions
            .get::<StoredCallRecordId>()
            .map_or(self.call_id.as_str(), |key| key.0.as_str())
    }

    pub(crate) fn database_writeback_id(&self) -> Option<&str> {
        self.extensions
            .get::<DatabaseSaveFailed>()
            .is_none()
            .then(|| self.stored_call_id())
    }
}

/// Which session writes the `rustpbx_call_records` row of a logical call.
///
/// One row per `call_id`, written by exactly one session: the one that
/// **minted** the id — the birth-stamped verdict that already governs
/// `cc_calls` through `CallSessionContext::owns_statistics`. A session that
/// adopted the id from a cluster peer carries its leg but must not INSERT the
/// row; a REFER-Replaces successor inherited the id yet carries the one
/// record of the transferred call, so it writes.
///
/// Why: at hangup the minting node and the adopting node upserted the same
/// `call_id` within milliseconds of each other. On MySQL that deadlocked
/// (1213) in roughly 5% of two-node calls and the server rolled back the
/// minting node's statement — the snapshot of the whole logical call — so its
/// CDR was lost. The adopter's own facts still land: its recording and
/// signaling uploads run from the hooks around the save and UPDATE the
/// minting node's row by `call_id`.
///
/// Absent = write (records built outside the session pipeline: console tools
/// and direct [`database::persist_call_records`] callers).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CdrRowOwner(pub bool);

impl Clone for CallRecord {
    fn clone(&self) -> Self {
        Self {
            call_id: self.call_id.clone(),
            session_id: self.session_id.clone(),
            start_time: self.start_time,
            ring_time: self.ring_time,
            answer_time: self.answer_time,
            end_time: self.end_time,
            caller: self.caller.clone(),
            callee: self.callee.clone(),
            status_code: self.status_code,
            hangup_reason: self.hangup_reason.clone(),
            hangup_messages: self.hangup_messages.clone(),
            recorder: self.recorder.clone(),
            sip_leg_roles: self.sip_leg_roles.clone(),
            leg_timeline: self.leg_timeline.clone(),
            details: self.details.clone(),
            extensions: cloned_row_ownership(&self.extensions),
        }
    }
}

/// Extensions are runtime attachments and are not cloned, with one
/// exception: which session writes the row is a fact about the record, and a
/// copy that dropped it would count as an unmarked record and be written —
/// bringing back the two-writer race [`CdrRowOwner`] exists to prevent.
fn cloned_row_ownership(extensions: &http::Extensions) -> http::Extensions {
    let mut cloned = http::Extensions::new();
    if let Some(owner) = extensions.get::<CdrRowOwner>() {
        cloned.insert(*owner);
    }
    cloned
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallRecordMedia {
    pub track_id: String,
    pub path: String,
    pub size: u64,
    /// Recording-level unique identifier (UUID v4). Mirrors the id carried by
    /// the RWI `record_started` / `record_stopped` events and surfaced as
    /// `unique_id` on `recording_metadata_available`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unique_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<HashMap<String, serde_json::Value>>,
}

/// Transient carrier for the size of a SipFlow-uploaded recording. Stashed on
/// `CallRecord.extensions` by `SipFlowUploadHook` / `SipFlowRemoteUploadHook`
/// so `RecordingUploadHook` can emit an accurate
/// `recording_metadata_available.file_size` when there is no local WAV
/// recorder file.
#[derive(Debug, Clone, Copy)]
pub struct RecordingFileSize(pub u64);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum CallRecordHangupReason {
    ByCaller,
    ByCallee,
    ByRefer,
    BySystem,
    Autohangup,
    NoAnswer,
    NoBalance,
    AnswerMachine,
    ServerUnavailable,
    Canceled,
    Rejected,
    Failed,
    RtpTimeout,
    /// Caller hung up while waiting in a queue (before any agent connected).
    /// Distinct from `Canceled` (generic SIP 487) and `ByCaller` (normal caller
    /// hangup on a connected call).
    Abandoned,
    Other(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallRecordHangupMessage {
    pub code: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum LegTimelineEventType {
    Added,
    Bridged,
    Unbridged,
    Transferred,
    TransferAccepted,
    TransferFailed,
    Removed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegTimelineEvent {
    pub timestamp: DateTimeUtc,
    pub leg_id: String,
    pub event_type: LegTimelineEventType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_leg_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LegTimeline {
    pub events: Vec<LegTimelineEvent>,
}

impl LegTimeline {
    /// Upper bound on retained events so a pathological re-dial loop cannot
    /// bloat the call record.
    pub const MAX_EVENTS: usize = 128;

    pub fn new() -> Self {
        Self { events: Vec::new() }
    }

    pub fn add_event(
        &mut self,
        leg_id: String,
        event_type: LegTimelineEventType,
        peer_leg_id: Option<String>,
        details: Option<Value>,
    ) {
        if self.events.len() >= Self::MAX_EVENTS {
            return;
        }
        self.events.push(LegTimelineEvent {
            timestamp: chrono::Utc::now(),
            leg_id,
            event_type,
            peer_leg_id,
            details,
        });
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

impl std::str::FromStr for CallRecordHangupReason {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "caller" => Ok(Self::ByCaller),
            "callee" => Ok(Self::ByCallee),
            "refer" => Ok(Self::ByRefer),
            "system" => Ok(Self::BySystem),
            "autohangup" => Ok(Self::Autohangup),
            "noanswer" => Ok(Self::NoAnswer),
            "nobalance" => Ok(Self::NoBalance),
            "answermachine" => Ok(Self::AnswerMachine),
            "serverunavailable" => Ok(Self::ServerUnavailable),
            "canceled" => Ok(Self::Canceled),
            "rejected" => Ok(Self::Rejected),
            "failed" => Ok(Self::Failed),
            "rtptimeout" => Ok(Self::RtpTimeout),
            "abandoned" => Ok(Self::Abandoned),
            _ => Ok(Self::Other(s.to_string())),
        }
    }
}

impl std::fmt::Display for CallRecordHangupReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ByCaller => write!(f, "caller"),
            Self::ByCallee => write!(f, "callee"),
            Self::ByRefer => write!(f, "refer"),
            Self::BySystem => write!(f, "system"),
            Self::Autohangup => write!(f, "autohangup"),
            Self::NoAnswer => write!(f, "noAnswer"),
            Self::NoBalance => write!(f, "noBalance"),
            Self::AnswerMachine => write!(f, "answerMachine"),
            Self::ServerUnavailable => write!(f, "serverUnavailable"),
            Self::Canceled => write!(f, "canceled"),
            Self::Rejected => write!(f, "rejected"),
            Self::Failed => write!(f, "failed"),
            Self::RtpTimeout => write!(f, "rtpTimeout"),
            Self::Abandoned => write!(f, "abandoned"),
            Self::Other(s) => write!(f, "{}", s),
        }
    }
}

impl CallRecordHangupReason {
    /// Normalized hangup initiator: who ended the call.
    ///
    /// This is the single source of truth for the normalized initiator carried
    /// by the core `call_hangup` event (formerly also the CC-layer `cc_hangup`,
    /// now unified).
    ///
    /// - `"agent"`   — the contact-center agent (callee leg) hung up.
    /// - `"caller"`  — the calling party hung up.
    /// - `"system"`  — the server/auto-hangup ended the call.
    /// - `"transfer"`— the call ended due to a transfer/REFER.
    /// - `"unknown"` — initiator cannot be determined.
    pub fn initiator(&self) -> &'static str {
        match self {
            Self::ByCaller | Self::Abandoned => "caller",
            Self::ByCallee => "agent",
            Self::BySystem | Self::Autohangup => "system",
            Self::ByRefer => "transfer",
            _ => "unknown",
        }
    }
}

#[async_trait::async_trait]
pub trait CallRecordHook: Send + Sync {
    /// Enrichment phase: runs in registration order **before** the batch is
    /// saved and **before** any side-effect (`on_record_completed`) hook.
    ///
    /// Addons use this to fill generic core fields (e.g. `agent_id`) from the
    /// typed session-extensions bag, so that subsequent side-effect hooks
    /// (upload, billing, CSAT) and the saver see the completed record. This
    /// keeps the core free of addon-specific knowledge: core only carries the
    /// generic fields, the addon populates them.
    async fn on_record_enrich(&self, _records: &mut [CallRecord]) -> anyhow::Result<()> {
        Ok(())
    }

    /// Side-effect phase: runs **after** the batch has been saved. Used for
    /// uploads, webhook emission, billing, CSAT linkage, metrics, etc.
    async fn on_record_completed(&self, _records: &mut [CallRecord]) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Core hook that maintains the in-process lifetime call counters exposed by
/// `/ami/v1/health`, the stats log and the `total_calls` update-check
/// telemetry.
///
/// * `total_calls` counts **every** completed call record, whatever the result
///   (this matches the `rustpbx_calls_total` Prometheus counter).
/// * `total_failed_calls` is the subset with a status code of 400 or above.
///
/// The counters are plain in-memory atomics that start at zero on every
/// process start; consumers pair them with the reported `uptime` to know over
/// what period they accumulated.
pub struct CallCountHook {
    total_calls: Arc<AtomicU64>,
    total_failed_calls: Arc<AtomicU64>,
}

impl CallCountHook {
    pub fn new(total_calls: Arc<AtomicU64>, total_failed_calls: Arc<AtomicU64>) -> Self {
        Self {
            total_calls,
            total_failed_calls,
        }
    }
}

#[async_trait::async_trait]
impl CallRecordHook for CallCountHook {
    async fn on_record_completed(&self, records: &mut [CallRecord]) -> anyhow::Result<()> {
        if records.is_empty() {
            return Ok(());
        }

        let failed = records.iter().filter(|r| r.status_code >= 400).count() as u64;

        self.total_calls
            .fetch_add(records.len() as u64, Ordering::Relaxed);
        if failed > 0 {
            self.total_failed_calls.fetch_add(failed, Ordering::Relaxed);
        }

        Ok(())
    }
}

/// Channel type used to forward call records to the background saver.
///
/// This used to be an `mpsc::unbounded_channel`, which under saver stalls
/// (e.g. S3 latency) accumulated `CallRecord` objects without limit and
/// could exhaust process memory. It is now a bounded channel: when the
/// saver falls behind, the producer drops new records (logged at warn)
/// instead of buffering indefinitely. Real deployments should never hit
/// the configured cap under normal load — the bound is a safety net, not a
/// target.
pub const CALL_RECORD_CHANNEL_CAPACITY: usize = DEFAULT_CALL_RECORD_CHANNEL_CAPACITY;
pub type CallRecordSender = tokio::sync::mpsc::Sender<CallRecord>;
pub type CallRecordReceiver = tokio::sync::mpsc::Receiver<CallRecord>;

/// Attempts for one batch save: the first try plus two retries.
const SAVE_MAX_ATTEMPTS: u32 = 3;
/// Base delay between save attempts. Doubled per retry and jittered so
/// writers that collided once spread out instead of lining up again.
const SAVE_RETRY_BASE_DELAY: Duration = Duration::from_millis(50);

/// Save one batch, retrying the lock errors the database asks to retry.
///
/// A failed batch used to be dropped, which for `rustpbx_call_records` loses
/// the CDR of every call in it. A deadlock (1213) or lock wait timeout
/// (1205) means the statement never took effect — InnoDB rolled it back, or
/// never ran it — so running the batch again cannot write a row twice.
/// Anything else — and every non-database saver — still returns after the
/// first attempt.
async fn save_with_retry(
    saver: &dyn CallRecordSaver,
    records: &mut [CallRecord],
) -> Result<Vec<String>> {
    let mut attempt = 1;
    loop {
        match saver.save_batch(records).await {
            Err(error) if attempt < SAVE_MAX_ATTEMPTS && is_retryable_save_error(&error) => {
                warn!(
                    attempt,
                    max_attempts = SAVE_MAX_ATTEMPTS,
                    batch_size = records.len(),
                    error = %error,
                    "CallRecordManager save hit a transient database lock error; retrying"
                );
                crate::metrics::cdr::save_retried();
                tokio::time::sleep(retry_delay(attempt)).await;
                attempt += 1;
            }
            outcome => return outcome,
        }
    }
}

/// Exponential backoff from [`SAVE_RETRY_BASE_DELAY`], plus up to half of it
/// again as jitter.
fn retry_delay(attempt: u32) -> Duration {
    let base = SAVE_RETRY_BASE_DELAY.saturating_mul(1 << (attempt - 1).min(5));
    let jitter = rand::random::<u64>() % (base.as_millis() as u64 / 2 + 1);
    base + Duration::from_millis(jitter)
}

/// Database errors that ask the caller to retry because a lock was lost to a
/// concurrent writer: InnoDB deadlock (1213) and lock wait timeout (1205),
/// PostgreSQL deadlock (40P01) and serialization failure (40001), SQLite
/// busy/locked (result codes 5 and 6).
///
/// Walks the whole error chain because a saver may wrap the `sea_orm::DbErr`
/// in context; an error with no database error in its chain is never retried.
pub(crate) fn is_retryable_save_error(error: &anyhow::Error) -> bool {
    use sea_orm::{DbErr, RuntimeErr};
    fn sqlx_error(db_error: &DbErr) -> Option<&sqlx::Error> {
        match db_error {
            DbErr::Conn(RuntimeErr::SqlxError(error))
            | DbErr::Exec(RuntimeErr::SqlxError(error))
            | DbErr::Query(RuntimeErr::SqlxError(error)) => Some(error.as_ref()),
            _ => None,
        }
    }
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<DbErr>())
        .filter_map(sqlx_error)
        .filter_map(|inner| inner.as_database_error())
        .any(|database| {
            if let Some(mysql) = database.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
                return matches!(mysql.number(), 1213 | 1205);
            }
            database.code().is_some_and(|code| is_retryable_lock_code(&code))
        })
}

/// `code()` is the vendor's own error code: MySQL numbers (also checked
/// through the typed error above), PostgreSQL SQLSTATEs and SQLite (extended)
/// result codes.
fn is_retryable_lock_code(code: &str) -> bool {
    if matches!(code, "1213" | "1205" | "40P01" | "40001") {
        return true;
    }
    // SQLite's extended result codes keep the primary code in the low byte.
    code.parse::<i32>()
        .is_ok_and(|code| matches!(code & 0xff, 5 | 6))
}

#[async_trait::async_trait]
pub trait CallRecordSaver: Send + Sync {
    /// Persist a batch and return one storage path per input record, in order.
    async fn save(&self, records: &[CallRecord]) -> Result<Vec<String>>;

    /// Persist a batch that the saver may annotate in place (the built-in
    /// database saver writes each record's stored row id back onto it).
    async fn save_batch(&self, records: &mut [CallRecord]) -> Result<Vec<String>> {
        self.save(records).await
    }
}

pub fn default_cdr_file_name(record: &CallRecord) -> String {
    format!("{}.json", sanitize_id(&record.call_id))
}

pub fn default_transcript_file_name(record: &CallRecord) -> String {
    format!("{}.transcript.json", sanitize_id(&record.call_id))
}

pub fn format_call_record(record: &CallRecord) -> Result<String> {
    Ok(serde_json::to_string(record)?)
}

/// Sensitive top-level keys of the serialized CDR JSON (camelCase: the
/// flattened `CallDetails` contributes `fromNumber`/`toNumber`).
const CDR_JSON_CIPHER_KEYS: &[&str] = &["caller", "callee", "fromNumber", "toNumber"];

/// Collect the sensitive values of a parsed CDR JSON document: the simple
/// keys, every string of the `rewrite` object, and the whole `metadata`
/// object as one JSON blob. Metadata stays structured in the database row
/// (SQL-level JSON merges depend on it) but is enveloped wholesale inside
/// the file, which has no SQL consumers.
async fn collect_record_json_values(
    value: &serde_json::Value,
    cipher: &dyn rustpbx_crypto::FieldCipher,
    encode: bool,
) -> Result<Vec<(String, String)>> {
    let mut batch: Vec<(String, String)> = Vec::new();
    for key in CDR_JSON_CIPHER_KEYS {
        if let Some(serde_json::Value::String(text)) = value.get(*key) {
            if !text.is_empty() {
                batch.push(((*key).to_string(), text.clone()));
            }
        }
    }
    if let Some(serde_json::Value::Object(map)) = value.get("rewrite") {
        for (key, item) in map {
            if let serde_json::Value::String(text) = item {
                if !text.is_empty() {
                    batch.push((format!("rewrite.{key}"), text.clone()));
                }
            }
        }
    }
    match value.get("metadata") {
        // Encode direction: the whole object becomes one blob. Decode never
        // touches plaintext objects (no reason to ship them anywhere).
        Some(serde_json::Value::Object(_)) if encode => {
            let blob = serde_json::to_string(value.get("metadata").expect("metadata"))?;
            if !blob.is_empty() {
                batch.push(("metadata".to_string(), blob));
            }
        }
        // Decode direction: a previously enveloped blob comes back as string.
        Some(serde_json::Value::String(text)) if cipher.is_encoded(text) => {
            batch.push(("metadata".to_string(), text.clone()));
        }
        _ => {}
    }
    // `legTimeline` rides with the metadata bag: the database row seals the
    // whole column (its events carry raw SIP URIs), so the file — which has
    // no SQL consumers — must not ship them in plaintext either (review
    // 2026-12-17 P1-3).
    match value.get("legTimeline") {
        Some(serde_json::Value::Object(object)) if encode => {
            if object
                .get("events")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|events| !events.is_empty())
            {
                let blob = serde_json::to_string(value.get("legTimeline").expect("legTimeline"))?;
                batch.push(("legTimeline".to_string(), blob));
            }
        }
        Some(serde_json::Value::String(text)) if cipher.is_encoded(text) => {
            batch.push(("legTimeline".to_string(), text.clone()));
        }
        _ => {}
    }
    Ok(batch)
}

/// Apply a batched cipher result back onto the parsed CDR JSON document.
async fn apply_record_json_values(
    value: &mut serde_json::Value,
    batch: &[&(String, String)],
    settled: Vec<String>,
    encode: bool,
    cipher: &dyn rustpbx_crypto::FieldCipher,
) {
    for ((path, _), applied) in batch.iter().zip(settled) {
        let slot = if let Some(rest) = path.strip_prefix("rewrite.") {
            value
                .get_mut("rewrite")
                .and_then(|rewrite| rewrite.get_mut(rest))
        } else {
            value.get_mut(path.as_str())
        };
        // Bind the slot as &mut Value (guards on the kind): matching
        // `Value::String(slot)` would borrow a String and silently infer the
        // wrong target type for the metadata blob deserialization.
        match (path.as_str(), slot) {
            ("metadata", Some(slot)) if encode && slot.is_object() => {
                // The blob round-trips as a single envelope string. A
                // degraded write (write policy plaintext / mask during an
                // outage) produced no envelope: the object must STAY an
                // object, or the file no longer parses as a `CallRecord`.
                // Under the mask policy its string leaves are masked.
                if cipher.is_encoded(&applied) {
                    *slot = serde_json::Value::String(applied);
                } else if cipher.on_encode_error() == rustpbx_crypto::OnEncodeError::Mask {
                    mask_string_leaves(slot, &rustpbx_crypto::masking::DefaultMasker);
                }
            }
            ("metadata", Some(slot)) if !encode && slot.is_string() => {
                // Reverse direction: envelope string back into a JSON object.
                match serde_json::from_str::<serde_json::Value>(&applied) {
                    Ok(parsed) => *slot = parsed,
                    Err(_) => tracing::warn!("cipher returned a non-object metadata blob"),
                }
            }
            ("legTimeline", Some(slot)) if encode && slot.is_object() => {
                // Same contract as the metadata bag: an enveloped blob
                // replaces the object; a degraded write leaves the object in
                // place so the file still parses as a `CallRecord`.
                if cipher.is_encoded(&applied) {
                    *slot = serde_json::Value::String(applied);
                } else if cipher.on_encode_error() == rustpbx_crypto::OnEncodeError::Mask {
                    mask_string_leaves(slot, &rustpbx_crypto::masking::DefaultMasker);
                }
            }
            ("legTimeline", Some(slot)) if !encode && slot.is_string() => {
                match serde_json::from_str::<serde_json::Value>(&applied) {
                    Ok(parsed) => *slot = parsed,
                    Err(_) => tracing::warn!("cipher returned a non-object legTimeline blob"),
                }
            }
            (_, Some(slot)) if slot.is_string() => *slot = serde_json::Value::String(applied),
            _ => tracing::warn!(path, "cipher result skipped: document shape changed"),
        }
    }
}

/// Mask every string leaf of a JSON value in place — the `mask` write
/// policy applied to a metadata bag that could not be enveloped. Numbers
/// and the structure are left alone: only strings are display values.
fn mask_string_leaves(
    value: &mut serde_json::Value,
    masker: &rustpbx_crypto::masking::DefaultMasker,
) {
    match value {
        serde_json::Value::String(text) => *text = masker.mask(text),
        serde_json::Value::Array(items) => {
            for item in items {
                mask_string_leaves(item, masker);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values_mut() {
                mask_string_leaves(item, masker);
            }
        }
        _ => {}
    }
}

async fn transform_record_json_values(
    value: &mut serde_json::Value,
    cipher: &dyn rustpbx_crypto::FieldCipher,
    encode: bool,
) -> Result<()> {
    let batch = collect_record_json_values(value, cipher, encode).await?;
    if batch.is_empty() {
        return Ok(());
    }
    if encode {
        // Only values that do not already carry this scope's envelope enter
        // the cipher (idempotent re-saves).
        let fresh: Vec<&(String, String)> = batch
            .iter()
            .filter(|(_, text)| !cipher.is_encoded(text))
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }
        let plaintexts: Vec<&str> = fresh.iter().map(|(_, text)| text.as_str()).collect();
        let settled = cipher
            .encode_many(&plaintexts)
            .await
            .map_err(|e| anyhow::anyhow!("cdr encipher failed: {e}"))?;
        // A short batch would zip onto the head and leave the tail values
        // unencoded in a file believed to be encrypted.
        anyhow::ensure!(
            settled.len() == fresh.len(),
            "cdr encipher returned {} values for {} fields",
            settled.len(),
            fresh.len()
        );
        apply_record_json_values(value, &fresh, settled, true, cipher).await;
    } else {
        let plaintexts: Vec<&str> = batch.iter().map(|(_, text)| text.as_str()).collect();
        // Infallible contract: undecryptable values pass through unchanged.
        let settled = cipher
            .decode_many(&plaintexts)
            .await
            .map_err(|e| anyhow::anyhow!("cdr decipher failed: {e}"))?;
        anyhow::ensure!(
            settled.len() == batch.len(),
            "cdr decipher returned {} values for {} fields",
            settled.len(),
            batch.len()
        );
        let refs: Vec<&(String, String)> = batch.iter().collect();
        apply_record_json_values(value, &refs, settled, false, cipher).await;
    }
    Ok(())
}

/// Serialize a CDR record with its sensitive fields enveloped by `cipher`.
/// Encryption failures follow the cipher's write policy
/// (`[cipher] on_encode_error`): plaintext / masked values, or an error
/// that refuses the file. With encryption disabled the document is the
/// legacy one, byte for byte.
pub async fn format_call_record_ciphered(
    record: &CallRecord,
    cipher: &dyn rustpbx_crypto::FieldCipher,
) -> Result<String> {
    if !cipher.is_enabled() {
        return format_call_record(record);
    }
    let mut value = serde_json::to_value(record)?;
    transform_record_json_values(&mut value, cipher, true).await?;
    Ok(serde_json::to_string(&value)?)
}

/// Parse a stored CDR JSON file, reversing [`format_call_record_ciphered`].
/// Legacy plaintext files and undecryptable envelopes pass through, so both
/// generations of files load side by side.
pub async fn parse_call_record_ciphered(
    raw: &str,
    cipher: &dyn rustpbx_crypto::FieldCipher,
) -> Result<CallRecord> {
    let mut value: serde_json::Value = serde_json::from_str(raw)?;
    transform_record_json_values(&mut value, cipher, false).await?;
    Ok(serde_json::from_value(value)?)
}

/// Decipher the sensitive columns of database rows in place (one batched
/// cipher call per page; legacy plaintext rows cost nothing). The mirror of
/// the persist-path column enciphering.
pub async fn decipher_call_record_models(
    models: &mut [rustpbx_models::call_record::Model],
    cipher: &dyn rustpbx_crypto::FieldCipher,
) {
    // Fixed field order per row mirrors the persist path: from, to,
    // rewrite_from, rewrite_to, caller_uri, callee_uri, metadata.user_data
    // (whole-subtree envelope), leg_timeline (whole-column envelope),
    // metadata.connected_callee, metadata.trace (whole-array envelope).
    let mut slots: Vec<[Option<String>; 10]> = Vec::with_capacity(models.len());
    let mut batch: Vec<String> = Vec::new();
    for model in models.iter() {
        let mut slot: [Option<String>; 10] = Default::default();
        let leaf_text = |key: &str| -> Option<String> {
            model
                .metadata
                .as_ref()
                .and_then(|m| m.get(key))
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty() && cipher.is_encoded(text))
                .map(str::to_string)
        };
        let timeline_text = model
            .leg_timeline
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .filter(|text| !text.is_empty() && cipher.is_encoded(text))
            .map(str::to_string);
        for (position, value) in [
            model.from_number.clone(),
            model.to_number.clone(),
            model.rewrite_original_from.clone(),
            model.rewrite_original_to.clone(),
            model.caller_uri.clone(),
            model.callee_uri.clone(),
            leaf_text("user_data"),
            timeline_text,
            leaf_text("connected_callee"),
            leaf_text("trace"),
        ]
        .into_iter()
        .enumerate()
        {
            if let Some(text) = value {
                if !text.is_empty() && cipher.is_encoded(&text) {
                    batch.push(text);
                    slot[position] = Some(String::new());
                }
            }
        }
        slots.push(slot);
    }
    if batch.is_empty() {
        return;
    }
    let refs: Vec<&str> = batch.iter().map(String::as_str).collect();
    // Infallible contract: undecryptable values pass through unchanged.
    let settled = match cipher.decode_many(&refs).await {
        // A short batch would run out of results and blank the last columns.
        Ok(settled) if settled.len() == batch.len() => settled,
        Ok(settled) => {
            tracing::warn!(
                expected = batch.len(),
                got = settled.len(),
                "cdr decipher returned a mismatched batch; rows returned as stored"
            );
            return;
        }
        Err(error) => {
            tracing::warn!(%error, "cdr decipher failed; rows returned as stored");
            return;
        }
    };
    let mut cursor = settled.into_iter();
    for (model, slot) in models.iter_mut().zip(slots) {
        for (position, marker) in slot.into_iter().enumerate() {
            if marker.is_none() {
                continue;
            }
            let settled = cursor.next();
            match position {
                0 => model.from_number = settled,
                1 => model.to_number = settled,
                2 => model.rewrite_original_from = settled,
                3 => model.rewrite_original_to = settled,
                4 => model.caller_uri = settled,
                5 => model.callee_uri = settled,
                6 => {
                    // Restore the user_data subtree: the envelope decodes to
                    // the serialized JSON object. A value that does not parse
                    // (legacy string bag) is surfaced as the plain string.
                    if let Some(decoded) = settled {
                        insert_metadata_leaf(model, "user_data", decoded);
                    }
                }
                7 => {
                    // Restore the whole leg_timeline column.
                    if let Some(decoded) = settled {
                        insert_timeline(model, decoded);
                    }
                }
                8 => {
                    // Restore the connected callee (raw string leaf).
                    if let Some(decoded) = settled {
                        if let Some(map) = model
                            .metadata
                            .get_or_insert_with(Default::default)
                            .as_object_mut()
                        {
                            map.insert(
                                "connected_callee".to_string(),
                                serde_json::Value::String(decoded),
                            );
                        }
                    }
                }
                9 => {
                    // Restore the whole trace array into metadata.
                    if let Some(decoded) = settled {
                        insert_metadata_leaf(model, "trace", decoded);
                    }
                }
                _ => {}
            }
        }
    }
}

pub fn format_file_name(root: &str, record: &CallRecord) -> String {
    let trimmed_root = root.trim_end_matches('/');
    let file_name = default_cdr_file_name(record);
    if trimmed_root.is_empty() {
        file_name
    } else {
        format!(
            "{}/{}/{}",
            trimmed_root,
            record.start_time.format("%Y%m%d"),
            file_name
        )
    }
}

pub fn sipflow_media_key_for(call_id: &str, start_utc: DateTimeUtc) -> String {
    format!("{}/{}.wav", start_utc.format("%Y%m%d"), call_id)
}

pub fn sipflow_signaling_key_for(call_id: &str, start_utc: DateTimeUtc) -> String {
    format!("{}/{}.jsonl", start_utc.format("%Y%m%d"), call_id)
}

pub fn sipflow_signaling_file_name_for(call_id: &str) -> String {
    format!("{}.jsonl", call_id)
}

pub fn format_sipflow_media_key(record: &CallRecord) -> String {
    sipflow_media_key_for(&record.call_id, record.start_time)
}

pub fn format_sipflow_signaling_key(record: &CallRecord) -> String {
    sipflow_signaling_key_for(&record.call_id, record.start_time)
}

pub fn format_sipflow_signaling_file_name(record: &CallRecord) -> String {
    sipflow_signaling_file_name_for(&record.call_id)
}

pub struct CallRecordManager {
    pub batch_size: usize,
    pub sender: CallRecordSender,
    pub overflow: Option<Arc<dyn CallRecordOverflowHandler>>,
    pub stats: Arc<CallRecordStats>,
    channel_capacity: usize,
    track_queue_latency: bool,
    cancel_token: CancellationToken,
    receiver: CallRecordReceiver,
    saver: Box<dyn CallRecordSaver>,
    hooks: Vec<Box<dyn CallRecordHook>>,
    /// Publishes the queue/processing state for the post-drain artifact
    /// flush (`crate::shutdown::flush_artifacts`) — see [`FlushState`].
    flush_tx: tokio::sync::watch::Sender<FlushState>,
}

/// A snapshot of the manager's queue/processing state, published while
/// serving and observed by the post-drain artifact flush. Settled =
/// `pending == 0 && !batch_active` sustained for the flush quiet window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FlushState {
    /// Records still queued (received but not yet picked up into a batch).
    pub pending: usize,
    /// A batch is being processed right now — saver + hooks, which is
    /// where the slow S3 uploads live.
    pub batch_active: bool,
}

impl FlushState {
    pub fn observe(&self) -> u64 {
        (self.pending + usize::from(self.batch_active)) as u64
    }
}

pub struct CallRecordManagerBuilder {
    pub cancel_token: Option<CancellationToken>,
    pub config: Option<CallRecordConfig>,
    pub channel_capacity: Option<usize>,
    pub batch_size: Option<usize>,
    hooks: Vec<Box<dyn CallRecordHook>>,
    overflow_handler: Option<Arc<dyn CallRecordOverflowHandler>>,
    main_db: Option<DatabaseConnection>,
    pool_config: Option<DatabasePoolConfig>,
    cipher: Arc<dyn rustpbx_crypto::FieldCipher>,
}

impl Default for CallRecordManagerBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl CallRecordManagerBuilder {
    pub fn new() -> Self {
        Self {
            cancel_token: None,
            config: None,
            channel_capacity: None,
            batch_size: None,
            hooks: Vec::new(),
            overflow_handler: None,
            main_db: None,
            pool_config: None,
            cipher: Arc::new(rustpbx_crypto::IdentityCipher),
        }
    }

    /// Scope-bound [`rustpbx_crypto::FieldCipher`] for persisted CDR fields.
    /// Defaults to the identity passthrough (encryption off).
    pub fn with_cipher(mut self, cipher: Arc<dyn rustpbx_crypto::FieldCipher>) -> Self {
        self.cipher = cipher;
        self
    }

    pub fn with_main_db(mut self, db: DatabaseConnection) -> Self {
        self.main_db = Some(db);
        self
    }

    pub fn with_cancel_token(mut self, cancel_token: CancellationToken) -> Self {
        self.cancel_token = Some(cancel_token);
        self
    }

    pub fn with_config(mut self, config: CallRecordConfig) -> Self {
        self.config = Some(config);
        self
    }

    pub fn with_pool_config(mut self, pool_config: DatabasePoolConfig) -> Self {
        self.pool_config = Some(pool_config);
        self
    }

    pub fn with_hook(mut self, hook: Box<dyn CallRecordHook>) -> Self {
        self.hooks.push(hook);
        self
    }

    pub fn with_overflow_handler(
        mut self,
        handler: Arc<dyn CallRecordOverflowHandler>,
    ) -> Self {
        self.overflow_handler = Some(handler);
        self
    }

    pub fn with_channel_capacity(mut self, channel_capacity: usize) -> Self {
        self.channel_capacity = Some(channel_capacity.max(1));
        self
    }

    pub fn with_batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = Some(batch_size.max(1));
        self
    }

    pub async fn build(self) -> Result<CallRecordManager> {
        let Self {
            cancel_token,
            config,
            channel_capacity,
            batch_size,
            hooks,
            overflow_handler,
            main_db,
            pool_config,
            cipher,
        } = self;
        let cancel_token = cancel_token.unwrap_or_default();
        let channel_capacity = channel_capacity
            .or_else(|| config.as_ref().map(|c| c.channel_capacity))
            .unwrap_or(DEFAULT_CALL_RECORD_CHANNEL_CAPACITY)
            .max(1);
        let batch_size = batch_size
            .or_else(|| config.as_ref().map(|c| c.batch_size))
            .unwrap_or(DEFAULT_CALL_RECORD_BATCH_SIZE)
            .max(1);
        let (sender, receiver) = tokio::sync::mpsc::channel(channel_capacity);
        let track_queue_latency = config.as_ref().is_some_and(|c| c.track_queue_latency);
        let overflow: Option<Arc<dyn CallRecordOverflowHandler>> = overflow_handler.or_else(|| {
            let from_config = |c: &CallRecordConfig| {
                LocalFileOverflowHandler::from_config(c)
                    .map(|h| h as Arc<dyn CallRecordOverflowHandler>)
            };
            match config.as_ref() {
                // Explicit config wins: a Some(dir) enables the archive,
                // None / empty string disables it (read-only filesystems).
                Some(c) => from_config(c),
                // No [callrecord] section at all: the default archive
                // directory still applies so an overloaded database never
                // loses the record.
                None => from_config(&CallRecordConfig::default()),
            }
        });
        let saver: Box<dyn CallRecordSaver> = match config.map(|c| c.storage) {
            // No [callrecord] section → default: database → rustpbx_call_records
            None => {
                let db = main_db.ok_or_else(|| {
                    anyhow::anyhow!("main_db is required when [callrecord] is not configured")
                })?;
                Box::new(BuiltinDatabaseSaver { db, cipher })
            }
            // [callrecord] type = "database" with default settings → SeaORM path
            Some(CallRecordStorageConfig::Database {
                database_url: None,
                table_name,
                skip_create_table: _,
                rotate: crate::config::RotationMode::None,
            }) if table_name == "rustpbx_call_records" => {
                let db = main_db.ok_or_else(|| {
                    anyhow::anyhow!("main_db is required for default call record storage")
                })?;
                Box::new(BuiltinDatabaseSaver { db, cipher })
            }
            // Database variant with custom settings → raw SQL
            Some(CallRecordStorageConfig::Database {
                database_url,
                table_name,
                skip_create_table,
                rotate,
            }) => {
                let (db, _db_url) = match &database_url {
                    Some(url) => (
                        crate::models::connect_db(url, pool_config.as_ref()).await?,
                        url.clone(),
                    ),
                    None => (
                        main_db.clone().ok_or_else(|| {
                            anyhow::anyhow!("either database_url or main_db is required")
                        })?,
                        "main".to_string(),
                    ),
                };
                let is_sqlite = database_url
                    .as_deref()
                    .map_or(true, |u| u.starts_with("sqlite:"))
                    || db.get_database_backend() == sea_orm::DatabaseBackend::Sqlite;

                if rotate == crate::config::RotationMode::Daily && is_sqlite {
                    // SQLite daily file rotation
                    if !skip_create_table {
                        create_call_record_table(&db, &table_name).await?;
                    }
                    // The current day's file may predate the upgrade.
                    ensure_session_id_column(&db, &table_name).await;
                    let base_url = database_url.unwrap_or_else(|| "sqlite:memory:".to_string());
                    Box::new(RotatingSqliteSaver {
                        base_url,
                        table_name,
                        skip_create_table,
                        state: std::sync::Arc::new(tokio::sync::Mutex::new(RotateState {
                            current_date: today_string(),
                            db,
                        })),
                    })
                } else {
                    if rotate == crate::config::RotationMode::Daily {
                        warn!(
                            "Daily rotation is only supported for SQLite; writing without rotation"
                        );
                    }
                    if !skip_create_table {
                        create_call_record_table(&db, &table_name).await?;
                    }
                    // A pre-existing custom table may lack the column.
                    ensure_session_id_column(&db, &table_name).await;
                    Box::new(CustomDatabaseSaver { db, table_name })
                }
            }
            // Local, S3, Http → existing savers
            Some(CallRecordStorageConfig::Local { root }) => {
                if !tokio::fs::try_exists(&root).await.unwrap_or(false) {
                    match tokio::fs::create_dir_all(&root).await {
                        Ok(_) => {
                            info!("CallRecordManager created directory: {}", root);
                        }
                        Err(e) => {
                            warn!("CallRecordManager failed to create directory: {}", e);
                        }
                    }
                }
                Box::new(LocalCallRecordSaver { root, cipher })
            }
            Some(CallRecordStorageConfig::S3 {
                root,
                vendor,
                bucket,
                region,
                access_key,
                secret_key,
                endpoint,
                ..
            }) => {
                let storage = crate::storage::Storage::new(&crate::storage::StorageConfig::S3 {
                    vendor,
                    bucket: bucket.clone(),
                    region,
                    access_key,
                    secret_key,
                    endpoint: endpoint.clone(),
                    prefix: None,
                })
                .map_err(|e| {
                    warn!(
                        bucket,
                        ?endpoint,
                        "CallRecordManager failed to initialize S3 storage: {}",
                        e
                    );
                    e
                })?;

                Box::new(S3CallRecordSaver {
                    root,
                    bucket,
                    endpoint,
                    storage,
                    cipher,
                })
            }
            Some(config @ CallRecordStorageConfig::Http { .. }) => {
                let http_config = config.http_upload_config().ok_or_else(|| {
                    anyhow::anyhow!("callrecord http storage requires a non-empty url")
                })?;
                Box::new(HttpCallRecordSaver {
                    storage: crate::storage::Storage::from_http(http_config)?,
                    cipher,
                })
            }
        };
        Ok(CallRecordManager {
            batch_size,
            stats: Arc::new(CallRecordStats::new()),
            channel_capacity,
            track_queue_latency,
            cancel_token,
            sender,
            overflow,
            receiver,
            saver,
            hooks,
            flush_tx: tokio::sync::watch::channel(FlushState::default()).0,
        })
    }
}

pub struct NoopCallRecordSaver;

#[async_trait::async_trait]
impl CallRecordSaver for NoopCallRecordSaver {
    async fn save(&self, records: &[CallRecord]) -> Result<Vec<String>> {
        Ok(vec![String::new(); records.len()])
    }
}

struct LocalCallRecordSaver {
    root: String,
    cipher: Arc<dyn rustpbx_crypto::FieldCipher>,
}

#[async_trait::async_trait]
impl CallRecordSaver for LocalCallRecordSaver {
    async fn save(&self, records: &[CallRecord]) -> Result<Vec<String>> {
        try_join_all(records.iter().map(|record| async move {
            let start = std::time::Instant::now();
            let file_content = format_call_record_ciphered(record, self.cipher.as_ref()).await?;
            let file_name = format_file_name(&self.root, record);

            if let Some(parent) = Path::new(&file_name).parent() {
                fs::create_dir_all(parent).await?;
            }

            let mut file = File::create(&file_name).await.map_err(|e| {
                anyhow::anyhow!("Failed to create call record file {}: {}", file_name, e)
            })?;
            file.write_all(file_content.as_bytes()).await?;
            file.flush().await?;
            let elapsed = start.elapsed().as_secs_f64();
            crate::metrics::db::query_latency_seconds("local_cdr_save", elapsed);
            if elapsed > 0.1 {
                crate::metrics::db::slow_query_total("local_cdr_save", 100);
            }
            Ok(file_name)
        }))
        .await
    }
}

struct HttpCallRecordSaver {
    storage: crate::storage::Storage,
    cipher: Arc<dyn rustpbx_crypto::FieldCipher>,
}

#[async_trait::async_trait]
impl CallRecordSaver for HttpCallRecordSaver {
    async fn save(&self, records: &[CallRecord]) -> Result<Vec<String>> {
        try_join_all(records.iter().map(|record| async move {
            let call_log_json =
                format_call_record_ciphered(record, self.cipher.as_ref()).await?;
            let key = format!("{}.json", record.call_id);
            // The payload is sent as the configured text form field (default
            // `calllog.json`) to preserve the historical wire format.
            let request = crate::storage::UploadRequest {
                key: key.clone(),
                bytes: bytes::Bytes::from(call_log_json.clone().into_bytes()),
                ..Default::default()
            };
            let uploaded = self.storage.upload(request).await?;
            Ok(format!(
                "HTTP upload successful: {}",
                uploaded.url.unwrap_or(key)
            ))
        }))
        .await
    }
}

struct S3CallRecordSaver {
    root: String,
    bucket: String,
    endpoint: Option<String>,
    storage: crate::storage::Storage,
    cipher: Arc<dyn rustpbx_crypto::FieldCipher>,
}

#[async_trait::async_trait]
impl CallRecordSaver for S3CallRecordSaver {
    async fn save(&self, records: &[CallRecord]) -> Result<Vec<String>> {
        try_join_all(records.iter().map(|record| async move {
            let start_time = Instant::now();
            let call_log_json =
                format_call_record_ciphered(record, self.cipher.as_ref()).await?;
            let filename = format_file_name(&self.root, record);
            let buf_size = call_log_json.len();
            match self.storage.write(&filename, call_log_json.into()).await {
                Ok(_) => {
                    info!(
                        elapsed = start_time.elapsed().as_secs_f64(),
                        filename, buf_size, "upload call record"
                    );
                }
                Err(e) => {
                    warn!(filename, "failed to upload call record: {}", e);
                }
            }

            let path = format!(
                "{}/{}",
                self.bucket.trim_matches('/'),
                filename.trim_start_matches('/')
            );
            Ok(match self.endpoint.as_ref() {
                Some(ep) if !ep.is_empty() => format!("{}/{}", ep.trim_end_matches('/'), path),
                _ => path,
            })
        }))
        .await
    }
}

// ── Unified Call Record Savers ─────────────────────────────────────────────────

/// Shared extraction of typed call-record values used by both the
/// Column order shared by the SeaORM persistence path and raw-SQL savers.
pub(crate) struct CallRecordRow {
    pub call_id: String,
    pub session_id: Option<String>,
    pub direction: String,
    pub status: String,
    pub started_at: DateTimeUtc,
    pub ended_at: Option<DateTimeUtc>,
    pub duration_secs: i32,
    pub from_number: Option<String>,
    pub to_number: Option<String>,
    pub caller_name: Option<String>,
    pub agent_name: Option<String>,
    pub queue: Option<String>,
    pub department_id: Option<i64>,
    pub extension_id: Option<i64>,
    pub sip_trunk_id: Option<i64>,
    pub outbound_sip_trunk_id: Option<i64>,
    pub route_id: Option<i64>,
    pub sip_gateway: Option<String>,
    pub rewrite_original_from: Option<String>,
    pub rewrite_original_to: Option<String>,
    pub caller_uri: Option<String>,
    pub callee_uri: Option<String>,
    pub recording_url: Option<String>,
    pub recording_duration_secs: Option<i32>,
    pub has_transcript: bool,
    pub transcript_status: String,
    pub transcript_language: Option<String>,
    pub tags: Option<Value>,
    pub leg_timeline: Option<Value>,
    pub metadata: Option<Value>,
    pub hangup_reason: Option<String>,
    pub sip_status_code: Option<i32>,
    pub media_loss_pct: Option<f64>,
    pub media_jitter_ms: Option<f64>,
    pub media_rtt_ms: Option<f64>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
}

impl CallRecordRow {
    pub fn from_record(record: &CallRecord) -> Self {
        let details = &record.details;
        let duration_secs = record
            .answer_time
            .map(|answer_time| (record.end_time - answer_time).num_seconds().max(0) as i32)
            .unwrap_or(0);
        let direction = details.direction.trim().to_ascii_lowercase();
        let status = details.status.trim().to_ascii_lowercase();

        let rewrite_original_from = if !details.rewrite.caller_original.is_empty() {
            Some(details.rewrite.caller_original.clone())
        } else {
            None
        };
        let rewrite_original_to = if !details.rewrite.callee_original.is_empty() {
            Some(details.rewrite.callee_original.clone())
        } else {
            None
        };

        let recording_url = details
            .recording_url
            .clone()
            .or_else(|| record.recorder.first().map(|media| media.path.clone()));
        let transcript_status = details
            .transcript_status
            .clone()
            .unwrap_or_else(|| "none".to_string());

        let leg_timeline = if record.leg_timeline.is_empty() {
            None
        } else {
            serde_json::to_value(&record.leg_timeline).ok()
        };

        let metadata = serde_json::to_value(record.persistence_metadata()).ok();

        let caller_uri = crate::models::call_record::normalize_endpoint_uri(&record.caller);
        let callee_uri = crate::models::call_record::normalize_endpoint_uri(&record.callee);
        let media_quality = crate::callrecord::extract_trunk_media_quality(
            metadata.as_ref().and_then(|m| m.get("media_quality")),
            &direction,
        );

        Self {
            call_id: record.call_id.clone(),
            session_id: record.session_id.clone(),
            direction,
            status,
            started_at: record.start_time,
            ended_at: Some(record.end_time),
            duration_secs,
            from_number: details.from_number.clone(),
            to_number: details.to_number.clone(),
            caller_name: details.caller_name.clone(),
            agent_name: details.agent_name.clone(),
            queue: details.queue.clone(),
            department_id: details.department_id,
            extension_id: details.extension_id,
            sip_trunk_id: details.sip_trunk_id,
            outbound_sip_trunk_id: details.outbound_sip_trunk_id,
            route_id: details.route_id,
            sip_gateway: details.sip_gateway.clone(),
            rewrite_original_from,
            rewrite_original_to,
            caller_uri,
            callee_uri,
            recording_url,
            recording_duration_secs: details.recording_duration_secs,
            has_transcript: details.has_transcript,
            transcript_status,
            transcript_language: details.transcript_language.clone(),
            tags: details.tags.clone(),
            leg_timeline,
            metadata,
            hangup_reason: record.hangup_reason.as_ref().map(|r| r.to_string()),
            sip_status_code: if record.status_code > 0 {
                Some(record.status_code as i32)
            } else {
                None
            },
            media_loss_pct: media_quality.0,
            media_jitter_ms: media_quality.1,
            media_rtt_ms: media_quality.2,
            created_at: record.start_time,
            updated_at: record.end_time,
        }
    }
}

/// Default database saver: writes to `rustpbx_call_records` via
/// SeaORM-based saver for the built-in `rustpbx_call_records` table.
pub(crate) struct BuiltinDatabaseSaver {
    pub db: DatabaseConnection,
    pub cipher: Arc<dyn rustpbx_crypto::FieldCipher>,
}

#[async_trait::async_trait]
impl CallRecordSaver for BuiltinDatabaseSaver {
    async fn save(&self, records: &[CallRecord]) -> Result<Vec<String>> {
        database::persist_call_records_with_cipher(&self.db, records, self.cipher.as_ref())
            .await?;
        Ok(records
            .iter()
            .map(|record| format!("rustpbx_call_records/{}", record.call_id))
            .collect())
    }

    async fn save_batch(&self, records: &mut [CallRecord]) -> Result<Vec<String>> {
        if let Err(error) =
            database::persist_call_record_batch_with_cipher(&self.db, records, self.cipher.as_ref())
                .await
        {
            for record in records {
                record.extensions.insert(DatabaseSaveFailed);
            }
            return Err(error);
        }
        for record in records.iter_mut() {
            record.extensions.remove::<DatabaseSaveFailed>();
        }
        Ok(records
            .iter()
            .map(|record| format!("rustpbx_call_records/{}", record.stored_call_id()))
            .collect())
    }
}

/// Raw-SQL database saver: writes the full call-record schema to a
/// configurable table (not necessarily `rustpbx_call_records`).
pub(crate) struct CustomDatabaseSaver {
    pub db: DatabaseConnection,
    pub table_name: String,
}

#[async_trait::async_trait]
impl CallRecordSaver for CustomDatabaseSaver {
    async fn save(&self, records: &[CallRecord]) -> Result<Vec<String>> {
        if !records.is_empty() {
            let mut insert = Query::insert();
            insert
                .into_table(Alias::new(&self.table_name))
                .columns(call_record_columns());
            for record in records {
                let row = CallRecordRow::from_record(record);
                insert.values_panic(build_call_record_values(&row));
            }
            self.db
                .execute_raw(self.db.get_database_backend().build(&insert))
                .await?;
        }
        Ok(records
            .iter()
            .map(|record| format!("{}/{}", self.table_name, record.call_id))
            .collect())
    }
}

/// State for the rotating SQLite saver.
pub(crate) struct RotateState {
    pub current_date: String,
    pub db: DatabaseConnection,
}

/// SQLite daily-rotation saver: writes to `{base}-{YYYYMMDD}.db` files,
/// switching the connection at day boundaries.
pub(crate) struct RotatingSqliteSaver {
    pub base_url: String,
    pub table_name: String,
    pub skip_create_table: bool,
    pub state: Arc<tokio::sync::Mutex<RotateState>>,
}

#[async_trait::async_trait]
impl CallRecordSaver for RotatingSqliteSaver {
    async fn save(&self, records: &[CallRecord]) -> Result<Vec<String>> {
        let today = today_string();
        // Fast path: connection for today already established. The lock is
        // only held for the cheap date check / clone — never across
        // `connect_db`, so a slow rotation cannot stall concurrent savers.
        let db = {
            let st = self.state.lock().await;
            if st.current_date == today {
                st.db.clone()
            } else {
                drop(st);
                self.rotate_to(today).await?
            }
        };
        if !records.is_empty() {
            let mut insert = Query::insert();
            insert
                .into_table(Alias::new(&self.table_name))
                .columns(call_record_columns());
            for record in records {
                let row = CallRecordRow::from_record(record);
                insert.values_panic(build_call_record_values(&row));
            }
            db.execute_raw(db.get_database_backend().build(&insert))
                .await?;
        }
        Ok(records
            .iter()
            .map(|record| format!("{}/{}/{}", self.base_url, self.table_name, record.call_id))
            .collect())
    }
}

impl RotatingSqliteSaver {
    /// Serialize daily database rotation under the state lock so concurrent
    /// callers crossing midnight do not race to open/initialize the same new
    /// SQLite file (`SQLITE_BUSY`). Waiters re-check `current_date` and reuse
    /// the winner's connection immediately.
    async fn rotate_to(&self, today: String) -> Result<DatabaseConnection> {
        let mut st = self.state.lock().await;
        if st.current_date == today {
            return Ok(st.db.clone());
        }
        let url = derive_daily_url(&self.base_url, &today);
        let new_db = crate::models::connect_db(&url, None).await?;
        if !self.skip_create_table {
            create_call_record_table(&new_db, &self.table_name).await?;
        }
        *st = RotateState {
            current_date: today,
            db: new_db.clone(),
        };
        Ok(new_db)
    }
}

// ── Helper: column / value builders ────────────────────────────────────────────

fn call_record_columns() -> Vec<Alias> {
    vec![
        Alias::new("call_id"),
        Alias::new("session_id"),
        Alias::new("display_id"),
        Alias::new("direction"),
        Alias::new("status"),
        Alias::new("started_at"),
        Alias::new("ended_at"),
        Alias::new("duration_secs"),
        Alias::new("from_number"),
        Alias::new("to_number"),
        Alias::new("caller_name"),
        Alias::new("agent_name"),
        Alias::new("queue"),
        Alias::new("department_id"),
        Alias::new("extension_id"),
        Alias::new("sip_trunk_id"),
        Alias::new("outbound_sip_trunk_id"),
        Alias::new("route_id"),
        Alias::new("sip_gateway"),
        Alias::new("rewrite_original_from"),
        Alias::new("rewrite_original_to"),
        Alias::new("caller_uri"),
        Alias::new("callee_uri"),
        Alias::new("recording_url"),
        Alias::new("recording_duration_secs"),
        Alias::new("has_transcript"),
        Alias::new("transcript_status"),
        Alias::new("transcript_language"),
        Alias::new("tags"),
        Alias::new("leg_timeline"),
        Alias::new("metadata"),
        Alias::new("created_at"),
        Alias::new("updated_at"),
        Alias::new("archived_at"),
        Alias::new("hangup_reason"),
        Alias::new("sip_status_code"),
        Alias::new("media_loss_pct"),
        Alias::new("media_jitter_ms"),
        Alias::new("media_rtt_ms"),
    ]
}

// Bind typed values: Postgres rejects text for timestamptz and json columns,
// while SQLite stores these exactly as the old RFC 3339 / JSON strings.
fn build_call_record_values(row: &CallRecordRow) -> Vec<sea_orm::sea_query::SimpleExpr> {
    use sea_orm::sea_query::SimpleExpr;
    vec![
        row.call_id.clone().into(),
        row.session_id.clone().into(),
        None::<String>.into(),
        row.direction.clone().into(),
        row.status.clone().into(),
        row.started_at.into(),
        row.ended_at.into(),
        row.duration_secs.into(),
        row.from_number.clone().into(),
        row.to_number.clone().into(),
        row.caller_name.clone().into(),
        row.agent_name.clone().into(),
        row.queue.clone().into(),
        SimpleExpr::from(row.department_id),
        SimpleExpr::from(row.extension_id),
        SimpleExpr::from(row.sip_trunk_id),
        SimpleExpr::from(row.outbound_sip_trunk_id),
        SimpleExpr::from(row.route_id),
        row.sip_gateway.clone().into(),
        row.rewrite_original_from.clone().into(),
        row.rewrite_original_to.clone().into(),
        row.caller_uri.clone().into(),
        row.callee_uri.clone().into(),
        row.recording_url.clone().into(),
        SimpleExpr::from(row.recording_duration_secs),
        SimpleExpr::from(row.has_transcript),
        row.transcript_status.clone().into(),
        row.transcript_language.clone().into(),
        row.tags.clone().into(),
        row.leg_timeline.clone().into(),
        row.metadata.clone().into(),
        row.created_at.into(),
        row.updated_at.into(),
        None::<DateTimeUtc>.into(),
        row.hangup_reason.clone().into(),
        SimpleExpr::from(row.sip_status_code),
        SimpleExpr::from(row.media_loss_pct),
        SimpleExpr::from(row.media_jitter_ms),
        SimpleExpr::from(row.media_rtt_ms),
    ]
}

/// Create the full 35-column call record table (plus auto-increment `id` PK
/// and basic indexes) if it does not already exist.
pub(crate) async fn create_call_record_table(
    db: &DatabaseConnection,
    table_name: &str,
) -> Result<()> {
    use sea_orm::sea_query::{ColumnDef, Index, Table};
    use sea_orm_migration::schema::*;

    let create = Table::create()
        .table(Alias::new(table_name))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new("id"))
                .big_integer()
                .not_null()
                .primary_key()
                .auto_increment(),
        )
        .col(string_len(Alias::new("call_id"), 255).not_null())
        .col(string_len_null(Alias::new("session_id"), 255))
        .col(string_len_null(Alias::new("display_id"), 255))
        .col(string_len(Alias::new("direction"), 32).not_null())
        .col(string_len(Alias::new("status"), 32).not_null())
        .col(timestamp_with_time_zone(Alias::new("started_at")).not_null())
        .col(timestamp_with_time_zone_null(Alias::new("ended_at")))
        .col(integer(Alias::new("duration_secs")).not_null())
        .col(string_len_null(Alias::new("from_number"), 128))
        .col(string_len_null(Alias::new("to_number"), 128))
        .col(string_len_null(Alias::new("caller_name"), 255))
        .col(string_len_null(Alias::new("agent_name"), 255))
        .col(string_len_null(Alias::new("queue"), 255))
        .col(big_integer_null(Alias::new("department_id")))
        .col(big_integer_null(Alias::new("extension_id")))
        .col(big_integer_null(Alias::new("sip_trunk_id")))
        .col(big_integer_null(Alias::new("outbound_sip_trunk_id")))
        .col(big_integer_null(Alias::new("route_id")))
        .col(string_len_null(Alias::new("sip_gateway"), 255))
        .col(string_len_null(Alias::new("rewrite_original_from"), 255))
        .col(string_len_null(Alias::new("rewrite_original_to"), 255))
        .col(string_len_null(Alias::new("caller_uri"), 255))
        .col(string_len_null(Alias::new("callee_uri"), 255))
        .col(string_len_null(Alias::new("recording_url"), 1024))
        .col(integer_null(Alias::new("recording_duration_secs")))
        .col(boolean(Alias::new("has_transcript")).not_null())
        .col(string_len(Alias::new("transcript_status"), 64).not_null())
        .col(string_len_null(Alias::new("transcript_language"), 64))
        .col(json_null(Alias::new("tags")))
        .col(json_null(Alias::new("leg_timeline")))
        .col(json_null(Alias::new("metadata")))
        .col(timestamp_with_time_zone(Alias::new("created_at")).not_null())
        .col(timestamp_with_time_zone(Alias::new("updated_at")).not_null())
        .col(timestamp_with_time_zone_null(Alias::new("archived_at")))
        .col(string_len_null(Alias::new("hangup_reason"), 64))
        .col(integer_null(Alias::new("sip_status_code")))
        .col(double_null(Alias::new("media_loss_pct")))
        .col(double_null(Alias::new("media_jitter_ms")))
        .col(double_null(Alias::new("media_rtt_ms")))
        .to_owned();

    db.execute_raw(db.get_database_backend().build(&create))
        .await?;

    // Custom CDR databases never run the core migrator, so repair the
    // Postgres column types here as well.
    use crate::models::fix_timestamptz_columns as fix;
    fix::fix_timestamptz_columns(db, table_name, fix::CALL_RECORD_COLUMNS).await?;

    // Add unique index on call_id + basic query indexes (must run after CREATE TABLE)
    let indexes = [
        Index::create()
            .table(Alias::new(table_name))
            .name(format!("idx_{}_call_id", table_name))
            .col(Alias::new("call_id"))
            .unique()
            .to_owned(),
        Index::create()
            .table(Alias::new(table_name))
            .name(format!("idx_{}_session_id", table_name))
            .col(Alias::new("session_id"))
            .to_owned(),
        Index::create()
            .table(Alias::new(table_name))
            .name(format!("idx_{}_started_at", table_name))
            .col(Alias::new("started_at"))
            .to_owned(),
        Index::create()
            .table(Alias::new(table_name))
            .name(format!("idx_{}_status", table_name))
            .col(Alias::new("status"))
            .to_owned(),
    ];
    let manager = sea_orm_migration::SchemaManager::new(db);
    for index in indexes {
        // This runs on every start and MySQL has no CREATE INDEX IF NOT
        // EXISTS, so skip indexes the table already has.
        if let Some(name) = index.get_index_spec().get_name()
            && manager.has_index(table_name, name).await.unwrap_or(false)
        {
            continue;
        }
        let stmt = db.get_database_backend().build(&index);
        if let Err(e) = db.execute_raw(stmt).await {
            warn!("failed to create index on {}: {}", table_name, e);
        }
    }
    info!(table = %table_name, "call record table created");
    Ok(())
}

/// Best-effort addition of columns to an already-existing call record table
/// (created by a previous version, or the current day's rotation file that
/// predates the upgrade). The raw-SQL savers insert these columns
/// unconditionally, so a table without them would fail every CDR write; each
/// ALTER is idempotent in effect — an error (typically "duplicate column")
/// is logged and ignored.
pub(crate) async fn ensure_session_id_column(db: &DatabaseConnection, table_name: &str) {
    use sea_orm::sea_query::{ColumnDef, Table};
    let columns = [
        (
            "session_id",
            ColumnDef::new(Alias::new("session_id"))
                .string_len(255)
                .null()
                .to_owned(),
        ),
        (
            "hangup_reason",
            ColumnDef::new(Alias::new("hangup_reason"))
                .string_len(64)
                .null()
                .to_owned(),
        ),
        (
            "sip_status_code",
            ColumnDef::new(Alias::new("sip_status_code"))
                .integer()
                .null()
                .to_owned(),
        ),
        (
            "media_loss_pct",
            ColumnDef::new(Alias::new("media_loss_pct"))
                .double()
                .null()
                .to_owned(),
        ),
        (
            "media_jitter_ms",
            ColumnDef::new(Alias::new("media_jitter_ms"))
                .double()
                .null()
                .to_owned(),
        ),
        (
            "media_rtt_ms",
            ColumnDef::new(Alias::new("media_rtt_ms"))
                .double()
                .null()
                .to_owned(),
        ),
    ];
    for (_, col) in columns {
        let alter = Table::alter()
            .table(Alias::new(table_name))
            .add_column(col)
            .to_owned();
        if let Err(e) = db
            .execute_raw(db.get_database_backend().build(&alter))
            .await
        {
            tracing::debug!(
                table = %table_name,
                error = %e,
                "column already present on call record table (or ALTER unsupported)"
            );
        }
    }
}

/// Current local date as `YYYYMMDD` string.
pub fn today_string() -> String {
    Utc::now().format("%Y%m%d").to_string()
}

/// Derive a daily SQLite file URL from a base URL.
/// Handles both `sqlite:///path/to/db` and `sqlite:/path/to/db` formats.
/// `sqlite:///config/cdr/cdr.db` → `sqlite:///config/cdr/cdr-{date}.db`
pub fn derive_daily_url(base_url: &str, date: &str) -> String {
    // Try sqlite:// first, then sqlite: (single slash)
    let remaining = base_url
        .strip_prefix("sqlite://")
        .or_else(|| base_url.strip_prefix("sqlite:"));
    let Some(path) = remaining else {
        return base_url.to_string();
    };
    let prefix = if base_url.starts_with("sqlite://") {
        "sqlite://"
    } else {
        "sqlite:"
    };
    // Swap only the file name and keep the directory text as written, so the
    // URL keeps its own separators (`Path::join` would add `\` on Windows).
    let (dir, file) = match path.rfind(std::path::is_separator) {
        Some(index) => path.split_at(index + 1),
        None => ("", path),
    };
    let p = std::path::Path::new(file);
    let stem = p.file_stem().unwrap_or_default().to_string_lossy();
    let ext = p.extension().unwrap_or_default().to_string_lossy();
    let filename = if ext.is_empty() {
        format!("{}-{}", stem, date)
    } else {
        format!("{}-{}.{}", stem, date, ext)
    };
    format!("{}{}{}", prefix, dir, filename)
}

/// Stamp this node's `self_ip` and `hostname` into `record.details.metadata`
/// (if not already present) using the process-wide cached helpers so
/// overflowed records carry the same node identity as records processed by
/// [`CallRecordManager::serve`].
pub(crate) fn stamp_node_identity(record: &mut CallRecord) {
    let metadata = record.details.metadata.get_or_insert_with(Default::default);
    metadata.entry("self_ip".to_string()).or_insert_with(|| {
        let self_ip = crate::proxy::sip_contact::pick_local_interface_ip()
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        serde_json::Value::String(self_ip)
    });
    metadata
        .entry("hostname".to_string())
        .or_insert_with(|| serde_json::Value::String(crate::utils::instance_id()));
}

impl CallRecordManager {
    /// A watch receiver mirroring the manager's [`FlushState`]. Clone it
    /// BEFORE handing the manager to `serve()` (which consumes `self`);
    /// the artifact flush closure observes it for a sustained
    /// `is_settled()` window.
    pub fn flush_state(&self) -> tokio::sync::watch::Receiver<FlushState> {
        self.flush_tx.subscribe()
    }

    pub async fn serve(self) {
        let CallRecordManager {
            batch_size,
            sender,
            overflow,
            stats: _,
            channel_capacity,
            track_queue_latency,
            cancel_token: token,
            mut receiver,
            saver,
            hooks,
            flush_tx,
        } = self;
        // Drop the manager's own sender handle so the channel closes naturally
        // once all external producers (AppState/SipServer on shutdown + active
        // call sessions) have dropped their clones.
        drop(sender);
        let batch_size = batch_size.max(1);
        info!(
            batch_size,
            channel_capacity,
            track_queue_latency,
            "CallRecordManager serving"
        );
        crate::metrics::cdr::set_queue_size(channel_capacity);
        crate::metrics::cdr::set_queue_current(0);
        let mut gauge_interval = tokio::time::interval(Duration::from_secs(5));
        gauge_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let saver = saver.as_ref();
        let hooks = &hooks;
        let overflow = overflow.as_deref();
        let mut records = Vec::with_capacity(batch_size);
        let mut receiver_closed = false;
        let mut shutting_down = false;
        let mut shutdown_timeout: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(pending());

        loop {
            if receiver_closed {
                break;
            }

            records.clear();
            tokio::select! {
                biased;

                _ = &mut shutdown_timeout, if shutting_down => {
                    warn!(
                        pending = receiver.len(),
                        "CallRecordManager shutdown timed out before the channel drained"
                    );
                    break;
                }
                _ = token.cancelled(), if !shutting_down => {
                    shutting_down = true;
                    info!(pending = receiver.len(), "CallRecordManager received shutdown");
                    shutdown_timeout = Box::pin(sleep(Duration::from_secs(5)));
                }
                received = receiver.recv_many(&mut records, batch_size) => {
                    if received == 0 {
                        receiver_closed = true;
                        continue;
                    }
                    // Publish "batch active" before the (possibly slow)
                    // saver + hook processing, so the artifact flush
                    // observer never mistakes a mid-upload batch for idle.
                    let _ = flush_tx.send(FlushState {
                        pending: receiver.len(),
                        batch_active: true,
                    });

                    if track_queue_latency {
                        let now = Instant::now();
                        for record in records.iter_mut() {
                            if let Some(enqueued_at) = record.extensions.remove::<RecordEnqueuedAt>() {
                                crate::metrics::cdr::queue_latency_seconds(
                                    now.duration_since(enqueued_at.0).as_secs_f64(),
                                );
                            }
                        }
                    }

                    let started_at = Instant::now();
                    for record in records.iter_mut() {
                        stamp_node_identity(record);
                    }
                    let enrich_started = Instant::now();
                    for hook in hooks {
                        if let Err(e) = hook.on_record_enrich(&mut records).await {
                            warn!(batch_size = records.len(), "CallRecordHook enrich failed: {}", e);
                        }
                    }
                    let enrich_elapsed = enrich_started.elapsed();

                    let save_started = Instant::now();
                    let save_result = save_with_retry(saver, &mut records).await;
                    let save_elapsed = save_started.elapsed();
                    let save_failed = save_result.is_err();
                    match save_result {
                        Ok(file_names) => {
                            crate::metrics::cdr::pushed(records.len() as u64);
                            if file_names.len() != records.len() {
                                warn!(
                                    batch_size = records.len(),
                                    paths = file_names.len(),
                                    "CallRecordSaver returned an unexpected number of paths"
                                );
                            }
                            for (record, file_name) in records.iter_mut().zip(file_names) {
                                record.details.cdr_file_path = Some(file_name);
                            }
                            info!(
                                elapsed = ?started_at.elapsed(),
                                enrich_ms = enrich_elapsed.as_millis() as u64,
                                save_ms = save_elapsed.as_millis() as u64,
                                batch_size = records.len(),
                                "CallRecordManager saved batch"
                            );
                            true
                        }
                        Err(err) => {
                            crate::metrics::cdr::push_failed(records.len() as u64);
                            let duplicate_call_ids = find_duplicate_call_ids(&records);
                            if !duplicate_call_ids.is_empty() || is_call_id_conflict_error(&err) {
                                tracing::error!(
                                    batch_size = records.len(),
                                    duplicate_call_ids = ?duplicate_call_ids,
                                    first_call_id = records.first().map(|r| r.call_id.as_str()).unwrap_or("-"),
                                    error = %err,
                                    "CallRecordManager batch save hit call_id conflict"
                                );
                            }
                            let mut detail = serde_json::json!({ "batch_size": records.len() });
                            if !duplicate_call_ids.is_empty() {
                                detail["duplicate_call_ids"] = serde_json::json!(duplicate_call_ids);
                            }
                            // The call record IS the record here — nothing to
                            // attach a trace to; error! + db_write_failed
                            // webhook is the only signal.
                            crate::db_report::report_db_write_failure_with_detail(
                                "rustpbx_call_records",
                                "insert",
                                duplicate_call_ids.first().copied(),
                                &err,
                                Some(detail),
                                crate::db_report::THROTTLE_COOLDOWN,
                            );
                            false
                        }
                    };

                    let completed_started = Instant::now();

                    // The completed hooks run for save-failed records too:
                    // recording archive/upload and their failure markers are
                    // database-independent and self-heal through the retry
                    // worker, while the hook-internal row write-backs are
                    // gated off by the saver's `DatabaseSaveFailed` stamp.
                    // They run BEFORE the overflow drain so the archived
                    // snapshot carries their metadata side-effects.
                    for hook in hooks {
                        if let Err(e) = hook.on_record_completed(&mut records).await {
                            warn!(batch_size = records.len(), "CallRecordHook failed: {}", e);
                        }
                    }
                    if save_failed
                        && let Some(overflow) = overflow
                    {
                        let count = records.len();
                        for mut record in records.drain(..) {
                            stamp_node_identity(&mut record);
                            overflow.on_overflow(record);
                        }
                        warn!(
                            batch_size = count,
                            reason = "save_failed",
                            "CallRecordManager routed failed batch to overflow handler"
                        );
                    }

                    // Batch fully processed (saver + all hooks — including
                    // the slow media uploads): publish idle so the artifact
                    // flush can observe a settled window.
                    let _ = flush_tx.send(FlushState {
                        pending: receiver.len(),
                        batch_active: false,
                    });
                    let completed_elapsed = completed_started.elapsed();
                    let total_elapsed = started_at.elapsed();
                    if total_elapsed >= Duration::from_millis(200) {
                        warn!(
                            batch_size = records.len(),
                            total_ms = total_elapsed.as_millis() as u64,
                            enrich_ms = enrich_elapsed.as_millis() as u64,
                            save_ms = save_elapsed.as_millis() as u64,
                            completed_ms = completed_elapsed.as_millis() as u64,
                            "CallRecordManager slow batch breakdown"
                        );
                    }
                }
                _ = gauge_interval.tick(), if !shutting_down => {
                    crate::metrics::cdr::set_queue_current(receiver.len());
                }
            }
        }
        receiver.close();
        if let Some(overflow) = overflow {
            let mut drained = 0usize;
            while let Ok(mut record) = receiver.try_recv() {
                stamp_node_identity(&mut record);
                overflow.on_overflow(record);
                drained += 1;
            }
            if drained > 0 {
                warn!(
                    drained,
                    "CallRecordManager drained remaining queued records to overflow handler on exit"
                );
            }
            overflow.flush();
        }
        // Terminal state: whatever the exit path (queue drained, or the 5s
        // shutdown cap broke out with pending left), publish idle + drop
        // the sender so flush observers settle instead of waiting on a
        // frozen busy snapshot for the whole budget.
        let _ = flush_tx.send(FlushState {
            pending: receiver.len(),
            batch_active: false,
        });
        drop(flush_tx);
        info!(pending = receiver.len(), "CallRecordManager exiting");
    }
}

fn find_duplicate_call_ids(records: &[CallRecord]) -> Vec<&str> {
    let mut seen = std::collections::HashSet::with_capacity(records.len());
    let mut dups = Vec::new();
    for record in records {
        let id = record.call_id.as_str();
        if !seen.insert(id) && !dups.contains(&id) {
            dups.push(id);
        }
    }
    dups
}

fn is_call_id_conflict_error(err: &anyhow::Error) -> bool {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<sea_orm::DbErr>())
        .and_then(sea_orm::DbErr::sql_err)
        .is_some_and(|sql_err| matches!(sql_err, sea_orm::SqlErr::UniqueConstraintViolation(_)))
}

// ── Model conversion ──────────────────────────────────────────────────

impl From<rustpbx_models::call_record::Model> for CallRecord {
    fn from(val: rustpbx_models::call_record::Model) -> Self {
        let timestamp = |key: &str| {
            let raw = val.metadata.as_ref()?.get(key)?.as_str()?;
            match chrono::DateTime::parse_from_rfc3339(raw) {
                Ok(time) => Some(time.with_timezone(&Utc)),
                Err(err) => {
                    warn!(call_id = %val.call_id, field = key, error = %err,
                        "invalid persisted call timestamp");
                    None
                }
            }
        };
        let start_time = timestamp("start_time").unwrap_or(val.started_at);
        let end_time = timestamp("end_time").unwrap_or(val.ended_at.unwrap_or(val.started_at));
        let ring_time = timestamp("ring_time");
        let answer_time = timestamp("answer_time");
        let status_code = val.sip_status_code.and_then(|code| match u16::try_from(code) {
            Ok(code) => Some(code),
            Err(err) => {
                warn!(call_id = %val.call_id, error = %err, "invalid persisted SIP status code");
                None
            }
        }).unwrap_or_default();
        let hangup_reason = val
            .hangup_reason
            .as_deref()
            .and_then(|reason| match reason.parse() {
                Ok(reason) => Some(reason),
                Err(err) => {
                    warn!(call_id = %val.call_id, error = %err, "invalid persisted hangup reason");
                    None
                }
            });
        let details = CallDetails {
            direction: val.direction,
            status: val.status,
            from_number: val.from_number.clone(),
            to_number: val.to_number.clone(),
            caller_name: val.caller_name,
            agent_name: val.agent_name,
            queue: val.queue,
            department_id: val.department_id,
            extension_id: val.extension_id,
            sip_trunk_id: val.sip_trunk_id,
            outbound_sip_trunk_id: val.outbound_sip_trunk_id,
            route_id: val.route_id,
            sip_gateway: val.sip_gateway,
            // The SQL model has no peer columns; peers live in the JSON savers'
            // payloads only.
            caller_peer: None,
            callee_peer: None,
            recording_url: val.recording_url,
            recording_duration_secs: val.recording_duration_secs,
            has_transcript: val.has_transcript,
            transcript_status: Some(val.transcript_status),
            transcript_language: val.transcript_language,
            tags: val.tags,
            metadata: val.metadata.and_then(|v| serde_json::from_value(v).ok()),
            cdr_file_path: None,
            rewrite: CallRecordRewrite {
                caller_original: val.rewrite_original_from.unwrap_or_default(),
                caller_final: String::new(),
                callee_original: val.rewrite_original_to.unwrap_or_default(),
                callee_final: String::new(),
                contact: None,
                destination: None,
            },
            last_error: None,
        };

        let leg_timeline = val
            .leg_timeline
            .and_then(|json| serde_json::from_value(json).ok())
            .unwrap_or_default();

        CallRecord {
            call_id: val.call_id,
            session_id: val.session_id,
            start_time,
            ring_time,
            answer_time,
            end_time,
            caller: val
                .caller_uri
                .unwrap_or_else(|| val.from_number.unwrap_or_default()),
            callee: val
                .callee_uri
                .unwrap_or_else(|| val.to_number.unwrap_or_default()),
            status_code,
            hangup_reason,
            hangup_messages: Vec::new(),
            recorder: Vec::new(),
            sip_leg_roles: std::collections::HashMap::new(),
            leg_timeline,
            details,
            extensions: http::Extensions::new(),
        }
    }
}

/// Trunk-facing media quality extracted from a CDR's `media_quality` JSON
/// (`[{"side":"A","loss_pct":..,"jitter_us":..,"rtt_us":..}, ..]`).
///
/// The trunk-facing leg is A (caller) for inbound calls and B (callee) for
/// outbound calls — the carrier side of the conversation. Returns `None`
/// when the report array is missing or no leg entry exists.
pub fn extract_trunk_media_quality(
    media_quality: Option<&serde_json::Value>,
    direction: &str,
) -> (Option<f64>, Option<f64>, Option<f64>) {
    let Some(arr) = media_quality.and_then(|v| v.as_array()) else {
        return (None, None, None);
    };
    let preferred = if direction.eq_ignore_ascii_case("outbound") {
        "B"
    } else {
        "A"
    };
    let pick = |want: &str| {
        arr.iter()
            .find(|leg| leg.get("side").and_then(|s| s.as_str()) == Some(want))
    };
    let leg = pick(preferred).or_else(|| pick(if preferred == "B" { "A" } else { "B" }));
    match leg {
        Some(leg) => {
            let loss = leg.get("loss_pct").and_then(|v| v.as_f64());
            let jitter = leg
                .get("jitter_us")
                .and_then(|v| v.as_f64())
                .map(|us| us / 1000.0);
            let rtt = leg
                .get("rtt_us")
                .and_then(|v| v.as_f64())
                .map(|us| us / 1000.0);
            (loss, jitter, rtt)
        }
        None => (None, None, None),
    }
}

/// Mask the sensitive columns of database row views in place. Pure CPU —
/// runs after deciphering, before the row is surfaced to the console.
/// Mirror of [`decipher_call_record_models`]: same field set — the six
/// number/URI columns only. Nesting bags restore raw: `metadata.user_data`
/// is addressed business data (kz_ani drives screen pop and post-call
/// business closure) and `leg_timeline` is PBX diagnostic structure —
/// masking is a UI-display concern for the number columns, not a data-path
/// transform.
pub fn mask_call_record_models(
    models: &mut [rustpbx_models::call_record::Model],
    masker: &rustpbx_crypto::masking::DefaultMasker,
) {
    for model in models.iter_mut() {
        for slot in [
            &mut model.from_number,
            &mut model.to_number,
            &mut model.rewrite_original_from,
            &mut model.rewrite_original_to,
            &mut model.caller_uri,
            &mut model.callee_uri,
        ] {
            if let Some(text) = slot.as_deref() {
                *slot = Some(masker.mask(text));
            }
        }
    }
}

/// Mask the sensitive fields of a parsed [`CallRecord`] in place (CDR files
/// and file-derived payloads). Same field set as the storage walk; the
/// metadata bag is deliberately untouched.
pub fn mask_call_record(record: &mut CallRecord, masker: &rustpbx_crypto::masking::DefaultMasker) {
    record.caller = masker.mask(&record.caller);
    record.callee = masker.mask(&record.callee);
    if let Some(v) = record.details.from_number.as_mut() {
        *v = masker.mask(v);
    }
    if let Some(v) = record.details.to_number.as_mut() {
        *v = masker.mask(v);
    }
    for slot in [
        &mut record.details.rewrite.caller_original,
        &mut record.details.rewrite.caller_final,
        &mut record.details.rewrite.callee_original,
        &mut record.details.rewrite.callee_final,
    ] {
        *slot = masker.mask(slot);
    }
    for slot in [
        &mut record.details.rewrite.contact,
        &mut record.details.rewrite.destination,
    ] {
        if let Some(v) = slot.as_mut() {
            *v = masker.mask(v);
        }
    }
}

/// Restore a decoded nested bag (object / array) into the row's metadata,
/// falling back to the plain string when it does not parse (legacy string
/// bag surfaced as-is).
fn insert_metadata_leaf(
    model: &mut rustpbx_models::call_record::Model,
    key: &str,
    decoded: String,
) {
    let restored = match serde_json::from_str::<serde_json::Value>(&decoded) {
        Ok(value) => value,
        Err(_) => serde_json::Value::String(decoded),
    };
    if let Some(map) = model
        .metadata
        .get_or_insert_with(Default::default)
        .as_object_mut()
    {
        map.insert(key.to_string(), restored);
    }
}

/// Restore a decoded whole-column value (array / object) into the row's
/// `leg_timeline` column, falling back to the plain string.
fn insert_timeline(model: &mut rustpbx_models::call_record::Model, decoded: String) {
    model.leg_timeline = Some(match serde_json::from_str(&decoded) {
        Ok(value) => value,
        Err(_) => serde_json::Value::String(decoded),
    });
}
