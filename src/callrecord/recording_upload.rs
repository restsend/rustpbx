use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, anyhow};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use bytes::Bytes;
use object_store::{Attribute, Attributes, PutOptions};
use serde_json::json;
use tracing::{info, warn};

use super::recording_artifacts::{SegmentReadySnapshot, upload_success_marker_path, write_upload_marker};

use crate::{
    call_errors::{ErrSeverity, TraceEvent, TraceKind, append_trace},
    callrecord::{
        CallRecord, CallRecordHook, CallRecordMedia, UploadFailedMarker, is_direct_child_of_root,
    },
    config::{RecordingPolicy, RecordingType},
    models::call_record::extract_sip_username,
    rwi::{RwiGatewayRef, proto::RecordingMetadata},
    storage::{Storage, StorageConfig},
};

/// `metadata["trace"]` codes for the recording upload lifecycle. Codes that
/// only mark neutral / successful transitions (`recording.queued`,
/// `recording.uploaded`, `recording.retry_succeeded`) are carried on
/// `TraceKind::Recording` entries with `severity: info`; every failure code
/// stays on `TraceKind::Error` (severity warn/error) so degraded recordings
/// keep the red "Error" treatment in the CDR timeline. `detail` holds the
/// structured context (path/bucket/key/address/error/attempts).
pub mod recording_trace_codes {
    /// `[recording]` policy absent while media artifacts exist — explains a
    /// CDR that keeps local file paths.
    pub const POLICY_MISSING: &str = "recording.policy_missing";
    /// Upload storage could not be built or no target matched (e.g. a
    /// partial `access_key`/`secret_key` pair, missing bucket override).
    pub const STORAGE_UNAVAILABLE: &str = "recording.storage_unavailable";
    /// The local media file vanished before it could be uploaded.
    pub const MEDIA_MISSING: &str = "recording.media_missing";
    /// S3 upload queue full — local file retained, upload not retried by the
    /// queue (still eligible for marker-based retry on failure).
    pub const CHANNEL_FULL: &str = "recording.channel_full";
    /// The background uploader stopped (policy reload / shutdown).
    pub const UPLOADER_STOPPED: &str = "recording.uploader_stopped";
    /// An upload attempt failed (initial HTTP/S3 attempt or retry).
    pub const UPLOAD_FAILED: &str = "recording.upload_failed";
    /// A recording artifact was successfully queued for background upload —
    /// evidence that the pipeline accepted it even when the process later
    /// died / restarted before the upload ran.
    pub const QUEUED: &str = "recording.queued";
    /// An upload attempt succeeded (initial or retry).
    pub const UPLOADED: &str = "recording.uploaded";
    /// A previously failed upload succeeded via the retry worker.
    pub const RETRY_SUCCEEDED: &str = "recording.retry_succeeded";
    /// A recorder was installed (auto full-call or app-driven segment).
    pub const STARTED: &str = "recording.started";
    /// A recording segment was stopped and finalized (path + duration).
    pub const STOPPED: &str = "recording.stopped";
    /// The auto recorder failed to install (no media profile / output path).
    pub const START_FAILED: &str = "recording.start_failed";
    /// Stopping the recorder failed; the segment may not be finalized.
    pub const STOP_FAILED: &str = "recording.stop_failed";
    /// Auto recording was skipped for this call (e.g. routed app exempted by
    /// `[recording].auto_start_except`).
    pub const AUTOSTART_SKIPPED: &str = "recording.autostart_skipped";
    /// The agent-connect hook skipped its work because the global agent status
    /// no longer looked like this call's ringing state (ring-timeout release or
    /// a duplicate connect). Explains a CDR whose agent stage has no segment.
    pub const AGENT_CONNECT_SKIPPED: &str = "recording.agent_connect_skipped";
    /// The agent-connect hook recognized its own answer even though a
    /// client-reported busy (cluster/presence sync) had overwritten the
    /// dispatch-bound ringing state, and preserved the agent recording start.
    pub const AGENT_CONNECT_RACE_RESCUED: &str = "recording.agent_connect_race_rescued";
    /// The agent-connect hook could not take the database writer lock (or
    /// reconcile the shared agent state) and decided on the registry snapshot
    /// instead: the agent recording start never waits on a database write.
    /// `detail.stage` names the step that degraded, `detail.error` the
    /// database error. Explains a segment that started while the shared
    /// status writes were failing.
    pub const AGENT_CONNECT_DEGRADED: &str = "recording.agent_connect_degraded";
    /// The queue's dispatch claim (recording reservation) was still held at the
    /// agent answer even though the shared status showed a foreign/stale state —
    /// the recording start was preserved and the binding repaired BEST-EFFORT.
    /// `detail.binding` says what happened: `rebound` (foreign binding was dead
    /// and was stolen back to this call), `kept_live_foreign` (a LIVE foreign
    /// binding was left untouched — never steal a live call), or
    /// `rebound_ringing` (a non-bound state was normalized to Ringing{this}).
    pub const AGENT_CONNECT_REBOUND: &str = "recording.agent_connect_rebound";
    /// The on-demand agent segment start was skipped (recording disabled,
    /// policy full-call recording active, segment owned by an upstream peer,
    /// live session handle unavailable, ...). `detail.reason` says which.
    pub const AGENT_SEGMENT_SKIPPED: &str = "recording.agent_segment_skipped";
    /// A peer's `record.stop_segment` matched no active or completed agent
    /// segment on this node — the promised recording never started here (or
    /// the identity diverged). The 404 answer is deliberate; the trace makes
    /// it visible in the CDR timeline.
    pub const PEER_SEGMENT_STOP_NOT_FOUND: &str = "recording.peer_segment_stop_not_found";
    /// Forwarding a `record.stop_segment` to the upstream peer failed after
    /// all retries — the segment boundary (and possibly the artifact) is lost.
    pub const PEER_SEGMENT_STOP_FAILED: &str = "recording.peer_segment_stop_failed";
}

/// Shared handle to the `[recording]` policy. The SIP server swaps the inner
/// value on hot-reload (`reload_recording_settings` / `reload_proxy_config`),
/// so upload paths observe the current policy without a restart.
pub type RecordingPolicySlot = Arc<ArcSwap<Option<RecordingPolicy>>>;

/// One resolved S3 upload target: the live [`Storage`] plus the URL/key
/// parameters (bucket, endpoint, vendor, key prefix) it was built from.
/// The default target is derived from the main `[recording]` fields; a
/// per-source target from its `[recording.sources.<tag>]` entry.
#[derive(Clone)]
pub struct S3TargetSpec {
    pub storage: Storage,
    pub bucket: String,
    pub endpoint: Option<String>,
    pub vendor: Option<crate::storage::S3Vendor>,
    pub root: Option<String>,
}

impl S3TargetSpec {
    /// Remote URL of `key` in this target (virtual-host style for Aliyun,
    /// path style otherwise; `s3://{bucket}/{key}` without an endpoint).
    pub fn s3_url(&self, key: &str) -> String {
        RecordingUploadHook::s3_url_str(
            self.endpoint.as_deref(),
            self.vendor.as_ref() == Some(&crate::storage::S3Vendor::Aliyun),
            &self.bucket,
            key,
        )
    }
}

/// Upload targets derived from one `[recording]` policy revision: the
/// default S3/HTTP storage plus optional per-source S3 overrides. Media is
/// routed by its canonical source tag (see [`media_source_tag`]); tags
/// without an override (or whose override failed to build) fall back to the
/// default target.
#[derive(Default)]
pub struct RecordingTargets {
    recording_type: RecordingType,
    /// Default target: S3 spec in `s3` mode.
    default: Option<S3TargetSpec>,
    /// HTTP uploader in `http` mode (per-source overrides unsupported).
    http: Option<Storage>,
    /// Per-source S3 overrides keyed by normalized canonical source tag.
    by_tag: HashMap<String, S3TargetSpec>,
}

impl RecordingTargets {
    pub fn recording_type(&self) -> RecordingType {
        self.recording_type
    }

    /// Target for a media entry tagged `tag` (canonical source name); `None`
    /// tags and unmapped/failed tags resolve to the default target.
    pub fn spec_for_tag(&self, tag: Option<&str>) -> Option<&S3TargetSpec> {
        let normalized = tag
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(|tag| tag.to_ascii_lowercase());
        normalized
            .and_then(|tag| self.by_tag.get(&tag))
            .or(self.default.as_ref())
    }

    /// Primary upload storage: the default S3 target in `s3` mode or the
    /// HTTP uploader in `http` mode; `None` for local/sipflow.
    pub fn default_storage(&self) -> Option<Storage> {
        match (&self.default, &self.http) {
            (Some(spec), _) => Some(spec.storage.clone()),
            (None, Some(http)) => Some(http.clone()),
            _ => None,
        }
    }

    pub fn http_storage(&self) -> Option<&Storage> {
        self.http.as_ref()
    }

    /// All S3 targets (default first, then per-source overrides) — the
    /// presign candidate set for on-demand download URLs.
    pub fn s3_targets(&self) -> impl Iterator<Item = &S3TargetSpec> {
        self.default
            .iter()
            .chain(self.by_tag.values())
    }
}

/// Canonical source tag used to route a media entry to its upload target:
/// the segment's `segment_type` extra classified through
/// [`crate::callrecord::RecordingSource`]. The dialplan-level whole-call
/// artifact (`track_id = "mixed"`) has no segment bookkeeping and maps to
/// `full`; entries without a tag do too. Custom tags classify as `external`.
pub(crate) fn media_source_tag(media: &CallRecordMedia) -> String {
    let raw_tag = if media.track_id == "mixed" {
        None
    } else {
        media
            .extra
            .as_ref()
            .and_then(|extra| extra.get("segment_type"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
    };
    crate::callrecord::RecordingSource::classify(raw_tag.unwrap_or("full"))
        .as_str()
        .to_string()
}

/// Whether the record carries non-signaling media artifacts (recording WAV
/// segments / mixed track) — upload trace events are only worth writing for
/// calls that actually produced a recording.
fn has_recorded_media(record: &CallRecord) -> bool {
    record
        .recorder
        .iter()
        .any(|media| media.track_id != "signaling")
}

/// Late-bound `[recording]` policy + derived upload storage, shared between
/// the upload hook, the background S3 uploader, the retry worker and the
/// console (on-demand presigned URLs). The storage is rebuilt lazily whenever
/// the slot content changes.
pub struct RecordingUploadRuntime {
    slot: RecordingPolicySlot,
    cached: parking_lot::Mutex<(String, Option<Arc<RecordingTargets>>)>,
}

impl RecordingUploadRuntime {
    pub fn new(slot: RecordingPolicySlot) -> Self {
        Self {
            slot,
            cached: parking_lot::Mutex::new((String::new(), None)),
        }
    }

    /// Standalone runtime seeded with a fixed policy (tests, embedded callers
    /// without a server slot).
    pub fn for_policy(policy: Option<RecordingPolicy>) -> Self {
        Self::new(Arc::new(ArcSwap::new(Arc::new(policy))))
    }

    /// Current `[recording]` policy, if any. `None` when the section is
    /// absent (upload paths become no-ops).
    pub fn policy(&self) -> Option<RecordingPolicy> {
        self.slot.load().as_ref().clone()
    }

    /// Current policy + full upload target set, rebuilding when the policy
    /// changed since the last call. Returns `None` when the recording section
    /// is absent or the mode needs no uploads (local/sipflow).
    pub fn resolve_targets(&self) -> Result<Option<(RecordingPolicy, Arc<RecordingTargets>)>> {
        let Some(policy) = self.policy() else {
            return Ok(None);
        };
        let signature = format!("{policy:?}");
        let mut cached = self.cached.lock();
        if cached.0 != signature {
            let targets = match build_recording_targets(&policy) {
                Ok(targets) => Arc::new(targets),
                Err(err) => {
                    tracing::error!(%err, "failed to rebuild recording upload storage");
                    return Err(err);
                }
            };
            if cached.0.is_empty() {
                info!("recording upload storage initialised");
            } else {
                info!("recording upload storage rebuilt after policy reload");
            }
            cached.1 = Some(targets);
            cached.0 = signature;
        }
        Ok(cached.1.clone().map(|targets| (policy, targets)))
    }

    /// Current policy + primary upload storage (default S3 target / HTTP
    /// uploader), for callers that do not care about per-source routing.
    pub fn resolve(&self) -> Result<Option<(RecordingPolicy, Option<Storage>)>> {
        Ok(self
            .resolve_targets()?
            .map(|(policy, targets)| (policy, targets.default_storage())))
    }

    /// Test-only: pre-seed the targets cache so `resolve()` returns the given
    /// storage as the default target for this policy signature without
    /// deriving it from the mode (unit tests drive the manager with a local
    /// object store).
    #[cfg(test)]
    pub(crate) fn seed_storage(&self, policy: &RecordingPolicy, storage: Storage) {
        self.seed_targets(
            policy,
            RecordingTargets {
                recording_type: RecordingType::S3,
                default: Some(S3TargetSpec {
                    storage,
                    bucket: policy.bucket.clone().unwrap_or_default(),
                    endpoint: policy.endpoint.clone(),
                    vendor: policy.vendor.clone(),
                    root: policy.root.clone(),
                }),
                http: None,
                by_tag: HashMap::new(),
            },
        );
    }

    /// Test-only: pre-seed the full targets cache (default + per-source).
    #[cfg(test)]
    pub(crate) fn seed_targets(&self, policy: &RecordingPolicy, targets: RecordingTargets) {
        let mut cached = self.cached.lock();
        cached.0 = format!("{policy:?}");
        cached.1 = Some(Arc::new(targets));
    }
}

/// Build one S3 target spec from its parameters. `Storage::new` rejects a
/// partial access/secret pair; omitting both selects anonymous/public access.
#[allow(clippy::too_many_arguments)]
fn build_s3_spec(
    vendor: Option<crate::storage::S3Vendor>,
    bucket: String,
    region: Option<String>,
    access_key: Option<String>,
    secret_key: Option<String>,
    endpoint: Option<String>,
    root: Option<String>,
) -> Result<S3TargetSpec> {
    let endpoint = endpoint
        .as_deref()
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty())
        .map(str::to_string);
    let storage = Storage::new(&StorageConfig::S3 {
        vendor: vendor.clone().unwrap_or_default(),
        bucket: bucket.clone(),
        region: region.unwrap_or_default(),
        access_key,
        secret_key,
        endpoint: endpoint.clone(),
        prefix: None,
    })?;
    Ok(S3TargetSpec {
        storage,
        bucket,
        endpoint,
        vendor,
        root,
    })
}

fn normalize_source_tag(tag: &str) -> String {
    tag.trim().to_ascii_lowercase()
}

/// Build the upload target set described by a policy: the default S3/HTTP
/// storage from the main section fields plus per-source S3 overrides. A
/// default-target construction error fails the build (historical behavior:
/// `Storage::new` errors fail fast); a per-source entry that fails to build
/// is dropped with an error log and its source falls back to the default
/// target. Per-source overrides apply only in `s3` mode.
fn build_recording_targets(policy: &RecordingPolicy) -> Result<RecordingTargets> {
    let mut targets = RecordingTargets {
        recording_type: policy.effective_recording_type(),
        ..Default::default()
    };
    match targets.recording_type {
        RecordingType::S3 => {
            targets.default = Some(build_s3_spec(
                policy.vendor.clone(),
                policy.bucket.clone().unwrap_or_default(),
                policy.region.clone(),
                policy.access_key.clone(),
                policy.secret_key.clone(),
                policy.endpoint.clone(),
                policy.root.clone(),
            )?);
            let Some(sources) = policy.sources.as_ref().filter(|sources| !sources.is_empty())
            else {
                return Ok(targets);
            };
            for (tag, source_target) in sources {
                let normalized = normalize_source_tag(tag);
                match build_s3_spec(
                    source_target.vendor.clone(),
                    source_target.bucket.clone(),
                    source_target.region.clone(),
                    source_target.access_key.clone(),
                    source_target.secret_key.clone(),
                    source_target.endpoint.clone(),
                    source_target.root.clone(),
                ) {
                    Ok(spec) => {
                        targets.by_tag.insert(normalized, spec);
                    }
                    Err(err) => {
                        tracing::error!(
                            tag = %tag,
                            %err,
                            "failed to build [recording.sources] target; \
                             this source falls back to the default bucket"
                        );
                    }
                }
            }
        }
        RecordingType::Http => {
            if policy.sources.as_ref().is_some_and(|sources| !sources.is_empty()) {
                warn!(
                    "[recording].sources requires type = \"s3\"; ignoring per-source targets"
                );
            }
            targets.http = policy
                .http_upload_config()
                .map(Storage::from_http)
                .transpose()?;
        }
        RecordingType::Local | RecordingType::Sipflow => {
            if policy.sources.as_ref().is_some_and(|sources| !sources.is_empty()) {
                warn!(
                    ty = ?targets.recording_type,
                    "[recording].sources requires type = \"s3\"; ignoring per-source targets"
                );
            }
        }
    }
    Ok(targets)
}

/// Build one recording-upload lifecycle trace event. `ts` is the millisecond
/// offset from the call start when known (hook-time events); post-call async
/// events (upload manager, retry worker) carry `ts = 0` because the call
/// start time is no longer available there.
///
/// The trace kind follows the code: neutral/success codes (started/stopped,
/// `recording.queued`, `recording.uploaded`, `recording.retry_succeeded`,
/// `recording.autostart_skipped`) are `TraceKind::Recording`
/// entries; every failure code stays a `TraceKind::Error` entry so the CDR
/// timeline keeps flagging degraded recordings as errors.
pub(crate) fn recording_trace_event(
    severity: ErrSeverity,
    code: &'static str,
    message: impl Into<String>,
    call_start_time: Option<chrono::DateTime<chrono::Utc>>,
    detail: serde_json::Value,
) -> TraceEvent {
    let kind = match code {
        recording_trace_codes::QUEUED
        | recording_trace_codes::UPLOADED
        | recording_trace_codes::RETRY_SUCCEEDED
        | recording_trace_codes::STARTED
        | recording_trace_codes::STOPPED
        | recording_trace_codes::AUTOSTART_SKIPPED => TraceKind::Recording,
        _ => TraceKind::Error,
    };
    let mut event = TraceEvent::new(kind, message)
        .severity(severity)
        .code(code)
        .detail(detail);
    if let Some(start) = call_start_time {
        event.ts = (chrono::Utc::now() - start).num_milliseconds().max(0);
    }
    event
}

/// Append pre-built trace events to the persisted CDR row. No-op without a
/// database handle or call id, and when the row does not exist (`[callrecord]`
/// s3/http/local storages keep no database row — the trace stays in the logs
/// and the `.upload_failed.*` markers).
async fn append_recording_trace_db(
    cipher: Option<&dyn rustpbx_crypto::FieldCipher>,
    db: Option<&sea_orm::DatabaseConnection>,
    call_id: Option<&str>,
    events: &[TraceEvent],
) {
    let (Some(db), Some(call_id)) = (db, call_id) else {
        return;
    };
    if events.is_empty() {
        return;
    }
    let values = events
        .iter()
        .filter_map(|event| serde_json::to_value(event).ok())
        .collect::<Vec<_>>();
    if let Err(err) = crate::callrecord::database::append_call_trace(db, call_id, values, cipher).await {
        warn!(call_id, %err, "failed to append recording trace to call record");
    }
}

/// Post-save trace for one record: append in-memory when metadata already
/// exists (keeps direct-call tests consistent) and patch the persisted row,
/// because `on_record_completed` runs *after* `CallRecordSaver::save`.
async fn trace_post_save(
    record: &mut CallRecord,
    cipher: Option<&dyn rustpbx_crypto::FieldCipher>,
    db: Option<&sea_orm::DatabaseConnection>,
    event: TraceEvent,
) {
    if let Some(metadata) = record.details.metadata.as_mut() {
        append_trace(metadata, event.clone());
    }
    append_recording_trace_db(cipher, db, record.database_writeback_id(), &[event]).await;
}

/// One queued background S3 upload: the local file plus the canonical source
/// tag selecting its target bucket (`[recording].sources` override or the
/// default). `call_id` / `call_start_time` let the async manager append CDR
/// trace events after the hooks are long gone.
#[derive(Debug, Clone)]
pub(crate) struct PendingRecordingUpload {
    pub path: PathBuf,
    pub source_tag: String,
    pub call_id: Option<String>,
    pub call_start_time: Option<chrono::DateTime<chrono::Utc>>,
    /// What the segment's ready notification needs, kept with the failure
    /// marker when the queued upload fails (see `SegmentReadySnapshot`).
    pub segment: Option<crate::callrecord::SegmentReadySnapshot>,
}

pub struct RecordingUploadHook {
    /// Late-bound `[recording]` policy + upload storage; re-resolved on every
    /// batch so config hot-reloads take effect without a restart.
    runtime: Arc<RecordingUploadRuntime>,
    rwi_gateway: Option<RwiGatewayRef>,
    s3_upload_sender: Option<tokio::sync::mpsc::Sender<PendingRecordingUpload>>,
    /// Optional main-DB handle used to patch the persisted CDR row
    /// (`metadata["trace"]` upload lifecycle events, HTTP `recording_url`
    /// write-back) after `CallRecordSaver::save` already ran. `None` in
    /// tests and DB-less deployments.
    db: Option<sea_orm::DatabaseConnection>,
    /// Field cipher for the persisted-row trace patch.
    cipher: Option<Arc<dyn rustpbx_crypto::FieldCipher>>,
}

pub struct RecordingUploadManager {
    runtime: Arc<RecordingUploadRuntime>,
    receiver: tokio::sync::mpsc::Receiver<PendingRecordingUpload>,
    /// See [`RecordingUploadHook::db`] — trace patches for async uploads.
    db: Option<sea_orm::DatabaseConnection>,
    /// See [`RecordingUploadHook::cipher`].
    cipher: Option<Arc<dyn rustpbx_crypto::FieldCipher>>,
}

const RECORDING_UPLOAD_CHANNEL_CAPACITY: usize = 65_536;

impl RecordingUploadHook {
    /// Builds the hook plus (in S3 mode) the background upload manager and the
    /// shared storage handle. The storage clone is returned so callers can
    /// expose it for on-demand presigned URL generation.
    pub fn new(
        policy: RecordingPolicy,
    ) -> Result<(Self, Option<RecordingUploadManager>, Option<Storage>)> {
        Self::with_runtime(Arc::new(RecordingUploadRuntime::for_policy(Some(
            policy,
        ))))
    }

    /// Same as [`Self::new`] but attached to a shared late-bound runtime, so
    /// the hook, the background manager and the retry worker all follow
    /// `[recording]` policy hot-reloads.
    pub fn with_runtime(
        runtime: Arc<RecordingUploadRuntime>,
    ) -> Result<(Self, Option<RecordingUploadManager>, Option<Storage>)> {
        // No DB handle: the trace patch never runs, so the cipher value is
        // irrelevant — identity keeps the required-parameter shape.
        Self::with_runtime_and_db(runtime, None, Arc::new(rustpbx_crypto::IdentityCipher))
    }

    /// Like [`Self::with_runtime`] with a main-DB handle for post-save CDR
    /// trace patches and HTTP `recording_url` write-back.
    ///
    /// The field cipher is required, not optional: the CDR saver seals the
    /// whole `metadata.trace` array with it, so a hook built without one
    /// could not append (its appends degrade to a no-op on sealed rows).
    /// Pass the identity cipher when field encryption is off.
    pub fn with_runtime_and_db(
        runtime: Arc<RecordingUploadRuntime>,
        db: Option<sea_orm::DatabaseConnection>,
        cipher: Arc<dyn rustpbx_crypto::FieldCipher>,
    ) -> Result<(Self, Option<RecordingUploadManager>, Option<Storage>)> {
        // Validate at startup: S3 storage construction errors must fail fast
        // (historical behavior), and the storage clone seeds the console's
        // presign path until the first reload.
        let (_, upload_storage) = runtime
            .resolve()?
            .unwrap_or_else(|| (RecordingPolicy::default(), None));
        let recording_type = runtime
            .policy()
            .unwrap_or_default()
            .effective_recording_type();
        let (s3_upload_sender, upload_manager) = if recording_type == RecordingType::S3 {
            let (sender, receiver) = tokio::sync::mpsc::channel(RECORDING_UPLOAD_CHANNEL_CAPACITY);
            (
                Some(sender),
                Some(RecordingUploadManager {
                    runtime: runtime.clone(),
                    receiver,
                    db: db.clone(),
                    cipher: Some(cipher.clone()),
                }),
            )
        } else {
            (None, None)
        };

        Ok((
            Self {
                runtime,
                rwi_gateway: None,
                s3_upload_sender,
                db,
                cipher: Some(cipher),
            },
            upload_manager,
            upload_storage,
        ))
    }

    /// Attach the main-DB handle (builder style, after `with_rwi_gateway`).
    pub fn with_db(mut self, db: sea_orm::DatabaseConnection) -> Self {
        self.db = Some(db);
        self
    }

    /// Field cipher for the persisted-row trace patch (builder style): the
    /// whole-trace envelope written at persist is decoded, appended to, and
    /// re-sealed under the row lock.
    pub fn with_cipher(
        mut self,
        cipher: Option<Arc<dyn rustpbx_crypto::FieldCipher>>,
    ) -> Self {
        self.cipher = cipher;
        self
    }

    /// Re-exported for app wiring that reports the storage type at startup.
    pub fn runtime(&self) -> Arc<RecordingUploadRuntime> {
        self.runtime.clone()
    }

    pub fn with_rwi_gateway(mut self, gw: RwiGatewayRef) -> Self {
        self.rwi_gateway = Some(gw);
        self
    }

    /// Rename local recording artifacts (wav + signaling jsonl sidecar) into
    /// their daily/hourly archive subdirectory during enrichment, i.e.
    /// BEFORE the CDR row is persisted, so `recording_url`, `sipflow_jsonl`
    /// and `recording_segments` metadata reference the final on-disk layout.
    /// Archiving only in `on_record_completed` left stale pre-archive paths
    /// in the database (downloads then 404'd on the moved files).
    async fn archive_local_artifacts(&self, policy: &RecordingPolicy, record: &mut CallRecord) {
        use crate::callrecord::{RecordingSubdir, local_archive_path};

        let subdir = RecordingSubdir::parse(policy.subdir.as_deref());
        let root = policy.recorder_path();

        let mut renames: HashMap<String, String> = HashMap::new();
        let mut first_media_url: Option<String> = None;

        for index in 0..record.recorder.len() {
            let (track_id, path) = {
                let media = &record.recorder[index];
                (media.track_id.clone(), media.path.clone())
            };
            // Only archive artifacts this pipeline generated directly under
            // the recorder root (segment WAVs + signaling sidecars). Files
            // recorded to operator-supplied custom paths (e.g. an RWI
            // `record` option pointing outside the root) keep their original
            // location until the completed stage, matching historical
            // behavior.
            if !is_direct_child_of_root(&root, Path::new(&path)) {
                continue;
            }
            let dest = local_archive_path(&root, Path::new(&path), subdir, record.start_time);
            if dest.as_path() == Path::new(&path) {
                continue;
            }
            if let Some(parent) = dest.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            match tokio::fs::rename(&path, &dest).await {
                Ok(()) => {
                    let archived = dest.to_string_lossy().into_owned();
                    info!(
                        call_id = %record.call_id,
                        track_id,
                        from = %path,
                        to = %archived,
                        "local recording archived"
                    );
                    if first_media_url.is_none() && track_id != "signaling" {
                        first_media_url = Some(archived.clone());
                    }
                    if let Some(media) = record.recorder.get_mut(index) {
                        media.path = archived.clone();
                        let extra = media.extra.get_or_insert_with(HashMap::new);
                        extra.insert("uploadUrl".to_string(), json!(archived.clone()));
                    }
                    renames.insert(path, archived);
                }
                Err(err) => {
                    warn!(
                        call_id = %record.call_id,
                        from = %path,
                        to = %dest.display(),
                        %err,
                        "local recording archive failed; keeping original path"
                    );
                }
            }
        }

        if renames.is_empty() {
            return;
        }

        if let Some(url) = first_media_url {
            record.details.recording_url = Some(url);
        }

        if let Some(metadata) = record.details.metadata.as_mut() {
            if let Some(serde_json::Value::String(jsonl)) = metadata.get_mut("sipflow_jsonl")
                && let Some(archived) = renames.get(jsonl)
            {
                *jsonl = archived.clone();
            }
            if let Some(serde_json::Value::Array(segments)) = metadata.get_mut("recording_segments")
            {
                for segment in segments.iter_mut() {
                    if let Some(serde_json::Value::String(path)) = segment.get_mut("path")
                        && let Some(archived) = renames.get(path)
                    {
                        *path = archived.clone();
                    }
                }
            }
        }
    }

    fn required(value: &Option<String>, name: &str) -> Result<String> {
        value
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| anyhow!("recording.{name} is required"))
    }

    /// Object key for `media_path`: its path relative to the recorder root,
    /// optionally prefixed by the target's `root` (main `[recording].root`
    /// for the default target, per-entry for source overrides).
    fn storage_key_with_prefix(
        policy: &RecordingPolicy,
        key_root: Option<&str>,
        media_path: &Path,
    ) -> String {
        let recorder_root = policy.recorder_path();
        let relative = media_path
            .strip_prefix(Path::new(&recorder_root))
            .ok()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| {
                media_path
                    .file_name()
                    .map(Path::new)
                    .unwrap_or_else(|| Path::new("recording.wav"))
            });
        let key = relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        match key_root
            .map(str::trim)
            .filter(|root| !root.is_empty())
        {
            Some(root) => format!("{}/{}", root.trim_end_matches('/'), key),
            None => key,
        }
    }

    /// URL rendering shared by the default target and per-source targets.
    fn s3_url_str(
        endpoint: Option<&str>,
        aliyun_virtual_host_style: bool,
        bucket: &str,
        key: &str,
    ) -> String {
        let bucket = bucket.trim().trim_matches('/');
        let key = key.trim_start_matches('/');
        let Some(endpoint) = endpoint.map(str::trim).filter(|s| !s.is_empty()) else {
            return format!("s3://{bucket}/{key}");
        };
        let endpoint = endpoint.trim_end_matches('/');
        if aliyun_virtual_host_style {
            return format!("{endpoint}/{key}");
        }
        format!("{endpoint}/{bucket}/{key}")
    }
}

impl RecordingUploadManager {
    pub async fn serve(&mut self) {
        while let Some(pending) = self.receiver.recv().await {
            let call_id = pending.call_id.as_deref();
            let resolved = match self.runtime.resolve_targets() {
                Ok(Some((policy, targets))) => Some((policy, targets)),
                Ok(None) => None,
                Err(err) => {
                    warn!(
                        path = %pending.path.display(),
                        %err,
                        "recording uploader storage unavailable; local file retained"
                    );
                    append_recording_trace_db(
                        self.cipher.as_deref(),
                        self.db.as_ref(),
                        call_id,
                        &[recording_trace_event(
                            ErrSeverity::Error,
                            recording_trace_codes::STORAGE_UNAVAILABLE,
                            format!("recording uploader storage unavailable: {err}"),
                            pending.call_start_time,
                            serde_json::json!({
                                "stage": "s3_upload",
                                "path": pending.path.to_string_lossy(),
                                "error": err.to_string(),
                            }),
                        )],
                    )
                    .await;
                    continue;
                }
            };
            let Some((policy, targets)) = resolved else {
                warn!(
                    path = %pending.path.display(),
                    "recording uploader disabled by policy reload; local file retained"
                );
                append_recording_trace_db(
                    self.cipher.as_deref(),
                    self.db.as_ref(),
                    call_id,
                    &[recording_trace_event(
                        ErrSeverity::Warn,
                        recording_trace_codes::UPLOADER_STOPPED,
                        "recording uploader disabled by policy reload; local file retained",
                        pending.call_start_time,
                        serde_json::json!({
                            "stage": "s3_upload",
                            "path": pending.path.to_string_lossy(),
                        }),
                    )],
                )
                .await;
                continue;
            };
            if targets.recording_type() != RecordingType::S3 {
                warn!(
                    path = %pending.path.display(),
                    ty = ?targets.recording_type(),
                    "recording uploader disabled by policy reload; local file retained"
                );
                append_recording_trace_db(
                    self.cipher.as_deref(),
                    self.db.as_ref(),
                    call_id,
                    &[recording_trace_event(
                        ErrSeverity::Warn,
                        recording_trace_codes::UPLOADER_STOPPED,
                        "recording uploader disabled by policy reload; local file retained",
                        pending.call_start_time,
                        serde_json::json!({
                            "stage": "s3_upload",
                            "path": pending.path.to_string_lossy(),
                            "recording_type": format!("{:?}", targets.recording_type()),
                        }),
                    )],
                )
                .await;
                continue;
            }
            // Target selection: the queued source tag's override, or the
            // default bucket when unmapped / its override failed to build.
            let Some(spec) = targets.spec_for_tag(Some(&pending.source_tag)) else {
                warn!(
                    path = %pending.path.display(),
                    "recording uploader has no S3 target; local file retained"
                );
                append_recording_trace_db(
                    self.cipher.as_deref(),
                    self.db.as_ref(),
                    call_id,
                    &[recording_trace_event(
                        ErrSeverity::Error,
                        recording_trace_codes::STORAGE_UNAVAILABLE,
                        "recording uploader has no S3 target; local file retained",
                        pending.call_start_time,
                        serde_json::json!({
                            "stage": "s3_upload",
                            "path": pending.path.to_string_lossy(),
                            "source": pending.source_tag,
                        }),
                    )],
                )
                .await;
                continue;
            };
            let key = RecordingUploadHook::storage_key_with_prefix(
                &policy,
                spec.root.as_deref(),
                &pending.path,
            );
            let data = match tokio::fs::read(&pending.path).await {
                Ok(data) => data,
                Err(err) => {
                    warn!(
                        path = %pending.path.display(),
                        %err,
                        "recording uploader failed to read local media"
                    );
                    append_recording_trace_db(
                        self.cipher.as_deref(),
                        self.db.as_ref(),
                        call_id,
                        &[recording_trace_event(
                            ErrSeverity::Error,
                            recording_trace_codes::MEDIA_MISSING,
                            format!("recording uploader failed to read local media: {err}"),
                            pending.call_start_time,
                            serde_json::json!({
                                "stage": "s3_upload",
                                "path": pending.path.to_string_lossy(),
                                "error": err.to_string(),
                            }),
                        )],
                    )
                    .await;
                    continue;
                }
            };
            let bytes = data.len();
            let content_type = match pending.path.extension().and_then(|extension| extension.to_str())
            {
                Some(extension) if extension.eq_ignore_ascii_case("wav") => "audio/wav",
                Some(extension) if extension.eq_ignore_ascii_case("jsonl") => "application/jsonl",
                _ => "application/octet-stream",
            };
            let attributes = Attributes::from_iter([(Attribute::ContentType, content_type)]);
            let started = std::time::Instant::now();
            if let Err(err) = spec
                .storage
                .write_opts(
                    &key,
                    Bytes::from(data),
                    PutOptions {
                        attributes,
                        ..Default::default()
                    },
                )
                .await
            {
                warn!(
                    path = %pending.path.display(),
                    key,
                    bucket = %spec.bucket,
                    %err,
                    "recording upload failed"
                );
                crate::metrics::recording::upload_failure("s3");
                append_recording_trace_db(
                    self.cipher.as_deref(),
                    self.db.as_ref(),
                    call_id,
                    &[recording_trace_event(
                        ErrSeverity::Error,
                        recording_trace_codes::UPLOAD_FAILED,
                        format!("recording S3 upload failed: {err}"),
                        pending.call_start_time,
                        serde_json::json!({
                            "stage": "s3_upload",
                            "path": pending.path.to_string_lossy(),
                            "key": key,
                            "bucket": spec.bucket,
                            "source": pending.source_tag,
                            "error": err.to_string(),
                            "duration_ms": started.elapsed().as_millis() as i64,
                        }),
                    )],
                )
                .await;
                let address = if spec.bucket.trim().is_empty() {
                    "s3".to_string()
                } else {
                    spec.bucket.clone()
                };
                if let Err(write_err) = crate::callrecord::write_upload_failed_marker_with_segment(
                    &pending.path,
                    &address,
                    started.elapsed().as_millis() as u64,
                    &err.to_string(),
                    pending.call_id.as_deref(),
                    Some(&pending.source_tag),
                    pending.segment.clone(),
                )
                .await
                {
                    warn!(
                        path = %pending.path.display(),
                        %write_err,
                        "failed to write upload failure marker"
                    );
                }
                continue;
            }
            info!(
                path = %pending.path.display(),
                key,
                bucket = %spec.bucket,
                source = %pending.source_tag,
                bytes,
                content_type,
                "recording uploaded"
            );
            crate::metrics::recording::upload_success("s3");
            crate::metrics::recording::upload_latency_seconds(
                started.elapsed().as_secs_f64(),
                "s3",
            );
            append_recording_trace_db(
                self.cipher.as_deref(),
                self.db.as_ref(),
                call_id,
                &[recording_trace_event(
                    ErrSeverity::Info,
                    recording_trace_codes::UPLOADED,
                    "recording uploaded to S3",
                    pending.call_start_time,
                    serde_json::json!({
                        "stage": "s3_upload",
                        "path": pending.path.to_string_lossy(),
                        "key": key,
                        "bucket": spec.bucket,
                        "source": pending.source_tag,
                        "url": spec.s3_url(&key),
                        "bytes": bytes,
                        "content_type": content_type,
                        "duration_ms": started.elapsed().as_millis() as i64,
                    }),
                )],
            )
            .await;
            settle_uploaded_local(policy.effective_keep_local_days(), &pending.path, call_id).await;
        }
    }
}

/// Periodically scans `[recording].path` for `.upload_failed.*` markers and
/// retries remote uploads (HTTP or S3). Tracks hangup→success latency against
/// the configured SLA window (default 10 minutes).
pub struct RecordingRetryWorker {
    runtime: Arc<RecordingUploadRuntime>,
    /// See [`RecordingUploadHook::db`] — trace patches for retried uploads.
    db: Option<sea_orm::DatabaseConnection>,
    /// See [`RecordingUploadHook::cipher`].
    cipher: Option<Arc<dyn rustpbx_crypto::FieldCipher>>,
    /// See [`RecordingUploadHook::rwi_gateway`] — a retried upload re-emits
    /// its segment's `recording_metadata_available` (the initial attempt only
    /// notifies on success).
    rwi_gateway: Option<RwiGatewayRef>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct UploadedLocalReceipt {
    uploaded_at: chrono::DateTime<chrono::Utc>,
    call_id: Option<String>,
}

/// Only a successful upload can authorize retention cleanup. Old or unqueued
/// WAVs without a receipt must remain available for recovery.
async fn settle_uploaded_local(keep_local_days: u32, path: &Path, call_id: Option<&str>) {
    let receipt_path = upload_success_marker_path(path);
    if keep_local_days > 0 {
        let receipt = UploadedLocalReceipt {
            uploaded_at: chrono::Utc::now(),
            call_id: call_id.map(str::to_owned),
        };
        let data = match serde_json::to_vec(&receipt) {
            Ok(data) => data,
            Err(error) => {
                warn!(call_id, path = %path.display(), %error, "recording retention receipt serialization failed; local file retained");
                return;
            }
        };
        if let Err(error) = tokio::fs::write(&receipt_path, data).await {
            warn!(call_id, path = %path.display(), %error, "recording retention receipt write failed; local file retained");
            return;
        }
    }
    let marker = crate::callrecord::upload_failed_marker_path(Path::new(path));
    if let Err(error) = tokio::fs::remove_file(marker).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warn!(call_id, path = %path.display(), %error, "failed to clear recording upload failure marker");
    }
    if keep_local_days > 0 {
        return;
    }
    if let Err(err) = tokio::fs::remove_file(path).await {
        warn!(
            call_id,
            path = %path.display(),
            %err,
            "failed to remove local recording after upload"
        );
    } else if let Err(error) = tokio::fs::remove_file(receipt_path).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warn!(call_id, path = %path.display(), %error, "failed to clear recording upload receipt");
    }
}

/// Retention starts at confirmed upload success, independently of WAV mtime.
/// Pending retries and files without a readable success receipt are never swept.
async fn sweep_uploaded_locals(root: &Path, cutoff: std::time::Duration) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries = tokio::fs::read_dir(&dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            // Hidden files = bookkeeping (`.upload_failed.*` markers, editor
            // droppings) — never candidates and never swept: deleting a
            // marker first would unguard its media file.
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with('.'))
            {
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("wav") {
                continue;
            }
            let marker = crate::callrecord::upload_failed_marker_path(&path);
            if marker.exists() {
                continue;
            }
            let receipt_path = upload_success_marker_path(&path);
            let data = match tokio::fs::read(&receipt_path).await {
                Ok(data) => data,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    warn!(path = %receipt_path.display(), %error, "recording retention receipt unreadable; local file retained");
                    continue;
                }
            };
            let receipt: UploadedLocalReceipt = match serde_json::from_slice(&data) {
                Ok(receipt) => receipt,
                Err(error) => {
                    warn!(path = %receipt_path.display(), %error, "recording retention receipt invalid; local file retained");
                    continue;
                }
            };
            let Ok(age) = (chrono::Utc::now() - receipt.uploaded_at).to_std() else {
                continue;
            };
            if age < cutoff {
                continue;
            }
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {
                    info!(
                        call_id = receipt.call_id.as_deref(),
                        path = %path.display(),
                        cutoff_secs = cutoff.as_secs(),
                        "recording local retention sweep removed uploaded file"
                    );
                    if let Err(error) = tokio::fs::remove_file(receipt_path).await {
                        warn!(call_id = receipt.call_id.as_deref(), path = %path.display(), %error, "failed to clear recording upload receipt");
                    }
                }
                Err(err) => {
                    warn!(
                        call_id = receipt.call_id.as_deref(),
                        path = %path.display(),
                        %err,
                        "recording local retention sweep failed to remove file"
                    );
                }
            }
        }
    }
    Ok(())
}

/// Associate an upload with its episode even when a different segment
/// becomes the main recording URL before the failed CDR is replayed.
async fn mark_http_retry(
    record: &CallRecord,
    media: &CallRecordMedia,
    address: &str,
    elapsed_ms: u64,
    error: &str,
) {
    let mut pending_rows = Vec::new();
    if record.database_writeback_id().is_none() && record.owns_cdr_row() {
        pending_rows.push(record.call_id.clone());
        if record.session_id.as_deref() == Some(record.call_id.as_str()) {
            pending_rows.push(super::database::episode_id(record));
        }
    }
    let segment = segment_ready_snapshot(record, media);
    if let Err(err) = write_upload_marker(
        Path::new(&media.path),
        address,
        elapsed_ms,
        error,
        record.database_writeback_id(),
        Some(&media_source_tag(media)),
        pending_rows,
        Some(segment),
    )
    .await
    {
        warn!(call_id = %record.call_id, session_id = ?record.session_id, path = %media.path, %err,
              "failed to write recording upload retry marker");
    }
}

/// Serialize the segment merge with other post-call writers. An upload
/// may only replace its own local path, never a sibling's remote URL.
async fn store_retried_segment(
    db: &sea_orm::DatabaseConnection,
    call_id: &str,
    source: &Path,
    url: &str,
    segment: &SegmentReadySnapshot,
    awaiting_replay: bool,
) -> Result<()> {
    use crate::models::call_record::{ActiveModel, Column, Entity};
    use sea_orm::{
        ActiveModelTrait, ColumnTrait, DbBackend, EntityTrait, QueryFilter, QuerySelect, Set,
        TransactionTrait,
    };
    let tx = db.begin().await?;
    let query = Entity::find().filter(Column::CallId.eq(call_id));
    let query = if db.get_database_backend() == DbBackend::Sqlite {
        query
    } else {
        query.lock_exclusive()
    };
    let Some(row) = query.one(&tx).await? else {
        tx.rollback().await?;
        anyhow::ensure!(!awaiting_replay, "replayed CDR disappeared during upload");
        return Ok(());
    };
    let path = source.to_string_lossy();
    let mut metadata = row
        .metadata
        .clone()
        .filter(|m| m.is_object())
        .unwrap_or_else(|| json!({}));
    if awaiting_replay {
        anyhow::ensure!(
            metadata["start_time"] == segment.start_time.to_rfc3339(),
            "replayed CDR changed during upload"
        );
    }
    let segments = metadata
        .as_object_mut()
        .unwrap()
        .entry("recording_segments")
        .or_insert_with(|| json!([]));
    let segments = segments
        .as_array_mut()
        .ok_or_else(|| anyhow!("invalid recording_segments"))?;
    if let Some(existing) = segments
        .iter_mut()
        .find(|item| item["path"] == path.as_ref())
    {
        existing["upload_url"] = json!(url);
    } else {
        segments.push(
            json!({"path":path,"track_id":segment.media.track_id,"size":segment.media.size,"upload_url":url}),
        );
    }
    let replace_main = segment.media.track_id != "signaling"
        && row
            .recording_url
            .as_deref()
            .is_none_or(|old| old == path.as_ref() || old.is_empty());
    let mut active: ActiveModel = row.into();
    if replace_main {
        active.recording_url = Set(Some(url.to_owned()));
    }
    active.metadata = Set(Some(metadata));
    active.updated_at = Set(chrono::Utc::now());
    active.update_without_returning(&tx).await?;
    tx.commit().await?;
    Ok(())
}

impl RecordingRetryWorker {
    pub fn with_runtime(runtime: Arc<RecordingUploadRuntime>) -> Self {
        Self {
            runtime,
            db: None,
            cipher: None,
            rwi_gateway: None,
        }
    }

    /// Attach the main-DB handle for post-save CDR trace patches and the
    /// HTTP `recording_url` write-back after a successful retry.
    pub fn with_db(mut self, db: sea_orm::DatabaseConnection) -> Self {
        self.db = Some(db);
        self
    }

    /// Field cipher for the persisted-row trace patch (builder style).
    pub fn with_cipher(
        mut self,
        cipher: Option<Arc<dyn rustpbx_crypto::FieldCipher>>,
    ) -> Self {
        self.cipher = cipher;
        self
    }

    /// The RWI gateway a successful retry re-emits the segment's ready
    /// notification through (builder style).
    pub fn with_rwi_gateway(mut self, gateway: RwiGatewayRef) -> Self {
        self.rwi_gateway = Some(gateway);
        self
    }

    pub async fn serve(self) {
        let Some(policy) = self.runtime.policy() else {
            info!("recording upload retry worker idle (no [recording] policy)");
            return;
        };
        let interval = policy.effective_retry_interval_secs();
        if interval == 0 {
            info!("recording upload retry worker disabled (retry_interval_secs=0)");
            return;
        }
        let ty = policy.effective_recording_type();
        if !matches!(ty, RecordingType::Http | RecordingType::S3) {
            info!(?ty, "recording upload retry worker idle (local/sipflow)");
            return;
        }
        info!(
            interval_secs = interval,
            sla_secs = policy.effective_upload_sla_secs(),
            "recording upload retry worker started"
        );
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(interval));
        loop {
            ticker.tick().await;
            // Re-resolve per scan so policy hot-reloads take effect.
            let resolved = match self.runtime.resolve_targets() {
                Ok(resolved) => resolved,
                Err(err) => {
                    warn!(%err, "recording upload retry storage unavailable");
                    continue;
                }
            };
            if let Err(err) = self.scan_once(resolved).await {
                warn!(%err, "recording upload retry scan failed");
            }
        }
    }

    async fn scan_once(
        &self,
        resolved: Option<(RecordingPolicy, Arc<RecordingTargets>)>,
    ) -> Result<()> {
        let Some((policy, _)) = resolved.as_ref() else {
            return Ok(());
        };
        let root = PathBuf::from(policy.recorder_path());
        if !root.exists() {
            crate::metrics::recording::set_pending_failed(0);
            return Ok(());
        }
        let markers = collect_upload_failed_markers(&root).await?;
        crate::metrics::recording::set_pending_failed(markers.len());
        let max_attempts = policy.effective_retry_max_attempts();
        for marker_path in markers {
            if let Err(err) = self
                .retry_marker(resolved.as_ref(), &marker_path, max_attempts)
                .await
            {
                warn!(
                    marker = %marker_path.display(),
                    %err,
                    "recording upload retry failed"
                );
            }
        }
        // §3.2.5 归档保留：上传成功后本地文件保留 `keep_local_days` 天再清理
        // （0 = 上传成功即删，历史行为）。仍带失败标记的文件（重试中）永不
        // 清扫；local/sipflow 类型无上传 worker，保留期由部署侧磁盘管理。
        let keep_local_days = policy.effective_keep_local_days();
        if keep_local_days > 0 {
            let cutoff = std::time::Duration::from_secs(u64::from(keep_local_days) * 86_400);
            if let Err(err) = sweep_uploaded_locals(&root, cutoff).await {
                warn!(%err, "recording local retention sweep failed");
            }
        }
        Ok(())
    }

    async fn retry_marker(
        &self,
        resolved: Option<&(RecordingPolicy, Arc<RecordingTargets>)>,
        marker_path: &Path,
        max_attempts: u32,
    ) -> Result<()> {
        let Some((policy, targets)) = resolved else {
            return Ok(());
        };
        let source = source_path_from_marker(marker_path).ok_or_else(|| {
            anyhow!(
                "cannot derive source path from marker {}",
                marker_path.display()
            )
        })?;
        if !source.exists() {
            // Orphan marker — drop it.
            let _ = tokio::fs::remove_file(marker_path).await;
            return Ok(());
        }
        let mut marker: UploadFailedMarker =
            serde_json::from_slice(&tokio::fs::read(marker_path).await?)?;
        if marker.attempts >= max_attempts {
            // Budget exhausted. A long storage outage should not strand the
            // recording forever: once the marker has been quiet for
            // `[recording] retry_revival_after_secs`, revive the budget and
            // let the burst restart at the normal retry cadence. Every retry
            // failure rewrites the marker (refreshing its mtime), so the
            // cadence becomes bursts separated by that much cool-down. The
            // marker's `time` field is deliberately untouched — it anchors
            // the upload SLA (first failure → success).
            let revival_secs = policy.effective_retry_revival_after_secs();
            let quiet_secs = marker_mtime_age_secs(marker_path).await;
            let revived = revival_secs > 0
                && quiet_secs.is_some_and(|quiet| quiet >= revival_secs as f64);
            if !revived {
                let dest = match policy.effective_recording_type() {
                    RecordingType::Http => "http",
                    RecordingType::S3 => "s3",
                    _ => "unknown",
                };
                if let Some(age) = marker_age_secs(&marker)
                    && age > policy.effective_upload_sla_secs() as f64
                {
                    crate::metrics::recording::upload_sla_breach(dest);
                }
                return Ok(());
            }
            info!(
                path = %marker_path.display(),
                attempts = marker.attempts,
                quiet_secs = ?quiet_secs,
                "recording upload retry budget revived after quiet window"
            );
            let dest = match policy.effective_recording_type() {
                RecordingType::Http => "http",
                RecordingType::S3 => "s3",
                _ => "unknown",
            };
            crate::metrics::recording::retry_revived(dest);
            marker.attempts = 0;
            if let Ok(body) = serde_json::to_vec_pretty(&marker) {
                let _ = tokio::fs::write(marker_path, body).await;
            }
        }
        let dest = match policy.effective_recording_type() {
            RecordingType::Http => "http",
            RecordingType::S3 => "s3",
            _ => return Ok(()),
        };
        // Replay retains the precise start time in metadata even when the
        // SQL timestamps are rounded. Older markers only have the local path.
        if !marker.pending_rows.is_empty() {
            use crate::models::call_record::{Column, Entity};
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
            let Some(db) = self.db.as_ref() else {
                return Ok(());
            };
            marker.call_id = Entity::find()
                .select_only()
                .columns([Column::CallId, Column::RecordingUrl, Column::Metadata])
                .filter(Column::CallId.is_in(marker.pending_rows.clone()))
                .into_tuple::<(String, Option<String>, Option<serde_json::Value>)>()
                .all(db)
                .await?
                .into_iter()
                .find(|(_, recording, metadata)| match &marker.segment {
                    Some(segment) => metadata
                        .as_ref()
                        .is_some_and(|m| m["start_time"] == segment.start_time.to_rfc3339()),
                    None => recording.as_deref() == Some(source.to_string_lossy().as_ref()),
                })
                .map(|(id, _, _)| id);
            if marker.call_id.is_none() {
                return Ok(());
            }
        }
        crate::metrics::recording::retry_attempt(dest);
        let started = std::time::Instant::now();
        match self
            .upload_source(
                policy,
                targets,
                &source,
                marker.call_id.as_deref(),
                marker.source.as_deref(),
            )
            .await
        {
            Ok(uploaded_url) => {
                let latency =
                    marker_age_secs(&marker).unwrap_or_else(|| started.elapsed().as_secs_f64());
                crate::metrics::recording::upload_success(dest);
                crate::metrics::recording::upload_latency_seconds(latency, dest);
                if latency > policy.effective_upload_sla_secs() as f64 {
                    crate::metrics::recording::upload_sla_breach(dest);
                }
                // Keep the marker and local audio until the write-back succeeds.
                if let (Some(url), Some(db), Some(call_id)) = (
                    uploaded_url.as_deref(), self.db.as_ref(), marker.call_id.as_deref(),
                ) {
                    if let Some(segment) = &marker.segment {
                        store_retried_segment(db, call_id, &source, url, segment, !marker.pending_rows.is_empty()).await?;
                    } else {
                        crate::models::call_record::set_recording_url(db, call_id, url).await?;
                    }
                }
                settle_uploaded_local(
                    policy.effective_keep_local_days(),
                    &source,
                    marker.call_id.as_deref(),
                )
                .await;
                let _ = tokio::fs::remove_file(marker_path).await;
                info!(
                    path = %source.display(),
                    attempts = marker.attempts + 1,
                    latency_secs = latency,
                    "recording upload retry succeeded"
                );
                append_recording_trace_db(
                    self.cipher.as_deref(),
                    self.db.as_ref(),
                    marker.call_id.as_deref(),
                    &[recording_trace_event(
                        ErrSeverity::Info,
                        recording_trace_codes::RETRY_SUCCEEDED,
                        "recording upload retry succeeded",
                        None,
                        serde_json::json!({
                            "stage": "retry",
                            "dest": dest,
                            "path": source.to_string_lossy(),
                            "attempts": marker.attempts + 1,
                            "latency_secs": latency,
                            "url": uploaded_url,
                        }),
                    )],
                )
                .await;
                // The initial attempt only notifies on success: re-emit the
                // segment's ready notification now that the file is in
                // storage, or the recording index never hears of it. The
                // HTTP upload returns its URL; an S3 upload does not, so its
                // object URL is derived the same way the upload manager does.
                let ready_url = uploaded_url.clone().or_else(|| {
                    s3_object_url(policy, targets, &source, marker.source.as_deref())
                });
                if let (Some(snapshot), Some(url), Some(gateway)) = (
                    marker.segment.as_ref(),
                    ready_url.as_deref(),
                    self.rwi_gateway.as_ref(),
                ) {
                    let (record, media) = call_record_from_snapshot(snapshot.clone());
                    if let Some(event) = segment_metadata_event(&record, &media, url) {
                        gateway.read().broadcast_event(&event);
                    }
                }
            }
            Err(err) => {
                crate::metrics::recording::upload_failure(dest);
                warn!(
                    path = %source.display(),
                    attempts = marker.attempts + 1,
                    %err,
                    "recording upload retry failed"
                );
                append_recording_trace_db(
                    self.cipher.as_deref(),
                    self.db.as_ref(),
                    marker.call_id.as_deref(),
                    &[recording_trace_event(
                        ErrSeverity::Error,
                        recording_trace_codes::UPLOAD_FAILED,
                        format!("recording upload retry failed: {err}"),
                        None,
                        serde_json::json!({
                            "stage": "retry",
                            "dest": dest,
                            "path": source.to_string_lossy(),
                            "attempts": marker.attempts + 1,
                            "address": marker.address.clone(),
                            "error": err.to_string(),
                            "duration_ms": started.elapsed().as_millis() as i64,
                        }),
                    )],
                )
                .await;
                let address = marker.address.clone();
                let _ = crate::callrecord::write_upload_failed_marker_ex(
                    &source,
                    &address,
                    started.elapsed().as_millis() as u64,
                    &err.to_string(),
                    marker.call_id.as_deref(),
                    marker.source.as_deref(),
                )
                .await;
            }
        }
        Ok(())
    }

    /// Upload one marker's source file. Returns the resolved remote URL on
    /// success (`Some` for HTTP — the response may carry a CDN URL — and
    /// `None` for S3, whose URL was pre-constructed at enrich time).
    async fn upload_source(
        &self,
        policy: &RecordingPolicy,
        targets: &RecordingTargets,
        source: &Path,
        call_id: Option<&str>,
        source_tag: Option<&str>,
    ) -> Result<Option<String>> {
        let data = tokio::fs::read(source).await?;
        match policy.effective_recording_type() {
            RecordingType::Http => {
                let storage = targets
                    .http_storage()
                    .ok_or_else(|| anyhow!("HTTP storage unavailable for retry"))?;
                let file_name = source
                    .file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("recording.wav"))
                    .to_string_lossy()
                    .to_string();
                let request = crate::storage::UploadRequest {
                    key: file_name.clone(),
                    file_name: Some(file_name.clone()),
                    content_type: None,
                    file_field: None,
                    body_field: None,
                    vars: HashMap::from([
                        ("call_id".to_string(), call_id.unwrap_or("retry").to_string()),
                        ("track_id".to_string(), "retry".to_string()),
                        ("filename".to_string(), file_name),
                    ]),
                    bytes: Bytes::from(data),
                };
                let uploaded = storage.upload(request).await?;
                Ok(Some(uploaded.url.unwrap_or_else(|| {
                    policy.url.clone().unwrap_or_else(|| "http".to_string())
                })))
            }
            RecordingType::S3 => {
                // Retry the source's own target; markers written before the
                // per-source routing existed (no `source` field) retry into
                // the default bucket.
                let spec = targets
                    .spec_for_tag(source_tag)
                    .ok_or_else(|| anyhow!("S3 storage unavailable for retry"))?;
                let key = RecordingUploadHook::storage_key_with_prefix(
                    policy,
                    spec.root.as_deref(),
                    source,
                );
                let content_type = match source.extension().and_then(|e| e.to_str()) {
                    Some(ext) if ext.eq_ignore_ascii_case("wav") => "audio/wav",
                    Some(ext) if ext.eq_ignore_ascii_case("jsonl") => "application/jsonl",
                    _ => "application/octet-stream",
                };
                let attributes = Attributes::from_iter([(Attribute::ContentType, content_type)]);
                spec.storage
                    .write_opts(
                        &key,
                        Bytes::from(data),
                        PutOptions {
                            attributes,
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(|e| anyhow!(e))?;
                Ok(None)
            }
            other => Err(anyhow!("unsupported recording type for retry: {other:?}")),
        }
    }
}

/// The object URL a retried S3 upload landed at (the upload manager's own
/// `spec.s3_url(&key)` for the same key), or `None` when the policy is not
/// S3 / has no target for the marker's source. Notification only: the CDR
/// `recording_url` write-back stays HTTP-only, as before.
fn s3_object_url(
    policy: &RecordingPolicy,
    targets: &RecordingTargets,
    source: &Path,
    source_tag: Option<&str>,
) -> Option<String> {
    if policy.effective_recording_type() != RecordingType::S3 {
        return None;
    }
    let spec = targets.spec_for_tag(source_tag)?;
    let key = RecordingUploadHook::storage_key_with_prefix(policy, spec.root.as_deref(), source);
    Some(spec.s3_url(&key))
}

fn source_path_from_marker(marker_path: &Path) -> Option<PathBuf> {
    let name = marker_path.file_name()?.to_str()?;
    let rest = name.strip_prefix(".upload_failed.")?;
    Some(marker_path.parent()?.join(rest))
}

fn marker_age_secs(marker: &UploadFailedMarker) -> Option<f64> {
    let t = chrono::DateTime::parse_from_rfc3339(&marker.time).ok()?;
    let age = chrono::Utc::now().signed_duration_since(t.with_timezone(&chrono::Utc));
    Some(age.num_milliseconds().max(0) as f64 / 1000.0)
}

/// Age of the marker FILE, not of the marker's `time` field: every retry
/// failure rewrites the file (refreshing the mtime) while `time` stays
/// pinned at the first failure for the SLA. The quiet window for budget
/// revival reads the mtime. A future mtime (clock step-back) counts as
/// elapsed — waiting for the wall clock would strand the recording.
async fn marker_mtime_age_secs(path: &Path) -> Option<f64> {
    let modified = tokio::fs::metadata(path).await.ok()?.modified().ok()?;
    Some(match std::time::SystemTime::now().duration_since(modified) {
        Ok(age) => age.as_secs_f64(),
        Err(_) => f64::INFINITY,
    })
}

async fn collect_upload_failed_markers(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(e) => e,
            Err(_) => continue,
        };
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            let ft = entry.file_type().await?;
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name.starts_with(".upload_failed.") {
                    out.push(path);
                }
            }
        }
    }
    Ok(out)
}

impl RecordingUploadHook {
    /// Pre-build the remote URL for every media entry from its own upload
    /// target (per-source override or the default bucket), before the
    /// asynchronous upload runs.
    fn preconstruct_s3_urls(
        policy: &RecordingPolicy,
        targets: &RecordingTargets,
        record: &mut CallRecord,
    ) -> Result<()> {
        let mut first_media_url = None;

        for media in &mut record.recorder {
            let source_tag = media_source_tag(media);
            // No override and no default (unexpected in S3 mode): keep the
            // entry untouched rather than misattributing its URL.
            let Some(spec) = targets.spec_for_tag(Some(&source_tag)) else {
                continue;
            };
            let key = Self::storage_key_with_prefix(
                policy,
                spec.root.as_deref(),
                Path::new(&media.path),
            );
            let url = spec.s3_url(&key);
            let extra = media.extra.get_or_insert_with(HashMap::new);
            extra.insert("uploadUrl".to_string(), json!(url.clone()));
            if first_media_url.is_none() && media.track_id != "signaling" {
                first_media_url = Some(url);
            }
        }

        if let Some(url) = first_media_url {
            record.details.recording_url = Some(url);
            record.details.recording_duration_secs =
                Some((record.end_time - record.start_time).num_seconds().max(0) as i32);
        }
        Ok(())
    }

    async fn upload_http(
        &self,
        storage: &Storage,
        policy: &RecordingPolicy,
        record: &CallRecord,
        track_id: &str,
        media_path: &str,
        data: Vec<u8>,
    ) -> Result<String> {
        let url = Self::required(&policy.url, "url")?;
        let file_name = Path::new(media_path)
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("recording.wav"))
            .to_string_lossy()
            .to_string();
        let request = crate::storage::UploadRequest {
            key: file_name.clone(),
            file_name: Some(file_name.clone()),
            content_type: None,
            file_field: None,
            body_field: None,
            vars: HashMap::from([
                ("call_id".to_string(), record.call_id.clone()),
                ("track_id".to_string(), track_id.to_string()),
                ("filename".to_string(), file_name),
            ]),
            bytes: Bytes::from(data),
        };
        let uploaded = storage.upload(request).await?;
        Ok(uploaded.url.unwrap_or(url))
    }

    /// Emit one `recording_metadata_available` per recording segment. The
    /// `filename` / `download_url` / `file_size` describe this segment only;
    /// `extra` flattens the call-level metadata (agent_id, ivr, …) plus the
    /// segment extras (segment_type, segment_id, seq, label, time window) so
    /// consumers can reconcile multi-segment calls (IVR stage + agent stage).
    fn emit_segment_metadata(&self, record: &CallRecord, media: &CallRecordMedia, url: &str) {
        let Some(ref gw) = self.rwi_gateway else {
            return;
        };
        if let Some(event) = segment_metadata_event(record, media, url) {
            gw.read().broadcast_event(&event);
        }
    }
}

/// The `recording_metadata_available` event of ONE segment — `None` for the
/// signalling track, which never notifies. Shared by the upload hook (initial
/// success) and the retry worker (a retried upload re-emits it).
fn segment_metadata_event(
    record: &CallRecord,
    media: &CallRecordMedia,
    url: &str,
) -> Option<crate::rwi::RwiEvent> {
    if media.track_id == "signaling" {
        return None;
    }
    let metadata = build_segment_recording_metadata(record, media, url);
    // POST-CALL event: recording finalization runs asynchronously after
    // session teardown, when the originate's RWI ownership entry is
    // already released — owner-routed delivery would be silently
    // dropped (production: `recording_metadata_available` never reached
    // WS consumers on RWI-originated recordings). Broadcast instead:
    // the webhook tap fires for every delivery and the event carries
    // its `call_id`, so consumers filter by call.
    let event = crate::rwi::RecordingMetadataAvailable {
        call_id: record.call_id.clone(),
        metadata,
    };
    // The gateway may already have discarded live metadata. Keep the
    // persisted business ID on the event used by the recording index.
    let mut event = crate::rwi::RwiEvent::from_spec(&event, None);
    if let Some(root) = record
        .details
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("consult_parent_session_id"))
        .and_then(serde_json::Value::as_str)
        .or(record.session_id.as_deref())
    {
        event.payload["session_id"] = json!(root);
    }
    Some(event)
}

/// Capture what one segment's ready notification needs from a call record.
fn segment_ready_snapshot(
    record: &CallRecord,
    media: &CallRecordMedia,
) -> crate::callrecord::SegmentReadySnapshot {
    crate::callrecord::SegmentReadySnapshot {
        call_id: record.call_id.clone(),
        session_id: record.session_id.clone(),
        caller: record.caller.clone(),
        callee: record.callee.clone(),
        direction: record.details.direction.clone(),
        start_time: record.start_time,
        end_time: record.end_time,
        metadata: record.details.metadata.clone(),
        media: media.clone(),
    }
}

/// Rebuild the call-record slice `build_segment_recording_metadata` reads
/// from a marker's [`SegmentReadySnapshot`] (see the retry worker: a retried
/// upload re-emits its ready notification from it).
fn call_record_from_snapshot(
    snapshot: crate::callrecord::SegmentReadySnapshot,
) -> (CallRecord, CallRecordMedia) {
    let crate::callrecord::SegmentReadySnapshot {
        call_id,
        session_id,
        caller,
        callee,
        direction,
        start_time,
        end_time,
        metadata,
        media,
    } = snapshot;
    let record = CallRecord {
        call_id,
        session_id,
        caller,
        callee,
        start_time,
        end_time,
        details: crate::callrecord::CallDetails {
            direction,
            metadata,
            ..Default::default()
        },
        ..Default::default()
    };
    (record, media)
}

/// Metadata keys that stay CDR/console-only and are stripped from the
/// `recording_metadata_available` payload: console timeline data (`trace`),
/// the full segment array (`recording_segments` — the event already carries
/// the current segment's own extras), RTP quality stats (`media_quality`),
/// node identity duplicated by the gateway-injected `node_ip` (`self_ip`),
/// and the root session id duplicated by the event's `session_id` context
/// field (`session_id`).
const EVENT_METADATA_EXCLUDED_KEYS: &[&str] = &[
    "trace",
    "recording_segments",
    "self_ip",
    "media_quality",
    "session_id",
    "consult_parent_session_id",
];

/// Pure builder for per-segment `recording_metadata_available` payloads.
/// `extra` flattens call-level metadata first, then the segment's own extras
/// (segment_type/segment_id/seq/label/…) so segment-specific values win.
/// Keys in [`EVENT_METADATA_EXCLUDED_KEYS`] are dropped (CDR keeps them).
fn build_segment_recording_metadata(
    record: &CallRecord,
    media: &CallRecordMedia,
    url: &str,
) -> RecordingMetadata {
    fn flatten(value: &serde_json::Value) -> Option<String> {
        match value {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            serde_json::Value::Bool(b) => Some(b.to_string()),
            other => serde_json::to_string(other).ok(),
        }
    }
    let mut extra = record.details.metadata.clone().map(|m| {
        m.into_iter()
            .filter(|(k, _)| !EVENT_METADATA_EXCLUDED_KEYS.contains(&k.as_str()))
            .filter_map(|(k, v)| flatten(&v).map(|s| (k, s)))
            .collect::<HashMap<_, _>>()
    });
    if let Some(media_extra) = &media.extra {
        let bag = extra.get_or_insert_with(HashMap::new);
        for (key, value) in media_extra {
            if EVENT_METADATA_EXCLUDED_KEYS.contains(&key.as_str()) {
                continue;
            }
            if let Some(s) = flatten(value) {
                bag.insert(key.clone(), s);
            }
        }
    }
    let filename = Path::new(&media.path)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("{}.wav", record.call_id));
    // Canonical source, classified from the segment's `segment_type` tag.
    // The dialplan-level whole-call artifact (`track_id = "mixed"`) has no
    // in-session bookkeeping and classifies as `full`. Emitted only as the
    // first-class `source` field — it must not also go into the flattened
    // `extra` bag (duplicate JSON key).
    let source = if media.track_id == "mixed" {
        crate::callrecord::RecordingSource::Full
    } else {
        media
            .extra
            .as_ref()
            .and_then(|e| e.get("segment_type"))
            .and_then(|v| v.as_str())
            .map(crate::callrecord::RecordingSource::classify)
            .unwrap_or(crate::callrecord::RecordingSource::External)
    };
    RecordingMetadata {
        // Minted by the reporter for every persisted media entry; the
        // fallback only covers exotic paths (external URLs, legacy CDRs) so
        // the vendor-required `unique_id` field is always present.
        unique_id: Some(
            media
                .unique_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        ),
        filename,
        file_size: media.size,
        download_url: Some(url.to_string()),
        caller_name: extract_sip_username(&record.caller),
        callee_name: extract_sip_username(&record.callee),
        call_type: record.details.direction.clone(),
        call_start_time: Some(record.start_time.to_rfc3339()),
        call_end_time: Some(record.end_time.to_rfc3339()),
        upload_time: Some(chrono::Utc::now().to_rfc3339()),
        // One slice of a (possibly) segmented recording — not the full call.
        full: false,
        source: Some(source.as_str().to_string()),
        extra,
    }
}

#[async_trait]
impl CallRecordHook for RecordingUploadHook {
    async fn on_record_enrich(&self, records: &mut [CallRecord]) -> anyhow::Result<()> {
        // Runs BEFORE `CallRecordSaver::save`, so `append_trace` here persists
        // with the CDR for every saver type — no database patch needed.
        let resolved = match self.runtime.resolve_targets() {
            Ok(Some(resolved)) => Some(resolved),
            Ok(None) => {
                for record in records.iter_mut() {
                    if !has_recorded_media(record) {
                        continue;
                    }
                    let event = recording_trace_event(
                        ErrSeverity::Warn,
                        recording_trace_codes::POLICY_MISSING,
                        "[recording] policy absent; recording kept as local file",
                        Some(record.start_time),
                        serde_json::json!({
                            "stage": "enrich",
                            "recorder_files": record.recorder.len(),
                        }),
                    );
                    append_trace(
                        record.details.metadata.get_or_insert_with(Default::default),
                        event,
                    );
                }
                return Ok(());
            }
            Err(err) => {
                for record in records.iter_mut() {
                    if !has_recorded_media(record) {
                        continue;
                    }
                    let event = recording_trace_event(
                        ErrSeverity::Error,
                        recording_trace_codes::STORAGE_UNAVAILABLE,
                        format!("recording upload storage unavailable: {err}"),
                        Some(record.start_time),
                        serde_json::json!({
                            "stage": "enrich",
                            "error": err.to_string(),
                        }),
                    );
                    append_trace(
                        record.details.metadata.get_or_insert_with(Default::default),
                        event,
                    );
                }
                return Err(err);
            }
        };
        let (policy, targets) = resolved.expect("resolved checked above");
        for record in records {
            match policy.effective_recording_type() {
                RecordingType::Local => self.archive_local_artifacts(&policy, record).await,
                RecordingType::S3 => {
                    // Move generated artifacts into their final dated layout first,
                    // then persist the remote URL before the asynchronous upload.
                    self.archive_local_artifacts(&policy, record).await;
                    Self::preconstruct_s3_urls(&policy, &targets, record)?;
                }
                RecordingType::Http | RecordingType::Sipflow => {}
            }
        }
        Ok(())
    }

    async fn on_record_interrupted(&self, records: &[CallRecord]) {
        let Some(policy) = self.runtime.policy() else {
            return;
        };
        if policy.effective_recording_type() != RecordingType::Http {
            return;
        }
        let Some(address) = policy.url.as_deref() else {
            return;
        };
        for record in records {
            for media in &record.recorder {
                let path = Path::new(&media.path);
                if media
                    .extra
                    .as_ref()
                    .is_some_and(|extra| extra.contains_key("uploadUrl"))
                    || !path.is_file()
                    || upload_success_marker_path(path).exists()
                {
                    continue;
                }
                // Cancellation can interrupt the marker write itself.
                let marker = crate::callrecord::upload_failed_marker_path(path);
                if let Ok(bytes) = tokio::fs::read(&marker).await
                    && serde_json::from_slice::<UploadFailedMarker>(&bytes).is_ok()
                {
                    continue;
                }
                mark_http_retry(record, media, address, 0, "shutdown interrupted upload").await;
            }
        }
    }

    async fn on_record_completed(&self, records: &mut [CallRecord]) -> anyhow::Result<()> {
        use crate::callrecord::{RecordingSubdir, local_archive_path};
        use std::time::Instant;

        // Runs AFTER `CallRecordSaver::save`: the in-memory trace append keeps
        // the record consistent for direct callers, and `trace_post_save`
        // additionally patches the persisted database row.
        let (policy, targets) = match self.runtime.resolve_targets() {
            Ok(Some(resolved)) => resolved,
            Ok(None) => {
                for record in records.iter_mut() {
                    if !has_recorded_media(record) {
                        continue;
                    }
                    trace_post_save(
                        record,
                        self.cipher.as_deref(),
                        self.db.as_ref(),
                        recording_trace_event(
                            ErrSeverity::Warn,
                            recording_trace_codes::POLICY_MISSING,
                            "[recording] policy absent; recording kept as local file",
                            Some(record.start_time),
                            serde_json::json!({ "stage": "completed" }),
                        ),
                    )
                    .await;
                }
                return Ok(());
            }
            Err(err) => {
                for record in records.iter_mut() {
                    if !has_recorded_media(record) {
                        continue;
                    }
                    trace_post_save(
                        record,
                        self.cipher.as_deref(),
                        self.db.as_ref(),
                        recording_trace_event(
                            ErrSeverity::Error,
                            recording_trace_codes::STORAGE_UNAVAILABLE,
                            format!("recording upload storage unavailable: {err}"),
                            Some(record.start_time),
                            serde_json::json!({
                                "stage": "completed",
                                "error": err.to_string(),
                            }),
                        ),
                    )
                    .await;
                }
                return Err(err);
            }
        };
        let recording_type = policy.effective_recording_type();
        if !recording_type.is_file_media() {
            return Ok(());
        }
        // HTTP mode needs the uploader target; a missing `url` historically
        // aborted the batch via `?` — now every record's trace also records
        // why nothing was uploaded.
        if recording_type == RecordingType::Http && targets.http_storage().is_none() {
            for record in records.iter_mut() {
                if !has_recorded_media(record) {
                    continue;
                }
                trace_post_save(
                    record,
                    self.cipher.as_deref(),
                    self.db.as_ref(),
                    recording_trace_event(
                        ErrSeverity::Error,
                        recording_trace_codes::STORAGE_UNAVAILABLE,
                        "recording http upload is not configured (missing url?)",
                        Some(record.start_time),
                        serde_json::json!({ "stage": "completed" }),
                    ),
                )
                .await;
            }
            return Err(anyhow!(
                "recording http upload is not configured (missing url?)"
            ));
        }
        let subdir = RecordingSubdir::parse(policy.subdir.as_deref());
        let root = policy.recorder_path();

        for record in records {
            // File entries are finalized recording artifacts (wav + optional jsonl).
            let mut first_uploaded_url = None;
            let mut segment_summaries = Vec::new();

            for index in 0..record.recorder.len() {
                let (track_id, path, source_tag) = {
                    let media = &record.recorder[index];
                    (
                        media.track_id.clone(),
                        media.path.clone(),
                        media_source_tag(media),
                    )
                };
                if !Path::new(&path).exists() {
                    warn!(
                        call_id = %record.call_id,
                        track_id,
                        path,
                        "recording upload skipped missing local media"
                    );
                    trace_post_save(
                        record,
                        self.cipher.as_deref(),
                        self.db.as_ref(),
                        recording_trace_event(
                            ErrSeverity::Error,
                            recording_trace_codes::MEDIA_MISSING,
                            "recording upload skipped missing local media",
                            Some(record.start_time),
                            serde_json::json!({
                                "stage": "completed",
                                "path": path,
                                "track_id": track_id,
                            }),
                        ),
                    )
                    .await;
                    continue;
                }

                if recording_type == RecordingType::S3 {
                    // Route this entry to its own target: the source tag's
                    // override bucket, or the default bucket when unmapped /
                    // its override failed to build.
                    let Some(spec) = targets.spec_for_tag(Some(&source_tag)) else {
                        warn!(
                            call_id = %record.call_id,
                            track_id,
                            path,
                            "recording upload skipped: no S3 target available"
                        );
                        trace_post_save(
                            record,
                            self.cipher.as_deref(),
                            self.db.as_ref(),
                            recording_trace_event(
                                ErrSeverity::Error,
                                recording_trace_codes::STORAGE_UNAVAILABLE,
                                "recording upload skipped: no S3 target available",
                                Some(record.start_time),
                                serde_json::json!({
                                    "stage": "completed",
                                    "path": path,
                                    "track_id": track_id,
                                    "source": source_tag,
                                }),
                            ),
                        )
                        .await;
                        continue;
                    };
                    let key = Self::storage_key_with_prefix(
                        &policy,
                        spec.root.as_deref(),
                        Path::new(&path),
                    );
                    let url = spec.s3_url(&key);
                    match self
                        .s3_upload_sender
                        .as_ref()
                        .ok_or_else(|| anyhow!("recording S3 uploader is not initialized"))?
                        .try_send(PendingRecordingUpload {
                            path: PathBuf::from(&path),
                            source_tag: source_tag.clone(),
                            call_id: record.database_writeback_id().map(str::to_owned),
                            call_start_time: Some(record.start_time),
                            segment: record
                                .recorder
                                .get(index)
                                .map(|media| segment_ready_snapshot(record, media)),
                        }) {
                        Ok(()) => {
                            info!(
                                call_id = %record.call_id,
                                track_id,
                                path,
                                key,
                                bucket = %spec.bucket,
                                source = %source_tag,
                                "recording queued for upload"
                            );
                            // Evidence that the pipeline accepted the artifact:
                            // when the process dies / restarts before the
                            // background manager uploads it, the CDR still
                            // shows "queued" with no matching "uploaded".
                            trace_post_save(
                                record,
                                self.cipher.as_deref(),
                                self.db.as_ref(),
                                recording_trace_event(
                                    ErrSeverity::Info,
                                    recording_trace_codes::QUEUED,
                                    "recording queued for upload",
                                    Some(record.start_time),
                                    serde_json::json!({
                                        "stage": "completed",
                                        "path": path,
                                        "track_id": track_id,
                                        "key": key,
                                        "bucket": spec.bucket,
                                        "source": source_tag,
                                    }),
                                ),
                            )
                            .await;
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            warn!(
                                call_id = %record.call_id,
                                track_id,
                                path,
                                "recording upload channel full; local file retained"
                            );
                            trace_post_save(
                                record,
                                self.cipher.as_deref(),
                                self.db.as_ref(),
                                recording_trace_event(
                                    ErrSeverity::Warn,
                                    recording_trace_codes::CHANNEL_FULL,
                                    "recording upload channel full; local file retained",
                                    Some(record.start_time),
                                    serde_json::json!({
                                        "stage": "completed",
                                        "path": path,
                                        "track_id": track_id,
                                        "key": key,
                                        "bucket": spec.bucket,
                                    }),
                                ),
                            )
                            .await;
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            warn!(
                                call_id = %record.call_id,
                                track_id,
                                path,
                                "recording uploader stopped; local file retained"
                            );
                            trace_post_save(
                                record,
                                self.cipher.as_deref(),
                                self.db.as_ref(),
                                recording_trace_event(
                                    ErrSeverity::Error,
                                    recording_trace_codes::UPLOADER_STOPPED,
                                    "recording uploader stopped; local file retained",
                                    Some(record.start_time),
                                    serde_json::json!({
                                        "stage": "completed",
                                        "path": path,
                                        "track_id": track_id,
                                        "key": key,
                                        "bucket": spec.bucket,
                                    }),
                                ),
                            )
                            .await;
                        }
                    }
                    if first_uploaded_url.is_none() && track_id != "signaling" {
                        first_uploaded_url = Some(url.clone());
                    }
                    segment_summaries.push(json!({
                        "path": path,
                        "track_id": track_id,
                        "size": record.recorder[index].size,
                        "upload_url": url,
                    }));
                    if let Some(media) = record.recorder.get(index) {
                        self.emit_segment_metadata(record, media, &url);
                    }
                    continue;
                }

                let data = match tokio::fs::read(&path).await {
                    Ok(data) => data,
                    Err(err) => {
                        warn!(
                            call_id = %record.call_id,
                            track_id,
                            path,
                            "recording upload failed to read local media: {err}"
                        );
                        continue;
                    }
                };
                let data_len = data.len();

                match recording_type {
                    RecordingType::Local => {
                        let dest =
                            local_archive_path(&root, Path::new(&path), subdir, record.start_time);
                        if let Some(parent) = dest.parent() {
                            let _ = tokio::fs::create_dir_all(parent).await;
                        }
                        let archived = if dest.as_path() != Path::new(&path) {
                            match tokio::fs::rename(&path, &dest).await {
                                Ok(()) => dest.to_string_lossy().into_owned(),
                                Err(err) => {
                                    warn!(
                                        call_id = %record.call_id,
                                        from = %path,
                                        to = %dest.display(),
                                        %err,
                                        "local recording archive failed; keeping original path"
                                    );
                                    path.clone()
                                }
                            }
                        } else {
                            path.clone()
                        };
                        info!(
                            call_id = %record.call_id,
                            track_id,
                            path = %archived,
                            bytes = data_len,
                            "recording archived locally"
                        );
                        if first_uploaded_url.is_none() && track_id != "signaling" {
                            first_uploaded_url = Some(archived.clone());
                        }
                        if let Some(media) = record.recorder.get_mut(index) {
                            media.path = archived.clone();
                            let extra = media.extra.get_or_insert_with(HashMap::new);
                            extra.insert("uploadUrl".to_string(), json!(archived));
                        }
                        segment_summaries.push(json!({
                            "path": archived,
                            "track_id": track_id,
                            "size": data_len,
                        }));
                        if let Some(media) = record.recorder.get(index) {
                            self.emit_segment_metadata(record, media, &archived);
                        }
                    }
                    RecordingType::Http => {
                        let address = policy.url.clone().unwrap_or_else(|| "http".to_string());
                        let started = Instant::now();
                        let storage = targets
                            .http_storage()
                            .ok_or_else(|| {
                                anyhow!("recording http upload is not configured (missing url?)")
                            })?;
                        let upload = self
                            .upload_http(storage, &policy, record, &track_id, &path, data)
                            .await;
                        let elapsed_ms = started.elapsed().as_millis() as u64;
                        match upload {
                            Ok(url) => {
                                info!(
                                    call_id = %record.call_id,
                                    track_id,
                                    url,
                                    bytes = data_len,
                                    "recording uploaded"
                                );
                                crate::metrics::recording::upload_success("http");
                                if let Ok(age) = (chrono::Utc::now() - record.end_time).to_std() {
                                    let secs = age.as_secs_f64();
                                    crate::metrics::recording::upload_latency_seconds(secs, "http");
                                    if secs > policy.effective_upload_sla_secs() as f64 {
                                        crate::metrics::recording::upload_sla_breach("http");
                                    }
                                }
                                trace_post_save(
                                    record,
                                    self.cipher.as_deref(),
                                    self.db.as_ref(),
                                    recording_trace_event(
                                        ErrSeverity::Info,
                                        recording_trace_codes::UPLOADED,
                                        "recording uploaded via HTTP",
                                        Some(record.start_time),
                                        serde_json::json!({
                                            "stage": "http_upload",
                                            "path": path,
                                            "track_id": track_id,
                                            "url": url,
                                            "bytes": data_len,
                                            "duration_ms": elapsed_ms as i64,
                                        }),
                                    ),
                                )
                                .await;
                                // The CDR row was persisted before this hook
                                // ran and still points at the local file:
                                // write the final URL back.
                                if let (Some(db), Some(stored_call_id)) =
                                    (self.db.as_ref(), record.database_writeback_id())
                                {
                                    let duration_secs =
                                        (record.end_time - record.start_time).num_seconds().max(0)
                                            as i32;
                                    if let Err(err) =
                                        crate::models::call_record::update_recording_url(
                                            db,
                                            stored_call_id,
                                            &url,
                                            duration_secs,
                                        )
                                        .await
                                    {
                                        warn!(
                                            call_id = %record.call_id,
                                            %err,
                                            "failed to write back recording_url after HTTP upload"
                                        );
                                    }
                                }
                                if first_uploaded_url.is_none() && track_id != "signaling" {
                                    first_uploaded_url = Some(url.clone());
                                }
                                if let Some(media) = record.recorder.get_mut(index) {
                                    let extra = media.extra.get_or_insert_with(HashMap::new);
                                    extra.insert("uploadUrl".to_string(), json!(url));
                                }
                                // Only delete local file after a successful remote upload —
                                // unless `[recording].keep_local_days` defers cleanup to the
                                // retry worker's retention sweep.
                                settle_uploaded_local(
                                    policy.effective_keep_local_days(),
                                    std::path::Path::new(path.as_str()),
                                    Some(&record.call_id),
                                )
                                .await;
                                segment_summaries.push(json!({
                                    "path": path,
                                    "track_id": track_id,
                                    "size": data_len,
                                    "upload_url": url,
                                }));
                                if let Some(media) = record.recorder.get(index) {
                                    self.emit_segment_metadata(record, media, &url);
                                }
                            }
                            Err(err) => {
                                warn!(
                                    call_id = %record.call_id,
                                    track_id,
                                    path,
                                    "recording upload failed: {err}"
                                );
                                crate::metrics::recording::upload_failure("http");
                                trace_post_save(
                                    record,
                                    self.cipher.as_deref(),
                                    self.db.as_ref(),
                                    recording_trace_event(
                                        ErrSeverity::Error,
                                        recording_trace_codes::UPLOAD_FAILED,
                                        format!("recording HTTP upload failed: {err}"),
                                        Some(record.start_time),
                                        serde_json::json!({
                                            "stage": "http_upload",
                                            "path": path,
                                            "track_id": track_id,
                                            "address": address,
                                            "error": err.to_string(),
                                            "duration_ms": elapsed_ms as i64,
                                        }),
                                    ),
                                )
                                .await;
                                mark_http_retry(record, &record.recorder[index], &address, elapsed_ms, &err.to_string()).await;
                            }
                        }
                    }
                    RecordingType::S3 => unreachable!("S3 uploads are queued before file reads"),
                    RecordingType::Sipflow => unreachable!("file upload path filtered earlier"),
                }
            }

            // Determine the URL/path from concrete recording evidence only.
            let recording_url = first_uploaded_url
                .clone()
                .or_else(|| record.details.recording_url.clone())
                .or_else(|| {
                    record
                        .recorder
                        .iter()
                        .find(|m| m.track_id != "signaling")
                        .map(|m| m.path.clone())
                });

            // No file was recorded/uploaded and no SipFlow upload URL was supplied.
            if recording_url.is_none() {
                continue;
            }

            let emit_url = first_uploaded_url.as_deref().or_else(|| {
                (record.recorder.is_empty() && record.details.recording_url.is_some())
                    .then(|| recording_url.as_deref().unwrap_or(""))
            });

            if let Some(url) = emit_url {
                let duration_secs =
                    (record.end_time - record.start_time).num_seconds().max(0) as i32;
                record.details.recording_url = Some(url.to_string());
                record.details.recording_duration_secs = Some(duration_secs);

                if !segment_summaries.is_empty() {
                    let meta = record.details.metadata.get_or_insert_with(HashMap::new);
                    meta.insert("recording_segments".to_string(), json!(segment_summaries));
                }

                // Single-notification contract: one `recording_metadata_available`
                // per recording artifact. File-media calls were already notified
                // per segment above (`emit_segment_metadata`); this call-level
                // event now fires ONLY when the call's single artifact was
                // captured by SipFlow (no local segment files, URL stashed by
                // SipFlowUploadHook). The former duplicate notifications —
                // the `full=true` aggregate on segmented calls and `record_end`
                // — are no longer emitted.
                let per_segment_notified =
                    record.recorder.iter().any(|m| m.track_id != "signaling");
                if !per_segment_notified && let Some(ref gw) = self.rwi_gateway {
                    // Same exclusion policy as the per-segment events (see
                    // build_segment_recording_metadata).
                    let extra = record.details.metadata.clone().map(|m| {
                        m.into_iter()
                            .filter(|(k, _)| !EVENT_METADATA_EXCLUDED_KEYS.contains(&k.as_str()))
                            .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                            .collect::<HashMap<_, _>>()
                    });
                    let metadata = RecordingMetadata {
                        // SipFlow capture has no local segment bookkeeping, so
                        // the recording identifier is minted here.
                        unique_id: Some(uuid::Uuid::new_v4().to_string()),
                        filename: recording_filename(record, url),
                        file_size: recording_file_size(record),
                        download_url: Some(url.to_string()),
                        caller_name: extract_sip_username(&record.caller),
                        callee_name: extract_sip_username(&record.callee),
                        call_type: record.details.direction.clone(),
                        call_start_time: Some(record.start_time.to_rfc3339()),
                        call_end_time: Some(record.end_time.to_rfc3339()),
                        upload_time: Some(chrono::Utc::now().to_rfc3339()),
                        // The whole-call SipFlow artifact — the only
                        // recording of this call.
                        full: true,
                        source: Some(crate::callrecord::RecordingSource::Full.as_str().to_string()),
                        extra,
                    };
                    let gw_ref = gw.read();
                    gw_ref.send_to_owner(&crate::rwi::RecordingMetadataAvailable {
                        call_id: record.call_id.clone(),
                        metadata,
                    });
                }
            }
        }

        Ok(())
    }
}

/// Derive the recording file name for `recording_metadata_available`. A local
/// WAV recorder file wins; when media was captured via SipFlow there is no
/// local file, so fall back to the last path segment of the stashed URL and
/// finally to `{call_id}.wav`. Recordings are always WAV, so the returned name
/// always carries a `.wav` extension.
fn recording_filename(record: &CallRecord, url: &str) -> String {
    if let Some(name) = record.recorder.first().and_then(|m| {
        Path::new(&m.path)
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
    }) {
        return name;
    }
    match url.split(['/', '\\', '?', '#']).rfind(|s| !s.is_empty()) {
        Some(segment) => {
            let stem = segment.rsplit('.').next_back().unwrap_or(segment);
            format!("{stem}.wav")
        }
        None => format!("{}.wav", record.call_id),
    }
}

/// Resolve the recording file size for `recording_metadata_available`: the
/// local WAV recorder file size, else the size stashed by the SipFlow upload
/// hooks, else 0.
fn recording_file_size(record: &CallRecord) -> u64 {
    record
        .recorder
        .first()
        .map(|m| m.size)
        .or_else(|| {
            record
                .extensions
                .get::<crate::callrecord::RecordingFileSize>()
                .map(|s| s.0)
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::callrecord::{CallDetails, CallRecordMedia};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    /// Prints the exact wire shape produced by the real serialization path
    /// (`build_segment_recording_metadata` + `RecordingMetadataAvailable`
    /// serde): zero-padded seq in the file name, RFC3339 timestamps, string
    /// extras. Run with `cargo test segment_metadata -- --nocapture`.
    #[test]
    fn segment_metadata_wire_shape() {
        let root = tempfile::tempdir().unwrap();
        let root_session = "0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40";
        // Real naming function — zero-pads seq, sanitizes the label.
        let (seq, path) = crate::callrecord::segmented_wav_path(
            root.path().to_str().unwrap(),
            root_session,
            2,
            "1001",
        );
        let started = chrono::Utc::now();
        let ended = started + chrono::Duration::seconds(28);

        let mut details = CallDetails::default();
        details.direction = "inbound".to_string();
        // Keys the CC session hook publishes into session extensions, copied
        // verbatim into CallDetails.metadata by record_snapshot — plus the
        // console-only heavy keys that must NOT leak into the RWI event.
        details.metadata = Some(std::collections::HashMap::from([
            ("agent_id".to_string(), json!("1001")),
            ("agent_name".to_string(), json!("Agent 1001")),
            ("queue_id".to_string(), json!("support")),
            ("self_ip".to_string(), json!("10.0.0.7")),
            (
                "media_quality".to_string(),
                json!([{"codec": "Opus", "lossPct": 0.0}]),
            ),
            (
                "recording_segments".to_string(),
                json!([{"segmentType": "agent", "size": 153344}]),
            ),
            (
                "trace".to_string(),
                json!([{"kind": "answer", "message": "Call answered"}]),
            ),
        ]));

        // CallRecordMedia.extra exactly as reporter::collect_recording_artifacts writes it.
        let media = CallRecordMedia {
            unique_id: None,
            track_id: format!("segment:agent:{seq}"),
            path: path.to_string_lossy().into_owned(),
            size: 153_344,
            extra: Some(std::collections::HashMap::from([
                ("session_id".to_string(), json!(root_session)),
                ("segment_type".to_string(), json!("agent")),
                ("segment_id".to_string(), json!("9c1f02ab")),
                ("seq".to_string(), json!(seq)),
                ("label".to_string(), json!("1001")),
                ("started_at".to_string(), json!(started.to_rfc3339())),
                ("ended_at".to_string(), json!(ended.to_rfc3339())),
            ])),
        };
        let record = CallRecord {
            call_id: root_session.to_string(),
            start_time: started - chrono::Duration::seconds(17),
            end_time: ended + chrono::Duration::seconds(2),
            caller: "sip:330909@192.168.1.10:5060".to_string(),
            callee: "sip:1001@192.168.1.5:5060".to_string(),
            recorder: vec![media.clone()],
            details,
            ..Default::default()
        };

        let event = crate::rwi::RecordingMetadataAvailable {
            call_id: record.call_id.clone(),
            metadata: build_segment_recording_metadata(
                &record,
                &media,
                path.to_string_lossy().as_ref(),
            ),
        };
        println!("{}", serde_json::to_string_pretty(&event).unwrap());

        let value = serde_json::to_value(&event).unwrap();
        let meta = &value["metadata"];
        assert_eq!(
            meta["filename"].as_str(),
            Some(format!("{}_{}_{}.wav", root_session, "02", "1001").as_str())
        );
        assert_eq!(meta["seq"].as_str(), Some("2"));
        assert_eq!(
            meta["full"].as_bool(),
            Some(false),
            "per-segment event must be marked full=false: {meta}"
        );
        assert_eq!(
            meta["source"].as_str(),
            Some("agent"),
            "per-segment event must carry the canonical source: {meta}"
        );
        assert!(meta.get("caller_name").is_some());

        // Console/CDR-only keys are stripped from the event payload; the
        // event's own segment extras and call-level business keys survive.
        for excluded in [
            "session_id",
            "self_ip",
            "media_quality",
            "recording_segments",
            "trace",
        ] {
            assert!(
                meta.get(excluded).is_none(),
                "event metadata must not carry `{excluded}`: {meta}"
            );
        }
        for expected in [
            "agent_id",
            "agent_name",
            "queue_id",
            "segment_type",
            "segment_id",
        ] {
            assert!(
                meta.get(expected).is_some(),
                "event metadata must keep `{expected}`: {meta}"
            );
        }
    }

    #[test]
    fn segment_metadata_carries_segment_extras_and_call_context() {
        let now = chrono::Utc::now();
        let mut details = CallDetails::default();
        details.direction = "inbound".to_string();
        let mut metadata = std::collections::HashMap::new();
        metadata.insert("agent_id".to_string(), json!("1001"));
        metadata.insert("ivr".to_string(), json!("main"));
        details.metadata = Some(metadata);
        let record = CallRecord {
            call_id: "call-1".into(),
            start_time: now,
            end_time: now + chrono::Duration::seconds(30),
            recorder: vec![],
            details,
            ..Default::default()
        };
        let mut seg_extra = std::collections::HashMap::new();
        seg_extra.insert("segment_type".to_string(), json!("agent"));
        seg_extra.insert("segment_id".to_string(), json!("ab12"));
        seg_extra.insert("seq".to_string(), json!(2));
        seg_extra.insert("label".to_string(), json!("1001"));
        seg_extra.insert("started_at".to_string(), json!("t0"));
        seg_extra.insert("ended_at".to_string(), json!("t1"));
        let media = CallRecordMedia {
            unique_id: None,
            track_id: "segment:agent:ab12".into(),
            path: "/recorders/call-1_02_1001.wav".into(),
            size: 4096,
            extra: Some(seg_extra),
        };
        let meta =
            build_segment_recording_metadata(&record, &media, "https://up/call-1_02_1001.wav");
        assert_eq!(meta.filename, "call-1_02_1001.wav");
        assert_eq!(meta.file_size, 4096);
        assert_eq!(
            meta.download_url.as_deref(),
            Some("https://up/call-1_02_1001.wav")
        );
        assert_eq!(meta.call_type, "inbound");
        let extra = meta.extra.expect("extra");
        assert_eq!(extra.get("agent_id").map(String::as_str), Some("1001"));
        assert_eq!(extra.get("ivr").map(String::as_str), Some("main"));
        assert_eq!(extra.get("seq").map(String::as_str), Some("2"));
        assert_eq!(extra.get("label").map(String::as_str), Some("1001"));
        assert_eq!(extra.get("segment_type").map(String::as_str), Some("agent"));
        assert_eq!(extra.get("started_at").map(String::as_str), Some("t0"));
    }

    /// The vendor acceptance sheet requires `event.metadata.unique_id` (录音
    /// 唯一标识): the per-segment metadata event must carry the recording's
    /// unique id — the same id `record_started` / `record_stopped` use.
    #[test]
    fn segment_metadata_carries_recording_unique_id() {
        let now = chrono::Utc::now();
        let record = CallRecord {
            call_id: "call-uid".into(),
            start_time: now,
            end_time: now + chrono::Duration::seconds(10),
            recorder: vec![],
            details: CallDetails::default(),
            ..Default::default()
        };
        let media = CallRecordMedia {
            unique_id: Some("0e1c8a52-6f1e-4c8d-9a52-6ff5b0f5f9b1".into()),
            track_id: "segment:ivr:1".into(),
            path: "/recorders/call-uid_01_main.wav".into(),
            size: 1024,
            extra: None,
        };
        let meta =
            build_segment_recording_metadata(&record, &media, "https://up/call-uid_01_main.wav");
        assert_eq!(
            meta.unique_id.as_deref(),
            Some("0e1c8a52-6f1e-4c8d-9a52-6ff5b0f5f9b1"),
            "metadata.unique_id must mirror the media entry's id, not be minted fresh"
        );

        // Serialized payload exposes the snake_case key the consumer reads.
        let value = serde_json::to_value(&crate::rwi::RecordingMetadataAvailable {
            call_id: record.call_id.clone(),
            metadata: meta,
        })
        .unwrap();
        assert_eq!(
            value["metadata"]["unique_id"].as_str(),
            Some("0e1c8a52-6f1e-4c8d-9a52-6ff5b0f5f9b1")
        );
    }

    /// Legacy/external media entries without a persisted id still get a
    /// `unique_id` minted (fallback), so the acceptance field is always
    /// present on the event.
    #[test]
    fn segment_metadata_mints_unique_id_when_media_lacks_one() {
        let now = chrono::Utc::now();
        let record = CallRecord {
            call_id: "call-uid-legacy".into(),
            start_time: now,
            end_time: now + chrono::Duration::seconds(10),
            recorder: vec![],
            details: CallDetails::default(),
            ..Default::default()
        };
        let media = CallRecordMedia {
            unique_id: None,
            track_id: "mixed".into(),
            path: "/recorders/legacy.wav".into(),
            size: 1024,
            extra: None,
        };
        let meta = build_segment_recording_metadata(&record, &media, "https://up/legacy.wav");
        let unique_id = meta.unique_id.expect("unique_id must be present");
        assert_eq!(unique_id.len(), 36, "fallback must be a UUID v4 string");
    }

    #[tokio::test]
    async fn aliyun_empty_bucket_and_region_initialize_recording_hook() {
        let policy = RecordingPolicy {
            recording_type: Some(RecordingType::S3),
            vendor: Some(crate::storage::S3Vendor::Aliyun),
            bucket: Some(String::new()),
            region: Some(String::new()),
            endpoint: Some("https://test-bucket.oss-cn-beijing.aliyuncs.com".into()),
            access_key: Some("test".into()),
            secret_key: Some("test".into()),
            root: Some("recordings".into()),
            ..Default::default()
        };
        let (_hook, _, _) = RecordingUploadHook::new(policy.clone()).unwrap();
        let targets = build_recording_targets(&policy).unwrap();
        let mut record = CallRecord {
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".into(),
                path: "call.wav".into(),
                size: 44,
                extra: None,
            }],
            ..Default::default()
        };
        RecordingUploadHook::preconstruct_s3_urls(&policy, &targets, &mut record).unwrap();
        let raw = record.details.recording_url.unwrap();
        assert_eq!(
            raw,
            "https://test-bucket.oss-cn-beijing.aliyuncs.com/recordings/call.wav"
        );
    }

    #[tokio::test]
    async fn s3_enrich_preconstructs_recording_url() {
        let dir = tempfile::tempdir().expect("tempdir");
        let recorder_root = dir.path().join("recorders");
        tokio::fs::create_dir_all(&recorder_root)
            .await
            .expect("create recorder root");
        let recording = recorder_root.join("call.wav");
        tokio::fs::write(&recording, b"wav")
            .await
            .expect("write recording");
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::S3),
            path: Some(recorder_root.to_string_lossy().into_owned()),
            vendor: Some(crate::storage::S3Vendor::Minio),
            bucket: Some("recordings-bucket".into()),
            region: Some("test".into()),
            access_key: Some("test".into()),
            secret_key: Some("test".into()),
            endpoint: Some("http://127.0.0.1:9000".into()),
            root: Some("recordings".into()),
            ..Default::default()
        };
        let (hook, _upload_manager, _) = RecordingUploadHook::new(policy).expect("recording hook");
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "preconstructed-url".into(),
            start_time: now,
            end_time: now + chrono::Duration::seconds(60),
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".into(),
                path: recording.to_string_lossy().into_owned(),
                size: 3,
                extra: None,
            }],
            details: CallDetails::default(),
            ..Default::default()
        };

        hook.on_record_enrich(std::slice::from_mut(&mut record))
            .await
            .expect("enrich");

        let day = now.format("%Y%m%d");
        let expected = format!("http://127.0.0.1:9000/recordings-bucket/recordings/{day}/call.wav");
        assert_eq!(
            record.details.recording_url.as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(record.details.recording_duration_secs, Some(60));
        assert_eq!(
            record.recorder[0]
                .extra
                .as_ref()
                .and_then(|extra| extra.get("uploadUrl"))
                .and_then(|url| url.as_str()),
            Some(expected.as_str())
        );
        assert!(Path::new(&record.recorder[0].path).exists());
        assert!(!recording.exists());
    }

    #[tokio::test]
    async fn s3_uploader_continues_after_failure_and_removes_successful_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let recorder_root = dir.path().join("recorders");
        let dated_root = recorder_root.join("20260826");
        tokio::fs::create_dir_all(&dated_root)
            .await
            .expect("create recorder root");
        let missing = dated_root.join("missing.wav");
        let recording = dated_root.join("call.wav");
        tokio::fs::write(&recording, b"wav")
            .await
            .expect("write recording");
        let object_root = dir.path().join("objects");
        let storage = Storage::new(&StorageConfig::Local {
            path: object_root.to_string_lossy().into_owned(),
        })
        .expect("local object storage");
        let policy = RecordingPolicy {
            path: Some(recorder_root.to_string_lossy().into_owned()),
            root: Some("recordings".into()),
            ..Default::default()
        };
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        let runtime = Arc::new(RecordingUploadRuntime::for_policy(Some(policy.clone())));
        runtime.seed_storage(&policy, storage);
        let mut manager = RecordingUploadManager {
            runtime,
            receiver,
            db: None,
            cipher: None,
        };
        let uploader = crate::utils::spawn(async move {
            manager.serve().await;
        });

        sender
            .send(PendingRecordingUpload {
                path: missing,
                source_tag: "full".to_string(),
                call_id: Some("s3-upload-test".to_string()),
                call_start_time: None,
                segment: None,
            })
            .await
            .expect("queue missing path");
        sender
            .send(PendingRecordingUpload {
                path: recording.clone(),
                source_tag: "full".to_string(),
                call_id: Some("s3-upload-test".to_string()),
                call_start_time: None,
                segment: None,
            })
            .await
            .expect("queue recording");
        drop(sender);
        uploader.await.expect("uploader task");

        assert!(!recording.exists(), "successful upload removes local file");
        assert_eq!(
            tokio::fs::read(object_root.join("recordings/20260826/call.wav"))
                .await
                .expect("uploaded object"),
            b"wav"
        );
    }

    #[tokio::test]
    async fn uploads_file_recording_from_unanswered_early_media_call() {
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let app = axum::Router::new().route(
            "/recording",
            axum::routing::post(move |_request: axum::extract::Request| {
                let request_count = request_count.clone();
                async move {
                    request_count.fetch_add(1, Ordering::Relaxed);
                    "https://recordings.example/early-media.wav"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upload server");
        let address = listener.local_addr().expect("upload server address");
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("early-media.wav");
        tokio::fs::write(&path, b"recorded early media")
            .await
            .expect("write recording");
        let path = path.to_string_lossy().into_owned();
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            url: Some(format!("http://{address}/recording")),
            ..Default::default()
        };
        let (hook, _upload_manager, _) = RecordingUploadHook::new(policy).expect("recording hook");
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "early-media-call".to_string(),
            start_time: now - chrono::Duration::seconds(8),
            answer_time: None,
            end_time: now,
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".to_string(),
                path: path.clone(),
                size: 20,
                extra: None,
            }],
            details: CallDetails {
                status: "failed".to_string(),
                recording_url: Some(path.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("upload early media");

        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert_eq!(
            record.details.recording_url.as_deref(),
            Some("https://recordings.example/early-media.wav")
        );
        assert_eq!(record.details.recording_duration_secs, Some(8));
        assert_eq!(
            record.recorder[0]
                .extra
                .as_ref()
                .and_then(|extra| extra.get("uploadUrl"))
                .and_then(|url| url.as_str()),
            Some("https://recordings.example/early-media.wav")
        );
        assert!(
            !Path::new(&path).exists(),
            "local wav should be deleted after successful HTTP upload"
        );
    }

    #[tokio::test]
    async fn http_upload_uses_configurable_scheme() {
        use axum::body::Bytes as AxumBytes;

        let captured = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let captured_request = captured.clone();
        let app = axum::Router::new().route(
            "/upload/{key}",
            axum::routing::post(
                move |path: axum::extract::Path<String>, body: AxumBytes| {
                    let captured = captured_request.clone();
                    async move {
                        captured.lock().unwrap().extend_from_slice(&body);
                        axum::Json(serde_json::json!({
                            "code": 0,
                            "data": { "url": format!("https://cdn.example/{}", path.0) }
                        }))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upload server");
        let address = listener.local_addr().expect("upload server address");
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("scheme.wav");
        tokio::fs::write(&path, b"scheme-bytes")
            .await
            .expect("write recording");
        let path = path.to_string_lossy().into_owned();

        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            url: Some(format!("http://{address}/upload/{{key}}")),
            file_field: Some("filecontent".to_string()),
            content_type: Some("application/octet-stream".to_string()),
            fields: Some(HashMap::from([(
                "call_id".to_string(),
                "{call_id}".to_string(),
            )])),
            response_url_path: Some("data.url".to_string()),
            response_success: Some(crate::storage::SuccessRule {
                path: "code".to_string(),
                equals: serde_json::json!(0),
            }),
            ..Default::default()
        };
        let (hook, _upload_manager, _) = RecordingUploadHook::new(policy).expect("recording hook");
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "scheme-call".to_string(),
            start_time: now - chrono::Duration::seconds(3),
            answer_time: Some(now - chrono::Duration::seconds(2)),
            end_time: now,
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".to_string(),
                path: path.clone(),
                size: 12,
                extra: None,
            }],
            details: CallDetails::default(),
            ..Default::default()
        };
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("upload via configurable scheme");

        assert_eq!(
            record.details.recording_url.as_deref(),
            Some("https://cdn.example/scheme.wav")
        );

        let body = String::from_utf8_lossy(&captured.lock().unwrap()).to_string();
        assert!(body.contains("name=\"filecontent\""), "custom file field: {body}");
        assert!(body.contains("filename=\"scheme.wav\""), "file name: {body}");
        assert!(body.contains("name=\"call_id\""), "extra field: {body}");
        assert!(body.contains("scheme-call"), "extra field value: {body}");
        assert!(!Path::new(&path).exists(), "local file removed after upload");
    }

    #[tokio::test]
    async fn writes_upload_failed_marker_and_keeps_local_file() {
        use crate::callrecord::upload_failed_marker_path;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fail.wav");
        tokio::fs::write(&path, b"wav-bytes")
            .await
            .expect("write recording");
        let path_str = path.to_string_lossy().into_owned();
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            url: Some("http://127.0.0.1:1/recording".to_string()),
            ..Default::default()
        };
        let (hook, _upload_manager, _) = RecordingUploadHook::new(policy).expect("recording hook");
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "upload-fail-call".to_string(),
            start_time: now - chrono::Duration::seconds(5),
            answer_time: Some(now - chrono::Duration::seconds(4)),
            end_time: now,
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".to_string(),
                path: path_str.clone(),
                size: 9,
                extra: None,
            }],
            details: CallDetails::default(),
            ..Default::default()
        };
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("hook should not fail hard");

        assert!(path.exists(), "local file kept after upload failure");
        let marker = upload_failed_marker_path(&path);
        assert!(marker.exists(), "failure marker written");
        let body = tokio::fs::read_to_string(&marker)
            .await
            .expect("read marker");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("marker json");
        assert!(parsed.get("time").is_some());
        assert!(parsed.get("address").is_some());
        assert!(parsed.get("duration_ms").is_some());
        assert!(parsed.get("error").is_some());
    }

    /// Retention requires successful upload evidence, not merely no failure marker.
    #[tokio::test]
    async fn retention_sweep_removes_only_uploaded_old_wav_files_vendor_review_regression() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("20261101");
        tokio::fs::create_dir_all(&sub).await.expect("mkdir");
        tokio::fs::write(sub.join("old.wav"), b"x")
            .await
            .expect("write");
        tokio::fs::write(sub.join("pending.wav"), b"x")
            .await
            .expect("write");
        tokio::fs::write(sub.join("unqueued.wav"), b"x")
            .await
            .expect("write");
        tokio::fs::write(dir.path().join("notes.txt"), b"x")
            .await
            .expect("write");
        settle_uploaded_local(10, &sub.join("old.wav"), Some("retention-call")).await;
        let pending_marker = crate::callrecord::upload_failed_marker_path(&sub.join("pending.wav"));
        tokio::fs::write(&pending_marker, b"{}")
            .await
            .expect("write marker");

        // A zero window expires confirmed uploads, but cannot authorize unknown files.
        sweep_uploaded_locals(dir.path(), std::time::Duration::from_secs(0))
            .await
            .expect("sweep");
        assert!(!sub.join("old.wav").exists(), "old uploaded wav swept");
        assert!(
            sub.join("unqueued.wav").exists(),
            "unconfirmed upload must retain its only copy"
        );
        assert!(
            sub.join("pending.wav").exists(),
            "pending (failure marker present) must never be swept"
        );
        assert!(
            dir.path().join("notes.txt").exists(),
            "non-wav files untouched"
        );
        assert!(pending_marker.exists(), "pending marker kept with its file");

        // 反向：窗口极长（10 天）→ 什么都不删。
        tokio::fs::write(sub.join("old2.wav"), b"x")
            .await
            .expect("write");
        settle_uploaded_local(10, &sub.join("old2.wav"), Some("retention-call-2")).await;
        sweep_uploaded_locals(dir.path(), std::time::Duration::from_secs(86_400 * 10))
            .await
            .expect("sweep");
        assert!(sub.join("old2.wav").exists(), "long window sweeps nothing");
    }

    #[tokio::test]
    async fn retry_worker_clears_marker_after_http_success_vendor_review_regression() {
        use axum::{Router, body::Bytes, routing::post};
        use std::net::SocketAddr;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        for keep_local_days in [0, 10] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("retry.wav");
            tokio::fs::write(&path, b"wav-bytes")
                .await
                .expect("write recording");
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(11 * 86_400),
                ))
                .unwrap();
            let marker = crate::callrecord::upload_failed_marker_path(&path);
            let body = serde_json::json!({
                "time": chrono::Utc::now().to_rfc3339(),
                "address": "http://placeholder",
                "duration_ms": 1,
                "error": "previous failure",
                "attempts": 1,
                "call_id": "retry-call",
            });
            tokio::fs::write(&marker, serde_json::to_vec_pretty(&body).unwrap())
                .await
                .expect("write marker");

            let hit = Arc::new(AtomicBool::new(false));
            let hit_flag = hit.clone();
            let app = Router::new().route(
                "/recording",
                post(move |_body: Bytes| {
                    let hit_flag = hit_flag.clone();
                    async move {
                        hit_flag.store(true, Ordering::SeqCst);
                        axum::http::StatusCode::OK
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr: SocketAddr = listener.local_addr().expect("addr");
            tokio::spawn(async move {
                axum::serve(listener, app).await.ok();
            });

            let policy = RecordingPolicy {
                enabled: Some(true),
                recording_type: Some(RecordingType::Http),
                path: Some(dir.path().to_string_lossy().into_owned()),
                url: Some(format!("http://{addr}/recording")),
                retry_interval_secs: Some(60),
                retry_max_attempts: Some(5),
                retry_revival_after_secs: None,
                upload_sla_secs: Some(600),
                keep_local_days: Some(keep_local_days),
                ..Default::default()
            };
            let worker = RecordingRetryWorker::with_runtime(Arc::new(
                RecordingUploadRuntime::for_policy(Some(policy)),
            ));
            worker
                .scan_once(worker.runtime.resolve_targets().ok().flatten())
                .await
                .expect("scan");

            assert!(hit.load(Ordering::SeqCst), "upload endpoint hit");
            assert_eq!(
                path.exists(),
                keep_local_days > 0,
                "retention starts at successful upload, not file modification"
            );
            assert!(!marker.exists(), "marker cleared after retry success");
        }
    }

    #[test]
    fn source_path_from_upload_failed_marker() {
        let marker = PathBuf::from("/rec/20260101/.upload_failed.call.wav");
        assert_eq!(
            source_path_from_marker(&marker),
            Some(PathBuf::from("/rec/20260101/call.wav"))
        );
    }

    #[tokio::test]
    async fn local_type_archives_into_daily_subdir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_string_lossy().into_owned();
        let path = dir.path().join("sess.wav");
        tokio::fs::write(&path, b"wav").await.expect("write");
        let path_str = path.to_string_lossy().into_owned();
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Local),
            path: Some(root.clone()),
            subdir: Some("daily".into()),
            ..Default::default()
        };
        let (hook, _upload_manager, _) = RecordingUploadHook::new(policy).expect("hook");
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "local-archive".into(),
            start_time: now,
            answer_time: Some(now),
            end_time: now,
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".into(),
                path: path_str,
                size: 3,
                extra: None,
            }],
            details: CallDetails::default(),
            ..Default::default()
        };
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("archive");
        let day = now.format("%Y%m%d").to_string();
        let archived = Path::new(&root).join(&day).join("sess.wav");
        assert!(archived.exists(), "archived under daily subdir");
        assert_eq!(
            record.details.recording_url.as_deref(),
            Some(archived.to_string_lossy().as_ref())
        );
    }

    #[tokio::test]
    async fn local_type_archives_into_hourly_subdir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_string_lossy().into_owned();
        let path = dir.path().join("sess.wav");
        tokio::fs::write(&path, b"wav").await.expect("write");
        let path_str = path.to_string_lossy().into_owned();
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Local),
            path: Some(root.clone()),
            subdir: Some("hourly".into()),
            ..Default::default()
        };
        let (hook, _upload_manager, _) = RecordingUploadHook::new(policy).expect("hook");
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "local-hourly".into(),
            start_time: now,
            answer_time: Some(now),
            end_time: now,
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".into(),
                path: path_str,
                size: 3,
                extra: None,
            }],
            details: CallDetails::default(),
            ..Default::default()
        };
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("archive");
        let day = now.format("%Y%m%d").to_string();
        let hour = now.format("%H").to_string();
        let archived = Path::new(&root).join(&day).join(&hour).join("sess.wav");
        assert!(archived.exists(), "archived under hourly subdir");
    }

    #[tokio::test]
    async fn uploads_wav_and_jsonl_then_deletes_both() {
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let app = axum::Router::new().route(
            "/recording",
            axum::routing::post(move |_request: axum::extract::Request| {
                let request_count = request_count.clone();
                async move {
                    let n = request_count.fetch_add(1, Ordering::Relaxed);
                    format!("https://recordings.example/file-{n}")
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("addr");
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let wav = dir.path().join("a.wav");
        let jsonl = dir.path().join("a.jsonl");
        tokio::fs::write(&wav, b"wav").await.unwrap();
        tokio::fs::write(&jsonl, b"{}\n").await.unwrap();
        let wav_s = wav.to_string_lossy().into_owned();
        let jsonl_s = jsonl.to_string_lossy().into_owned();

        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            url: Some(format!("http://{address}/recording")),
            ..Default::default()
        };
        let (hook, _upload_manager, _) = RecordingUploadHook::new(policy).unwrap();
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "multi-artifact".into(),
            start_time: now - chrono::Duration::seconds(3),
            answer_time: Some(now - chrono::Duration::seconds(2)),
            end_time: now,
            recorder: vec![
                CallRecordMedia {
                    unique_id: None,
                    track_id: "segment:ivr:1".into(),
                    path: wav_s.clone(),
                    size: 3,
                    extra: None,
                },
                CallRecordMedia {
                    unique_id: None,
                    track_id: "signaling".into(),
                    path: jsonl_s.clone(),
                    size: 3,
                    extra: None,
                },
            ],
            details: CallDetails::default(),
            ..Default::default()
        };
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .unwrap();

        assert_eq!(requests.load(Ordering::Relaxed), 2);
        assert!(!Path::new(&wav_s).exists());
        assert!(!Path::new(&jsonl_s).exists());
        assert!(
            record
                .details
                .recording_url
                .as_deref()
                .is_some_and(|u| u.starts_with("https://recordings.example/"))
        );
    }

    /// Regression: local artifacts must be archived during enrichment (before
    /// the CDR row is persisted) so `recording_url`, `sipflow_jsonl` and
    /// `recording_segments` metadata reference the final daily layout —
    /// archiving only in `on_record_completed` left stale pre-archive paths
    /// in the database and downloads 404'd.
    #[tokio::test]
    async fn enrich_archives_into_daily_subdir_and_rewrites_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_string_lossy().into_owned();
        let wav = dir.path().join("sess.wav");
        let jsonl = dir.path().join("sess.jsonl");
        tokio::fs::write(&wav, b"wav").await.expect("write wav");
        tokio::fs::write(&jsonl, b"{}\n")
            .await
            .expect("write jsonl");
        let wav_s = wav.to_string_lossy().into_owned();
        let jsonl_s = jsonl.to_string_lossy().into_owned();

        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Local),
            path: Some(root.clone()),
            subdir: Some("daily".into()),
            ..Default::default()
        };
        let (hook, _upload_manager, _) = RecordingUploadHook::new(policy).expect("hook");
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "enrich-archive".into(),
            start_time: now,
            answer_time: Some(now),
            end_time: now,
            recorder: vec![
                CallRecordMedia {
                    unique_id: None,
                    track_id: "segment:full:1".into(),
                    path: wav_s,
                    size: 3,
                    extra: None,
                },
                CallRecordMedia {
                    unique_id: None,
                    track_id: "signaling".into(),
                    path: jsonl_s,
                    size: 2,
                    extra: None,
                },
            ],
            details: CallDetails {
                metadata: Some(HashMap::from([
                    (
                        "sipflow_jsonl".to_string(),
                        json!(jsonl.to_string_lossy().into_owned()),
                    ),
                    (
                        "recording_segments".to_string(),
                        json!([{ "path": wav.to_string_lossy().into_owned() }]),
                    ),
                ])),
                ..Default::default()
            },
            ..Default::default()
        };

        hook.on_record_enrich(std::slice::from_mut(&mut record))
            .await
            .expect("enrich");

        let day = now.format("%Y%m%d").to_string();
        let archived_wav = Path::new(&root).join(&day).join("sess.wav");
        let archived_jsonl = Path::new(&root).join(&day).join("sess.jsonl");
        assert!(archived_wav.exists(), "wav archived under daily subdir");
        assert!(archived_jsonl.exists(), "jsonl archived under daily subdir");
        assert!(!wav.exists() && !jsonl.exists(), "originals moved");

        assert_eq!(
            record.recorder[0].path,
            archived_wav.to_string_lossy().into_owned()
        );
        assert_eq!(
            record.details.recording_url.as_deref(),
            Some(archived_wav.to_string_lossy().as_ref()),
            "recording_url must reference the archived path before the DB save"
        );
        let meta = record.details.metadata.as_ref().expect("metadata kept");
        assert_eq!(
            meta.get("sipflow_jsonl"),
            Some(&json!(archived_jsonl.to_string_lossy().into_owned()))
        );
        assert_eq!(
            meta.get("recording_segments")
                .and_then(|s| s.get(0))
                .and_then(|s| s.get("path")),
            Some(&json!(archived_wav.to_string_lossy().into_owned()))
        );

        // completed after enrich is idempotent: no second move, URL stable.
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("completed");
        assert!(archived_wav.exists() && archived_jsonl.exists());
        assert_eq!(
            record.details.recording_url.as_deref(),
            Some(archived_wav.to_string_lossy().as_ref())
        );
    }

    /// Files recorded to operator-supplied paths outside the recorder root
    /// (e.g. an RWI `record` option) must not be moved during enrichment —
    /// they keep the historical completed-stage behavior.
    #[tokio::test]
    async fn enrich_keeps_custom_path_recordings_in_place() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("recorders");
        tokio::fs::create_dir_all(&root).await.expect("mkdir root");
        let custom_dir = dir.path().join("custom");
        tokio::fs::create_dir_all(&custom_dir)
            .await
            .expect("mkdir custom");
        let wav = custom_dir.join("ob.wav");
        tokio::fs::write(&wav, b"wav").await.expect("write");

        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Local),
            path: Some(root.to_string_lossy().into_owned()),
            subdir: Some("daily".into()),
            ..Default::default()
        };
        let (hook, _upload_manager, _) = RecordingUploadHook::new(policy).expect("hook");
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "custom-path".into(),
            start_time: now,
            answer_time: Some(now),
            end_time: now,
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".into(),
                path: wav.to_string_lossy().into_owned(),
                size: 3,
                extra: None,
            }],
            details: CallDetails::default(),
            ..Default::default()
        };

        hook.on_record_enrich(std::slice::from_mut(&mut record))
            .await
            .expect("enrich");
        assert!(
            wav.exists(),
            "enrich must not move files outside the recorder root"
        );
        assert_eq!(record.recorder[0].path, wav.to_string_lossy().into_owned());
        assert_eq!(
            record.details.recording_url, None,
            "enrich must not synthesize a recording_url when nothing moved"
        );
    }

    /// Single-notification contract: a segmented (file-media) call must emit
    /// exactly one `recording_metadata_available` per segment (`full=false`)
    /// and never the former call-level `full=true` aggregate — the duplicate
    /// notifications that consumers received under the old contract.
    #[tokio::test]
    async fn segmented_call_emits_only_per_segment_events() {
        use crate::rwi::RwiGateway;
        use parking_lot::RwLock;
        use std::sync::Arc;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let recorder_root = dir.path().join("recorders");
        tokio::fs::create_dir_all(&recorder_root)
            .await
            .expect("create recorder root");
        let seg_paths: Vec<std::path::PathBuf> = ["call_01_ivr.wav", "call_02_agent.wav"]
            .iter()
            .map(|name| {
                let path = recorder_root.join(name);
                std::fs::write(&path, b"wav").expect("write segment file");
                path
            })
            .collect();

        let gateway = Arc::new(RwLock::new(RwiGateway::new()));
        let mut event_rx = gateway.read().subscribe_events();

        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Local),
            path: Some(recorder_root.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let (hook, _upload_manager, _) =
            RecordingUploadHook::new(policy).expect("recording hook");
        let hook = hook.with_rwi_gateway(gateway.clone());

        let now = chrono::Utc::now();
        let mk_media = |idx: usize, seg_type: &str| CallRecordMedia {
            unique_id: Some(format!("uid-{idx}")),
            track_id: format!("segment:{seg_type}:{idx}"),
            path: seg_paths[idx].to_string_lossy().into_owned(),
            size: 3,
            extra: Some(std::collections::HashMap::from([
                (
                    "segment_type".to_string(),
                    serde_json::Value::String(seg_type.to_string()),
                ),
                ("segment_id".to_string(), serde_json::Value::String(idx.to_string())),
            ])),
        };
        let mut record = CallRecord {
            call_id: "segmented-call".into(),
            session_id: Some("original-call".into()),
            start_time: now,
            end_time: now + chrono::Duration::seconds(30),
            recorder: vec![mk_media(0, "ivr"), mk_media(1, "agent")],
            details: CallDetails {
                metadata: Some(HashMap::from([(
                    "consult_parent_session_id".into(),
                    json!("original-call"),
                )])),
                ..Default::default()
            },
            ..Default::default()
        };

        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("on_record_completed");

        let mut per_segment = 0u32;
        let mut aggregate = 0u32;
        let deadline = Duration::from_millis(200);
        let start = std::time::Instant::now();
        loop {
            match tokio::time::timeout(deadline.saturating_sub(start.elapsed()), event_rx.recv())
                .await
            {
                Ok(Ok(entry)) => {
                    if entry.call_id != "segmented-call" {
                        continue;
                    }
                    if entry.event.event_type == "recording_metadata_available" {
                        assert_eq!(
                            entry.event.payload["session_id"], "original-call",
                            "the upload must retain the original call after live metadata is gone"
                        );
                        assert_eq!(entry.event.payload["call_id"], "segmented-call");
                        let full = entry.event.payload["metadata"]["full"].as_bool();
                        if full == Some(true) {
                            aggregate += 1;
                        } else {
                            per_segment += 1;
                            let source = entry.event.payload["metadata"]["source"].as_str();
                            assert!(
                                source == Some("ivr") || source == Some("agent"),
                                "per-segment events must carry their canonical source, got {source:?}"
                            );
                        }
                    }
                    assert!(
                        entry.event.event_type != "record_end",
                        "record_end must no longer be emitted"
                    );
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                    panic!("event tap lagged by {n} messages");
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_timeout) => break,
            }
        }

        assert_eq!(
            per_segment, 2,
            "each segment must get exactly one full=false event"
        );
        assert_eq!(
            aggregate, 0,
            "segmented calls must not receive the former full=true aggregate event"
        );
    }

    fn source_media(path: &Path, track_id: &str, segment_type: &str) -> CallRecordMedia {
        CallRecordMedia {
            unique_id: None,
            track_id: track_id.to_string(),
            path: path.to_string_lossy().into_owned(),
            size: 1,
            extra: Some(std::collections::HashMap::from([(
                "segment_type".to_string(),
                json!(segment_type),
            )])),
        }
    }

    #[test]
    fn media_source_tag_classifies_entries() {
        let base = Path::new("/tmp/x.wav");
        let tag = |media: CallRecordMedia| media_source_tag(&media);
        // Dialplan-level whole-call artifact → full.
        assert_eq!(
            tag(CallRecordMedia {
                unique_id: None,
                track_id: "mixed".into(),
                path: base.to_string_lossy().into_owned(),
                size: 0,
                extra: None,
            }),
            "full"
        );
        // Segment extras drive the canonical tag.
        assert_eq!(tag(source_media(base, "segment:agent:1", "agent")), "agent");
        assert_eq!(
            tag(source_media(base, "segment:ringing:1", "ringing")),
            "ringing"
        );
        // Custom tags classify as external; missing tag → full.
        assert_eq!(
            tag(source_media(base, "segment:csat:1", "csat")),
            "external"
        );
        assert_eq!(
            tag(CallRecordMedia {
                unique_id: None,
                track_id: "segment:ivr:1".into(),
                path: base.to_string_lossy().into_owned(),
                size: 0,
                extra: None,
            }),
            "full"
        );
    }

    fn s3_policy_with_sources() -> RecordingPolicy {
        RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::S3),
            path: Some("/tmp/recorders".into()),
            vendor: Some(crate::storage::S3Vendor::Minio),
            bucket: Some("default-bucket".into()),
            region: Some("us-east-1".into()),
            access_key: Some("ak".into()),
            secret_key: Some("sk".into()),
            endpoint: Some("http://default:9000".into()),
            root: Some("base".into()),
            sources: Some(std::collections::HashMap::from([
                (
                    "agent".to_string(),
                    crate::config::RecordingS3Target {
                        bucket: "isc_sr".into(),
                        vendor: Some(crate::storage::S3Vendor::Aliyun),
                        region: None,
                        access_key: Some("a2".into()),
                        secret_key: Some("s2".into()),
                        endpoint: Some("http://v2:9000".into()),
                        root: Some("agent".into()),
                    },
                ),
                (
                    "Ringing".to_string(),
                    crate::config::RecordingS3Target {
                        bucket: "test2".into(),
                        vendor: None,
                        region: None,
                        access_key: None,
                        secret_key: None,
                        endpoint: None,
                        root: None,
                    },
                ),
            ])),
            ..Default::default()
        }
    }

    #[test]
    fn build_recording_targets_maps_sources_and_falls_back() {
        let policy = s3_policy_with_sources();
        let targets = build_recording_targets(&policy).expect("targets");

        // Key normalization: config keys are case/space insensitive.
        assert_eq!(
            targets.spec_for_tag(Some("agent")).unwrap().bucket,
            "isc_sr"
        );
        assert_eq!(
            targets
                .spec_for_tag(Some("agent"))
                .unwrap()
                .root
                .as_deref(),
            Some("agent")
        );
        assert_eq!(
            targets.spec_for_tag(Some("RINGING")).unwrap().bucket,
            "test2"
        );
        // Unmapped sources and missing tags resolve to the default bucket.
        assert_eq!(
            targets.spec_for_tag(Some("ivr")).unwrap().bucket,
            "default-bucket"
        );
        assert_eq!(
            targets.spec_for_tag(Some("full")).unwrap().bucket,
            "default-bucket"
        );
        assert_eq!(targets.spec_for_tag(None).unwrap().bucket, "default-bucket");
        // The default target carries the main section's key prefix.
        assert_eq!(
            targets.spec_for_tag(None).unwrap().root.as_deref(),
            Some("base")
        );
        // All S3 targets are presign candidates: the default bucket first,
        // then the per-source overrides (HashMap order).
        let buckets: Vec<&str> = targets
            .s3_targets()
            .map(|spec| spec.bucket.as_str())
            .collect();
        assert_eq!(buckets.first(), Some(&"default-bucket"));
        assert_eq!(buckets.len(), 3);
        assert!(buckets.contains(&"isc_sr") && buckets.contains(&"test2"));
    }

    #[test]
    fn broken_source_target_degrades_to_default_bucket() {
        // R3: a per-source entry with a partial credential pair fails its
        // Storage build but must not poison the whole target set.
        let mut policy = s3_policy_with_sources();
        policy.sources.as_mut().unwrap().insert(
            "ivr".to_string(),
            crate::config::RecordingS3Target {
                bucket: "test1".into(),
                access_key: Some("only-access-key".into()),
                secret_key: None,
                ..Default::default()
            },
        );
        let targets = build_recording_targets(&policy).expect("targets still build");
        assert_eq!(
            targets.spec_for_tag(Some("ivr")).unwrap().bucket,
            "default-bucket",
            "broken ivr override must fall back to the default bucket"
        );
        assert_eq!(
            targets.spec_for_tag(Some("agent")).unwrap().bucket,
            "isc_sr",
            "healthy overrides must be unaffected"
        );
    }

    #[test]
    fn preconstruct_s3_urls_routes_per_source() {
        let policy = s3_policy_with_sources();
        let targets = build_recording_targets(&policy).expect("targets");
        let mut record = CallRecord {
            call_id: "multi".into(),
            start_time: chrono::Utc::now(),
            end_time: chrono::Utc::now() + chrono::Duration::seconds(10),
            recorder: vec![
                source_media(Path::new("/tmp/recorders/a.wav"), "segment:agent:1", "agent"),
                source_media(Path::new("/tmp/recorders/r.wav"), "segment:ringing:1", "ringing"),
                CallRecordMedia {
                    unique_id: None,
                    track_id: "mixed".into(),
                    path: "/tmp/recorders/full.wav".into(),
                    size: 1,
                    extra: None,
                },
            ],
            details: CallDetails::default(),
            ..Default::default()
        };

        RecordingUploadHook::preconstruct_s3_urls(&policy, &targets, &mut record)
            .expect("preconstruct");

        let url = |index: usize| {
            record.recorder[index]
                .extra
                .as_ref()
                .unwrap()
                .get("uploadUrl")
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        };
        // agent → v2/isc_sr with its own prefix; ringing → test2 (no prefix,
        // no endpoint of its own → bare s3:// URL); full → default bucket
        // with the main root prefix. Per-entry fields are independent — the
        // ringing target does NOT inherit the main endpoint. The Aliyun
        // vendor renders virtual-host style URLs (no bucket path segment).
        assert_eq!(url(0), "http://v2:9000/agent/a.wav");
        assert_eq!(url(1), "s3://test2/r.wav");
        assert_eq!(url(2), "http://default:9000/default-bucket/base/full.wav");
        // The call-level recording URL is the first non-signaling media URL.
        assert_eq!(
            record.details.recording_url.as_deref(),
            Some("http://v2:9000/agent/a.wav")
        );
    }

    #[tokio::test]
    async fn serve_routes_uploads_by_source_tag() {
        let dir = tempfile::tempdir().expect("tempdir");
        let recorder_root = dir.path().join("recorders");
        tokio::fs::create_dir_all(&recorder_root)
            .await
            .expect("create recorder root");
        let agent_wav = recorder_root.join("agent.wav");
        let full_wav = recorder_root.join("full.wav");
        tokio::fs::write(&agent_wav, b"agent").await.expect("write");
        tokio::fs::write(&full_wav, b"full").await.expect("write");

        let default_objects = dir.path().join("objects-default");
        let agent_objects = dir.path().join("objects-agent");
        let policy = RecordingPolicy {
            path: Some(recorder_root.to_string_lossy().into_owned()),
            root: Some("base".into()),
            ..Default::default()
        };
        let runtime = Arc::new(RecordingUploadRuntime::for_policy(Some(policy.clone())));
        runtime.seed_targets(
            &policy,
            RecordingTargets {
                recording_type: RecordingType::S3,
                default: Some(S3TargetSpec {
                    storage: Storage::new(&StorageConfig::Local {
                        path: default_objects.to_string_lossy().into_owned(),
                    })
                    .expect("default storage"),
                    bucket: "default-bucket".into(),
                    endpoint: None,
                    vendor: None,
                    root: Some("base".into()),
                }),
                http: None,
                by_tag: std::collections::HashMap::from([(
                    "agent".to_string(),
                    S3TargetSpec {
                        storage: Storage::new(&StorageConfig::Local {
                            path: agent_objects.to_string_lossy().into_owned(),
                        })
                        .expect("agent storage"),
                        bucket: "isc_sr".into(),
                        endpoint: None,
                        vendor: None,
                        root: Some("agent".into()),
                    },
                )]),
            },
        );
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        let mut manager = RecordingUploadManager {
            runtime,
            receiver,
            db: None,
            cipher: None,
        };
        let uploader = crate::utils::spawn(async move { manager.serve().await });
        sender
            .send(PendingRecordingUpload {
                path: agent_wav.clone(),
                source_tag: "agent".to_string(),
                call_id: Some("per-source-test".to_string()),
                call_start_time: None,
                segment: None,
            })
            .await
            .expect("queue agent");
        sender
            .send(PendingRecordingUpload {
                path: full_wav.clone(),
                source_tag: "ivr".to_string(),
                call_id: Some("per-source-test".to_string()),
                call_start_time: None,
                segment: None,
            })
            .await
            .expect("queue unmapped tag → default");
        drop(sender);
        uploader.await.expect("uploader task");

        // agent tag → per-source bucket + prefix; unmapped tag → default.
        assert_eq!(
            tokio::fs::read(agent_objects.join("agent/agent.wav"))
                .await
                .expect("agent object"),
            b"agent"
        );
        assert_eq!(
            tokio::fs::read(default_objects.join("base/full.wav"))
                .await
                .expect("default object"),
            b"full"
        );
        assert!(!agent_wav.exists() && !full_wav.exists());
    }

    #[test]
    fn upload_failed_marker_carries_source_and_reads_legacy_markers() {
        // Legacy marker (pre per-source routing): no `source` field → None →
        // retries into the default bucket.
        let legacy: UploadFailedMarker = serde_json::from_str(
            r#"{
                "time": "2026-01-01T00:00:00Z",
                "address": "s3://old-bucket/k",
                "duration_ms": 10,
                "error": "boom",
                "attempts": 2,
                "call_id": "c1"
            }"#,
        )
        .expect("legacy marker parses");
        assert_eq!(legacy.source, None);
        assert_eq!(legacy.attempts, 2);

        // New markers round-trip the source tag.
        let marker = UploadFailedMarker {
            time: "2026-01-01T00:00:00Z".into(),
            address: "s3://isc_sr/k".into(),
            duration_ms: 5,
            error: "boom".into(),
            attempts: 1,
            call_id: Some("c1".into()),
            pending_rows: Vec::new(),
            source: Some("agent".into()),
            segment: None,
        };
        let json = serde_json::to_value(&marker).expect("serialize");
        assert_eq!(json["source"], "agent");
        assert!(json.get("segment").is_none(), "no snapshot, no key");
        let parsed: UploadFailedMarker = serde_json::from_value(json).expect("round-trip");
        assert_eq!(parsed.source.as_deref(), Some("agent"));
    }

    // ── CDR call-trace integration ────────────────────────────────────────────

    use crate::models::call_record::{ActiveModel, Column, Entity as CallRecordEntity};
    use sea_orm::{ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};

    /// Create an in-memory CDR row so post-save trace patches have a target
    /// (the real pipeline persists the row between enrich and completed).
    async fn trace_test_db(call_id: &str) -> DatabaseConnection {
        let db = crate::models::connect_db("sqlite::memory:", None)
            .await
            .expect("in-memory db");
        crate::callrecord::create_call_record_table(&db, "rustpbx_call_records")
            .await
            .expect("create table");
        let now = chrono::Utc::now();
        let row = ActiveModel {
            call_id: Set(call_id.to_string()),
            direction: Set("inbound".to_string()),
            status: Set("completed".to_string()),
            started_at: Set(now),
            duration_secs: Set(0),
            has_transcript: Set(false),
            transcript_status: Set("pending".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        CallRecordEntity::insert(row)
            .exec(&db)
            .await
            .expect("insert row");
        db
    }

    async fn stored_row(
        db: &DatabaseConnection,
        call_id: &str,
    ) -> crate::models::call_record::Model {
        CallRecordEntity::find()
            .filter(Column::CallId.eq(call_id))
            .one(db)
            .await
            .expect("query")
            .expect("row must exist")
    }

    async fn stored_trace(db: &DatabaseConnection, call_id: &str) -> Vec<serde_json::Value> {
        stored_row(db, call_id)
            .await
            .metadata
            .and_then(|meta| meta.get("trace").cloned())
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default()
    }

    fn trace_entry<'a>(trace: &'a [serde_json::Value], code: &str) -> &'a serde_json::Value {
        trace
            .iter()
            .find(|entry| entry["code"] == code)
            .unwrap_or_else(|| panic!("trace entry {code} missing: {trace:?}"))
    }

    #[tokio::test]
    async fn append_call_trace_merges_into_existing_metadata() {
        let db = trace_test_db("append-trace").await;
        // No cipher: the disabled posture appends the plain array.
        crate::callrecord::database::append_call_trace(
            &db,
            "append-trace",
            vec![serde_json::json!({"code": "recording.upload_failed", "message": "a"})],
            None,
        )
        .await
        .expect("first append");
        crate::callrecord::database::append_call_trace(
            &db,
            "append-trace",
            vec![serde_json::json!({"code": "recording.uploaded", "message": "b"})],
            None,
        )
        .await
        .expect("second append");
        let trace = stored_trace(&db, "append-trace").await;
        assert_eq!(trace.len(), 2, "events must accumulate, not replace");
        assert_eq!(trace[0]["code"], "recording.upload_failed");
        assert_eq!(trace[1]["code"], "recording.uploaded");

        // Unknown call id: silent no-op (s3/http/local CDR storages keep no row).
        crate::callrecord::database::append_call_trace(
            &db,
            "no-such-row",
            vec![serde_json::json!({"code": "x"})],
            None,
        )
        .await
        .expect("no-op for missing row");
    }

    /// Sealing round-trip fake for cross-shape tests: `e1.cdr.<payload>`.
    struct SealRoundTripCipher;

    #[async_trait::async_trait]
    impl rustpbx_crypto::FieldCipher for SealRoundTripCipher {
        fn is_encoded(&self, value: &str) -> bool {
            value.starts_with("e1.cdr.")
        }

        async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values.iter().map(|v| format!("e1.cdr.{v}")).collect())
        }

        async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values
                .iter()
                .map(|v| {
                    v.strip_prefix("e1.cdr.")
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect())
        }
    }

    /// Seed the row the way the saver leaves it: the whole trace array
    /// sealed as one envelope string under [`SealRoundTripCipher`]. Returns
    /// the sealed string as stored.
    async fn seed_sealed_trace(db: &DatabaseConnection, call_id: &str) -> String {
        let history = serde_json::json!([
            {"kind": "dialplan", "ts": 0},
            {"kind": "answer", "ts": 15},
            {"kind": "end", "ts": 27000},
        ]);
        let serialized = serde_json::to_string(&history).unwrap();
        let sealed = format!("e1.cdr.{serialized}");
        let mut active: crate::models::call_record::ActiveModel =
            stored_row(db, call_id).await.into();
        active.metadata = Set(Some(serde_json::json!({"trace": sealed})));
        active.updated_at = Set(chrono::Utc::now());
        sea_orm::ActiveModelTrait::update(active, db)
            .await
            .expect("seed metadata");
        sealed
    }

    /// Open a sealed trace string and return its event array (the sealing
    /// fake does not transform the payload, so no un-reversing here).
    fn open_sealed_trace(sealed: &str) -> Vec<serde_json::Value> {
        let payload = sealed
            .strip_prefix("e1.cdr.")
            .expect("trace must stay a sealed string");
        serde_json::from_str::<serde_json::Value>(payload)
            .expect("sealed payload must decode to the trace array")
            .as_array()
            .expect("trace array")
            .clone()
    }

    /// Case 096 through the hook's own seam: the saver sealed the trace, the
    /// upload hook runs without the cipher, and its append must degrade to a
    /// no-op instead of writing a fresh one-event array over the history.
    #[tokio::test]
    async fn cipherless_upload_append_never_clobbers_a_sealed_trace() {
        let db = trace_test_db("sealed-append").await;
        let sealed = seed_sealed_trace(&db, "sealed-append").await;

        append_recording_trace_db(
            None,
            Some(&db),
            Some("sealed-append"),
            &[recording_trace_event(
                ErrSeverity::Info,
                recording_trace_codes::UPLOADED,
                "uploaded",
                None,
                serde_json::Value::Null,
            )],
        )
        .await;

        let row = stored_row(&db, "sealed-append").await;
        let trace = row.metadata.expect("metadata present")["trace"].clone();
        let stored = trace
            .as_str()
            .expect("trace must stay a sealed string, not a plain array")
            .to_string();
        assert_eq!(
            stored, sealed,
            "a cipherless hook append must not clobber the sealed history"
        );
    }

    /// Vendor acceptance (case 096 follow-up): the HTTP upload FAILURE path
    /// with the cipher wired must keep the sealed history and append the
    /// failure event INTO the envelope — not overwrite it.
    #[tokio::test]
    async fn upload_failure_preserves_a_sealed_trace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fail-sealed.wav");
        tokio::fs::write(&path, b"wav-bytes").await.expect("write recording");
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            url: Some("http://127.0.0.1:1/recording".to_string()),
            ..Default::default()
        };
        let db = trace_test_db("fail-sealed").await;
        let sealed = seed_sealed_trace(&db, "fail-sealed").await;
        let runtime = Arc::new(RecordingUploadRuntime::for_policy(Some(policy)));
        let (hook, _, _) = RecordingUploadHook::with_runtime_and_db(
            runtime,
            Some(db.clone()),
            Arc::new(SealRoundTripCipher),
        )
        .expect("hook with db");
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "fail-sealed".to_string(),
            start_time: now - chrono::Duration::seconds(5),
            answer_time: Some(now - chrono::Duration::seconds(4)),
            end_time: now,
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".to_string(),
                path: path.to_string_lossy().into_owned(),
                size: 9,
                extra: None,
            }],
            details: CallDetails::default(),
            ..Default::default()
        };
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("hook should not fail hard");

        let row = stored_row(&db, "fail-sealed").await;
        let stored = row.metadata.expect("metadata present")["trace"]
            .as_str()
            .expect("trace must stay sealed after the failed upload")
            .to_string();
        assert_ne!(stored, sealed, "the failure event must be appended");
        let items = open_sealed_trace(&stored);
        assert_eq!(items.len(), 4, "history plus the failure event");
        assert_eq!(items[0]["kind"], "dialplan");
        assert_eq!(items[3]["code"], "recording.upload_failed");
    }

    /// Vendor acceptance (case 096 follow-up): the HTTP upload SUCCESS path
    /// — the shape the customer actually hit — must append into the sealed
    /// envelope and write the recording URL back.
    #[tokio::test]
    async fn upload_success_preserves_a_sealed_trace() {
        const UPLOADED_URL: &str = "https://recordings.example/sealed-success.wav";
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let app = axum::Router::new().route(
            "/recording",
            axum::routing::post(move |_body: axum::body::Bytes| {
                let request_count = request_count.clone();
                async move {
                    request_count.fetch_add(1, Ordering::Relaxed);
                    axum::Json(json!({
                        "status": "success",
                        "download_url_https": UPLOADED_URL,
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("addr");
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sealed-success.wav");
        tokio::fs::write(&path, b"wav-bytes").await.expect("write");
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            url: Some(format!("http://{address}/recording")),
            method: Some("POST".to_string()),
            file_field: Some("filecontent".to_string()),
            file_name: Some("{key}".to_string()),
            content_type: Some("application/octet-stream".to_string()),
            response_url_path: Some("download_url_https".to_string()),
            response_success: Some(crate::storage::SuccessRule {
                path: "status".to_string(),
                equals: json!("success"),
            }),
            ..Default::default()
        };
        let db = trace_test_db("success-sealed").await;
        let sealed = seed_sealed_trace(&db, "success-sealed").await;
        let runtime = Arc::new(RecordingUploadRuntime::for_policy(Some(policy)));
        let (hook, _, _) = RecordingUploadHook::with_runtime_and_db(
            runtime,
            Some(db.clone()),
            Arc::new(SealRoundTripCipher),
        )
        .expect("hook with db");
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "success-sealed".to_string(),
            session_id: Some("success-sealed".to_string()),
            start_time: now - chrono::Duration::seconds(8),
            answer_time: Some(now - chrono::Duration::seconds(7)),
            end_time: now,
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".to_string(),
                path: path.to_string_lossy().into_owned(),
                size: 9,
                extra: None,
            }],
            details: CallDetails::default(),
            ..Default::default()
        };
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("hook");

        assert_eq!(requests.load(Ordering::Relaxed), 1, "one upload");
        let row = stored_row(&db, "success-sealed").await;
        assert_eq!(row.recording_url.as_deref(), Some(UPLOADED_URL));
        let stored = row.metadata.expect("metadata present")["trace"]
            .as_str()
            .expect("trace must stay sealed after the upload")
            .to_string();
        assert_ne!(stored, sealed, "the uploaded event must be appended");
        let items = open_sealed_trace(&stored);
        assert_eq!(items.len(), 4, "history plus the uploaded event");
        assert_eq!(items[3]["code"], "recording.uploaded");
    }

    /// Vendor acceptance (case 096 follow-up): the RETRY worker uses the
    /// same cipher; a retry success on a sealed row appends into the
    /// envelope and keeps the history.
    #[tokio::test]
    async fn retry_success_preserves_a_sealed_trace() {
        use axum::{Router, body::Bytes, routing::post};

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("retry-sealed.wav");
        tokio::fs::write(&path, b"wav-bytes").await.expect("write");
        let marker = crate::callrecord::upload_failed_marker_path(&path);
        let body = serde_json::json!({
            "time": chrono::Utc::now().to_rfc3339(),
            "address": "http://placeholder",
            "duration_ms": 1,
            "error": "previous failure",
            "attempts": 1,
            "call_id": "retry-sealed-call",
        });
        tokio::fs::write(&marker, serde_json::to_vec_pretty(&body).unwrap())
            .await
            .expect("write marker");

        let app = Router::new().route(
            "/recording",
            post(|_body: Bytes| async { axum::http::StatusCode::OK }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let db = trace_test_db("retry-sealed-call").await;
        let sealed = seed_sealed_trace(&db, "retry-sealed-call").await;
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            path: Some(dir.path().to_string_lossy().into_owned()),
            url: Some(format!("http://{addr}/recording")),
            retry_interval_secs: Some(60),
            ..Default::default()
        };
        let worker = RecordingRetryWorker::with_runtime(Arc::new(
            RecordingUploadRuntime::for_policy(Some(policy)),
        ))
        .with_db(db.clone())
        .with_cipher(Some(Arc::new(SealRoundTripCipher)));
        worker
            .scan_once(worker.runtime.resolve_targets().ok().flatten())
            .await
            .expect("scan");

        assert!(!marker.exists(), "marker cleared after retry success");
        let row = stored_row(&db, "retry-sealed-call").await;
        assert_eq!(
            row.recording_url.as_deref(),
            Some(format!("http://{addr}/recording").as_str()),
            "retry success must write the final URL back"
        );
        let stored = row.metadata.expect("metadata present")["trace"]
            .as_str()
            .expect("trace must stay sealed after the retry")
            .to_string();
        assert_ne!(stored, sealed, "the retry event must be appended");
        let items = open_sealed_trace(&stored);
        assert_eq!(items.len(), 4, "history plus the retry event");
        assert_eq!(items[3]["code"], "recording.retry_succeeded");
        assert_eq!(items[3]["detail"]["attempts"], 2);
    }

    #[tokio::test]
    async fn http_upload_failure_appends_trace_to_cdr_row() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fail-trace.wav");
        tokio::fs::write(&path, b"wav-bytes")
            .await
            .expect("write recording");
        let path_str = path.to_string_lossy().into_owned();
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            url: Some("http://127.0.0.1:1/recording".to_string()),
            ..Default::default()
        };
        let db = trace_test_db("upload-fail-trace").await;
        let runtime = Arc::new(RecordingUploadRuntime::for_policy(Some(policy)));
        let (hook, _, _) =
            RecordingUploadHook::with_runtime_and_db(runtime, Some(db.clone()), Arc::new(rustpbx_crypto::IdentityCipher))
                .expect("hook with db");
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "upload-fail-trace".to_string(),
            start_time: now - chrono::Duration::seconds(5),
            answer_time: Some(now - chrono::Duration::seconds(4)),
            end_time: now,
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".to_string(),
                path: path_str,
                size: 9,
                extra: None,
            }],
            details: CallDetails::default(),
            ..Default::default()
        };
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("hook should not fail hard");

        let trace = stored_trace(&db, "upload-fail-trace").await;
        let entry = trace_entry(&trace, "recording.upload_failed");
        assert_eq!(entry["kind"], "error");
        assert_eq!(entry["detail"]["address"], "http://127.0.0.1:1/recording");
        assert!(
            entry["detail"]["error"]
                .as_str()
                .is_some_and(|e| !e.is_empty()),
            "error message must be captured"
        );
        assert!(
            entry["detail"]["duration_ms"].as_i64().is_some(),
            "attempt duration must be captured"
        );
        // ts is the ms offset from the call start.
        assert!(entry["ts"].as_i64().is_some_and(|ts| ts >= 4_000));
    }

    #[tokio::test]
    async fn http_upload_success_writes_back_recording_url_and_trace() {
        const ROOT_ID: &str = "original-session";
        const UUID: &str = "a24a6f39-aaf8-4db7-a6e0-6348655aa1ac";
        const WAV: &[u8] = include_bytes!("../../fixtures/sample.wav");
        const UPLOADED_URL: &str = "https://recordings.example/trace-success.wav";
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let app = axum::Router::new().route(
            "/recording",
            axum::routing::post(move |body: axum::body::Bytes| {
                let request_count = request_count.clone();
                async move {
                    assert!(body.windows(WAV.len()).any(|window| window == WAV));
                    assert!(body.windows(11).any(|window| window == b"filecontent"));
                    request_count.fetch_add(1, Ordering::Relaxed);
                    axum::Json(json!({
                        "status": "success",
                        "download_url_https": UPLOADED_URL,
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("addr");
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("trace-success.wav");
        tokio::fs::write(&path, WAV).await.expect("write");
        let path_str = path.to_string_lossy().into_owned();
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            url: Some(format!("http://{address}/recording")),
            method: Some("POST".to_string()),
            file_field: Some("filecontent".to_string()),
            file_name: Some("{key}".to_string()),
            content_type: Some("application/octet-stream".to_string()),
            response_url_path: Some("download_url_https".to_string()),
            response_success: Some(crate::storage::SuccessRule {
                path: "status".to_string(),
                equals: json!("success"),
            }),
            ..Default::default()
        };
        let db = crate::models::create_db("sqlite::memory:", None)
            .await
            .expect("in-memory CDR database");
        let runtime = Arc::new(RecordingUploadRuntime::for_policy(Some(policy)));
        let (hook, _, _) =
            RecordingUploadHook::with_runtime_and_db(runtime, Some(db.clone()), Arc::new(rustpbx_crypto::IdentityCipher))
                .expect("hook with db");
        let gateway = Arc::new(parking_lot::RwLock::new(crate::rwi::RwiGateway::new()));
        let mut events = gateway.read().subscribe_events();
        let hook = hook.with_rwi_gateway(gateway);
        let now = chrono::Utc::now();
        let record = CallRecord {
            call_id: ROOT_ID.to_string(),
            session_id: Some(ROOT_ID.to_string()),
            start_time: now - chrono::Duration::seconds(8),
            answer_time: Some(now - chrono::Duration::seconds(7)),
            end_time: now,
            recorder: vec![CallRecordMedia {
                unique_id: Some(UUID.to_string()),
                track_id: "segment:agent:1".to_string(),
                path: path_str.clone(),
                size: WAV.len() as u64,
                extra: Some(HashMap::from([
                    ("segment_type".to_string(), json!("agent")),
                    ("agent_id".to_string(), json!("1001")),
                ])),
            }],
            details: CallDetails {
                direction: "inbound".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        let root_record = CallRecord {
            call_id: ROOT_ID.to_string(),
            session_id: Some(ROOT_ID.to_string()),
            start_time: record.start_time - chrono::Duration::seconds(8),
            end_time: record.start_time,
            ..Default::default()
        };
        let mut records = [root_record, record];
        crate::callrecord::database::persist_call_record_batch_with_cipher(
            &db,
            &mut records,
            &rustpbx_crypto::IdentityCipher,
        )
        .await
            .expect("persist root and returning-leg CDRs");
        assert_eq!(records[1].call_id, ROOT_ID);
        let stored_id = records[1].stored_call_id().to_owned();
        assert_ne!(stored_id, ROOT_ID);
        hook.on_record_completed(&mut records[1..])
            .await
            .expect("hook");

        assert_eq!(requests.load(Ordering::Relaxed), 1);
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let entry = events.recv().await.expect("recording event");
                if entry.event.event_type == "recording_metadata_available" {
                    break entry.event.payload;
                }
            }
        })
        .await
        .expect("recording upload must notify the business index");
        assert_eq!(event["session_id"], ROOT_ID);
        assert_eq!(event["call_id"], ROOT_ID);
        assert_eq!(event["metadata"]["unique_id"], UUID);
        assert_eq!(event["metadata"]["agent_id"], "1001");
        assert_eq!(event["metadata"]["download_url"], UPLOADED_URL);
        // The row was saved before this hook ran with the local path; the
        // successful upload must write the final URL back.
        let rows = CallRecordEntity::find()
            .filter(Column::SessionId.eq(ROOT_ID))
            .all(&db)
            .await
            .expect("query both CDRs by the original session ID");
        assert_eq!(rows.len(), 2);
        let root = rows
            .iter()
            .find(|row| row.call_id == ROOT_ID)
            .expect("root CDR");
        assert!(root.recording_url.is_none());
        let row = rows
            .iter()
            .find(|row| row.call_id == stored_id)
            .expect("returning-leg CDR");
        assert_eq!(
            row.recording_url.as_deref(),
            Some(UPLOADED_URL),
            "recording_url must be written back after a successful upload"
        );
        assert_eq!(row.recording_duration_secs, Some(8));
        let trace = stored_trace(&db, &stored_id).await;
        let entry = trace_entry(&trace, "recording.uploaded");
        // Successful uploads are neutral `recording` timeline entries, not
        // error-tagged ones.
        assert_eq!(entry["kind"], "recording");
        assert_eq!(entry["severity"], "info");
        assert_eq!(entry["detail"]["url"], UPLOADED_URL);
        assert_eq!(entry["detail"]["bytes"], WAV.len());
    }

    #[tokio::test]
    async fn s3_manager_appends_trace_to_cdr_row() {
        let dir = tempfile::tempdir().expect("tempdir");
        let recorder_root = dir.path().join("recorders");
        let dated_root = recorder_root.join("20260826");
        tokio::fs::create_dir_all(&dated_root).await.expect("mkdir");
        let missing = dated_root.join("missing.wav");
        let recording = dated_root.join("call.wav");
        tokio::fs::write(&recording, b"wav").await.expect("write");
        let object_root = dir.path().join("objects");
        let storage = Storage::new(&StorageConfig::Local {
            path: object_root.to_string_lossy().into_owned(),
        })
        .expect("local object storage");
        let policy = RecordingPolicy {
            path: Some(recorder_root.to_string_lossy().into_owned()),
            root: Some("recordings".into()),
            ..Default::default()
        };
        let db = trace_test_db("s3-manager-trace").await;
        let runtime = Arc::new(RecordingUploadRuntime::for_policy(Some(policy.clone())));
        runtime.seed_storage(&policy, storage);
        let mut manager = RecordingUploadManager {
            runtime,
            cipher: None,
            receiver: {
                let (sender, receiver) = tokio::sync::mpsc::channel(4);
                sender
                    .send(PendingRecordingUpload {
                        path: missing.clone(),
                        source_tag: "full".to_string(),
                        call_id: Some("s3-manager-trace".to_string()),
                        call_start_time: Some(chrono::Utc::now() - chrono::Duration::seconds(2)),
                        segment: None,
                    })
                    .await
                    .expect("queue missing");
                sender
                    .send(PendingRecordingUpload {
                        path: recording.clone(),
                        source_tag: "full".to_string(),
                        call_id: Some("s3-manager-trace".to_string()),
                        call_start_time: Some(chrono::Utc::now() - chrono::Duration::seconds(2)),
                        segment: None,
                    })
                    .await
                    .expect("queue recording");
                receiver
            },
            db: Some(db.clone()),
        };
        manager.serve().await;

        let trace = stored_trace(&db, "s3-manager-trace").await;
        let missing_entry = trace_entry(&trace, "recording.media_missing");
        assert_eq!(
            missing_entry["detail"]["path"],
            missing.to_string_lossy().as_ref()
        );
        let uploaded = trace_entry(&trace, "recording.uploaded");
        // Successes are neutral `recording` entries — not error-tagged.
        assert_eq!(uploaded["kind"], "recording");
        assert_eq!(uploaded["severity"], "info");
        assert_eq!(uploaded["detail"]["key"], "recordings/20260826/call.wav");
        assert!(uploaded["detail"]["url"].as_str().is_some());
    }

    #[tokio::test]
    async fn s3_enqueue_records_queued_trace_event() {
        // The queued event is the evidence chain between "recording stopped"
        // and "recording uploaded": when the process dies / restarts before
        // the background manager runs, the CDR still shows `recording.queued`
        // with no matching `recording.uploaded`.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("queued.wav");
        tokio::fs::write(&path, b"wav").await.expect("write");
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::S3),
            path: Some(dir.path().to_string_lossy().into_owned()),
            root: Some("recordings".into()),
            ..Default::default()
        };
        let db = trace_test_db("s3-queued-trace").await;
        let runtime = Arc::new(RecordingUploadRuntime::for_policy(Some(policy.clone())));
        let object_root = dir.path().join("objects");
        let storage = Storage::new(&StorageConfig::Local {
            path: object_root.to_string_lossy().into_owned(),
        })
        .expect("local object storage");
        runtime.seed_storage(&policy, storage);
        // Binding the manager (instead of `_`) keeps the upload channel
        // receiver alive, so `try_send` succeeds — while never serving it
        // means the upload itself never runs, which is exactly the scenario
        // this event covers (queued but never uploaded).
        let (hook, _manager, _) = RecordingUploadHook::with_runtime_and_db(
            runtime,
            Some(db.clone()),
            Arc::new(rustpbx_crypto::IdentityCipher),
        )
        .expect("hook with db");
        let now = chrono::Utc::now();
        let mut record = CallRecord {
            call_id: "s3-queued-trace".to_string(),
            start_time: now - chrono::Duration::seconds(3),
            end_time: now,
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".to_string(),
                path: path.to_string_lossy().into_owned(),
                size: 3,
                extra: None,
            }],
            details: CallDetails::default(),
            ..Default::default()
        };
        // The manager is alive but never served: the upload never runs.
        let trace = {
            hook.on_record_completed(std::slice::from_mut(&mut record))
                .await
                .expect("hook");
            stored_trace(&db, "s3-queued-trace").await
        };
        let queued = trace_entry(&trace, "recording.queued");
        assert_eq!(queued["kind"], "recording");
        assert_eq!(queued["severity"], "info");
        assert_eq!(queued["detail"]["bucket"], "");
        assert!(queued["detail"]["key"].as_str().is_some());
        // ts is the ms offset from the call start.
        assert!(queued["ts"].as_i64().is_some_and(|ts| ts >= 3_000));
        // No uploaded event: the manager never ran.
        assert!(
            trace.iter().all(|entry| entry["code"] != "recording.uploaded"),
            "no uploaded event expected without a running manager: {trace:?}"
        );
    }

    async fn retry_fixture() -> (
        tempfile::TempDir,
        sea_orm::DatabaseConnection,
        RecordingPolicy,
        CallRecord,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retry-episode.wav");
        tokio::fs::write(&path, b"wav").await.unwrap();
        let db = crate::callrecord::tests::in_memory_db().await;
        crate::callrecord::create_call_record_table(&db, "rustpbx_call_records")
            .await
            .unwrap();
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            path: Some(dir.path().display().to_string()),
            url: Some("http://127.0.0.1:1/recording".into()),
            ..Default::default()
        };
        let now = chrono::Utc::now();
        let record = CallRecord {
            call_id: "retry-root".into(),
            session_id: Some("retry-root".into()),
            start_time: now - chrono::Duration::seconds(5),
            answer_time: Some(now - chrono::Duration::seconds(4)),
            end_time: now,
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".into(),
                path: path.display().to_string(),
                size: 3,
                extra: None,
            }],
            ..Default::default()
        };
        (dir, db, policy, record)
    }

    #[tokio::test]
    async fn recovery_mixed_segments_preserves_the_successful_url() {
        use crate::callrecord::{DatabaseSaveFailed, database::insert_call_record_if_absent};
        use axum::{Router, routing::post};
        let (dir, db, mut policy, mut record) = retry_fixture().await;
        let path = dir.path().join("retry-episode.wav");
        let marker = crate::callrecord::upload_failed_marker_path(&path);
        let second = dir.path().join("second.wav");
        tokio::fs::write(&second, b"wav").await.unwrap();
        let mut media = record.recorder[0].clone();
        media.path = second.display().to_string();
        media.track_id = "segment:agent:2".into();
        record.recorder.push(media);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/recording", listener.local_addr().unwrap());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().route(
            "/recording",
            post(move || {
                let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if n == 0 {
                        axum::http::StatusCode::BAD_REQUEST
                    } else {
                        axum::http::StatusCode::OK
                    }
                }
            }),
        );
        let retry_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let retries = retry_calls.clone();
        let app = app.route(
            "/retry",
            post(move || {
                let attempt = retries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        axum::http::StatusCode::BAD_REQUEST
                    } else {
                        axum::http::StatusCode::OK
                    }
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        policy.url = Some(url.clone());
        let (hook, _, _) = RecordingUploadHook::new(policy.clone()).unwrap();
        record.extensions.insert(DatabaseSaveFailed);
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .unwrap();
        assert!(marker.exists() && path.exists());
        assert_eq!(record.details.recording_url.as_deref(), Some(url.as_str()));
        insert_call_record_if_absent(&db, &record, &rustpbx_crypto::IdentityCipher)
            .await
            .unwrap();
        policy.url = Some(url.replace("/recording", "/retry"));
        let worker = RecordingRetryWorker::with_runtime(Arc::new(
            RecordingUploadRuntime::for_policy(Some(policy)),
        ))
        .with_db(db.clone());
        for attempt in 0..3 {
            worker
                .scan_once(worker.runtime.resolve_targets().unwrap())
                .await
                .unwrap();
            if attempt == 0 {
                let retained: UploadFailedMarker =
                    serde_json::from_slice(&tokio::fs::read(&marker).await.unwrap()).unwrap();
                assert!(path.exists() && !retained.pending_rows.is_empty());
                assert_eq!(
                    retained.segment.unwrap().start_time.to_rfc3339(),
                    record.start_time.to_rfc3339()
                );
            }
        }
        assert_eq!(retry_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            !marker.exists() && !path.exists(),
            "first segment stranded after replay"
        );
        let row = stored_row(&db, "retry-root").await;
        assert_eq!(row.recording_url.as_deref(), Some(url.as_str()));
        let metadata = row.metadata.unwrap();
        let segments = metadata["recording_segments"].as_array().unwrap();
        assert_eq!(segments.len(), 2);
        for (file, expected) in [(&path, url.replace("/recording", "/retry")), (&second, url)] {
            assert!(
                segments
                    .iter()
                    .any(|seg| seg["path"] == file.to_string_lossy().as_ref()
                        && seg["upload_url"] == expected)
            );
        }
    }

    #[tokio::test]
    async fn recovery_shutdown_during_http_leaves_a_retryable_upload() {
        use axum::{Router, routing::post};
        let (dir, db, mut policy, record) = retry_fixture().await;
        let path = dir.path().join("retry-episode.wav");
        let marker = crate::callrecord::upload_failed_marker_path(&path);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        policy.url = Some(format!(
            "http://{}/recording",
            listener.local_addr().unwrap()
        ));
        let entered = Arc::new(tokio::sync::Notify::new());
        let signal = entered.clone();
        let app = Router::new().route(
            "/recording",
            post(move || {
                signal.notify_one();
                std::future::pending::<axum::http::StatusCode>()
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (hook, _, _) = RecordingUploadHook::new(policy.clone()).unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let mut manager = crate::callrecord::CallRecordManagerBuilder::new()
            .with_main_db(db.clone())
            .with_cancel_token(token.clone())
            .with_hook(Box::new(hook))
            .build()
            .await
            .unwrap();
        manager.sender.send(record).await.unwrap();
        let h = tokio::spawn(async move { manager.serve().await });
        tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified())
            .await
            .unwrap();
        // A truncated marker must not suppress recovery of the interrupted file.
        tokio::fs::write(&marker, b"{").await.unwrap();
        token.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(8), h)
            .await
            .unwrap()
            .unwrap();
        assert!(path.exists());
        assert!(stored_row(&db, "retry-root").await.recording_url.is_some());
        assert!(
            serde_json::from_slice::<UploadFailedMarker>(&tokio::fs::read(&marker).await.unwrap())
                .is_ok(),
            "HTTP cancelled after DB commit without a usable retry marker"
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/recording", listener.local_addr().unwrap());
        policy.url = Some(url.clone());
        let app = Router::new().route("/recording", post(|| async { axum::http::StatusCode::OK }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let worker = RecordingRetryWorker::with_runtime(Arc::new(
            RecordingUploadRuntime::for_policy(Some(policy)),
        ))
        .with_db(db.clone());
        worker
            .scan_once(worker.runtime.resolve_targets().unwrap())
            .await
            .unwrap();
        assert!(!path.exists() && !marker.exists());
        assert_eq!(
            stored_row(&db, "retry-root").await.recording_url.as_deref(),
            Some(url.as_str())
        );
    }

    #[tokio::test]
    async fn retry_waits_for_replayed_episode_before_removing_recording() {
        use crate::callrecord::{DatabaseSaveFailed, database::insert_call_record_if_absent};
        use axum::{Router, routing::post};
        let (dir, db, mut policy, mut record) = retry_fixture().await;
        let path = dir.path().join("retry-episode.wav");
        let marker = crate::callrecord::upload_failed_marker_path(&path);
        let (hook, _, _) = RecordingUploadHook::new(policy.clone()).unwrap();
        let mut earlier = record.clone();
        earlier.start_time -= chrono::Duration::hours(1);
        earlier.end_time -= chrono::Duration::hours(1);
        earlier.details.recording_url = Some("old.wav".into());
        insert_call_record_if_absent(&db, &earlier, &rustpbx_crypto::IdentityCipher)
            .await
            .unwrap();
        record.extensions.insert(DatabaseSaveFailed);
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .unwrap();
        assert!(marker.exists());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/recording", listener.local_addr().unwrap());
        let app = Router::new().route("/recording", post(|| async { axum::http::StatusCode::OK }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        policy.url = Some(url.clone());
        let worker = RecordingRetryWorker::with_runtime(Arc::new(
            RecordingUploadRuntime::for_policy(Some(policy)),
        ))
        .with_db(db.clone());
        worker
            .scan_once(worker.runtime.resolve_targets().unwrap())
            .await
            .unwrap();
        assert!(
            marker.exists() && path.exists(),
            "must retain the only association before replay"
        );
        insert_call_record_if_absent(&db, &record, &rustpbx_crypto::IdentityCipher)
            .await
            .unwrap();
        worker
            .scan_once(worker.runtime.resolve_targets().unwrap())
            .await
            .unwrap();
        assert!(!marker.exists() && !path.exists());
        assert_eq!(
            stored_row(&db, "retry-root").await.recording_url.as_deref(),
            Some("old.wav")
        );
        assert!(
            CallRecordEntity::find()
                .filter(Column::RecordingUrl.eq(url))
                .one(&db)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn retry_success_appends_trace_and_writes_back_recording_url() {
        use axum::{Router, body::Bytes, routing::post};

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("retry-trace.wav");
        tokio::fs::write(&path, b"wav-bytes").await.expect("write");
        let marker = crate::callrecord::upload_failed_marker_path(&path);
        let body = serde_json::json!({
            "time": chrono::Utc::now().to_rfc3339(),
            "address": "http://placeholder",
            "duration_ms": 1,
            "error": "previous failure",
            "attempts": 1,
            "call_id": "retry-trace-call",
        });
        tokio::fs::write(&marker, serde_json::to_vec_pretty(&body).unwrap())
            .await
            .expect("write marker");

        let app = Router::new().route(
            "/recording",
            post(|_body: Bytes| async { axum::http::StatusCode::OK }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let db = trace_test_db("retry-trace-call").await;
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            path: Some(dir.path().to_string_lossy().into_owned()),
            url: Some(format!("http://{addr}/recording")),
            retry_interval_secs: Some(60),
            ..Default::default()
        };
        let worker = RecordingRetryWorker::with_runtime(Arc::new(
            RecordingUploadRuntime::for_policy(Some(policy)),
        ))
        .with_db(db.clone());
        worker
            .scan_once(worker.runtime.resolve_targets().ok().flatten())
            .await
            .expect("scan");

        assert!(!marker.exists(), "marker cleared after retry success");
        let row = stored_row(&db, "retry-trace-call").await;
        assert_eq!(
            row.recording_url.as_deref(),
            Some(format!("http://{addr}/recording").as_str()),
            "retry success must write the final URL back"
        );
        let trace = stored_trace(&db, "retry-trace-call").await;
        let entry = trace_entry(&trace, "recording.retry_succeeded");
        assert_eq!(entry["detail"]["attempts"], 2);
        assert_eq!(entry["detail"]["url"], format!("http://{addr}/recording"));
    }

    /// The queued (S3) upload path: a failed queue upload writes its marker
    /// with the call id and the segment's notification snapshot, and the
    /// retry worker re-emits the ready notification once the upload lands —
    /// the same contract the HTTP path has. Storage is a local directory
    /// standing in for the bucket: a read-only one fails every upload, a
    /// fresh one accepts them.
    #[tokio::test]
    async fn queued_upload_failure_keeps_the_segment_and_the_retry_re_emits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let recorder_root = dir.path().join("recordings");
        tokio::fs::create_dir_all(&recorder_root)
            .await
            .expect("create recorder root");
        let recording = recorder_root.join("call.wav");
        tokio::fs::write(&recording, b"wav")
            .await
            .expect("write recording");
        // A read-only object root: the storage builds fine, every write fails.
        let blocked = dir.path().join("blocked");
        std::fs::create_dir_all(&blocked).expect("blocked root");
        let mut permissions = std::fs::metadata(&blocked).unwrap().permissions();
        assert!(!cfg!(windows));
        permissions.set_readonly(true);
        std::fs::set_permissions(&blocked, permissions).expect("read-only root");
        let policy = RecordingPolicy {
            recording_type: Some(RecordingType::S3),
            path: Some(recorder_root.to_string_lossy().into_owned()),
            root: Some("recordings".into()),
            bucket: Some("recordings".into()),
            ..Default::default()
        };
        let runtime = Arc::new(RecordingUploadRuntime::for_policy(Some(policy.clone())));
        runtime.seed_storage(
            &policy,
            Storage::new(&StorageConfig::Local {
                path: blocked.to_string_lossy().into_owned(),
            })
            .expect("blocked storage"),
        );
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let mut manager = RecordingUploadManager {
            runtime: runtime.clone(),
            receiver,
            db: None,
            cipher: None,
        };
        let uploader = crate::utils::spawn(async move { manager.serve().await });
        let now = chrono::Utc::now();
        sender
            .send(PendingRecordingUpload {
                path: recording.clone(),
                source_tag: "agent".to_string(),
                call_id: Some("s3-retry-call".to_string()),
                call_start_time: Some(now),
                segment: Some(crate::callrecord::SegmentReadySnapshot {
                    call_id: "s3-retry-call".to_string(),
                    session_id: Some("s3-retry-call".to_string()),
                    caller: "sip:1001@pbx.test".to_string(),
                    callee: "sip:customer@trunk.test".to_string(),
                    direction: "outbound".to_string(),
                    start_time: now,
                    end_time: now,
                    metadata: Some(HashMap::from([(
                        "agent_id".to_string(),
                        json!("1001"),
                    )])),
                    media: CallRecordMedia {
                        unique_id: Some("uid-s3".to_string()),
                        track_id: "segment:agent:1".to_string(),
                        path: "call.wav".to_string(),
                        size: 3,
                        extra: Some(HashMap::from([(
                            "segment_type".to_string(),
                            json!("agent"),
                        )])),
                    },
                }),
            })
            .await
            .expect("queue recording");
        drop(sender);
        uploader.await.expect("uploader task");

        let marker = crate::callrecord::upload_failed_marker_path(&recording);
        let body: serde_json::Value = serde_json::from_slice(
            &tokio::fs::read(&marker)
                .await
                .expect("failure marker written"),
        )
        .expect("marker json");
        assert_eq!(body["call_id"], "s3-retry-call", "the queued path keeps the call id");
        assert_eq!(body["segment"]["call_id"], "s3-retry-call");
        assert_eq!(body["segment"]["media"]["uniqueId"], "uid-s3");
        assert!(recording.exists(), "the failed upload keeps the local file");

        // A working bucket + the retry worker with a gateway: one notification.
        runtime.seed_storage(
            &policy,
            Storage::new(&StorageConfig::Local {
                path: dir.path().join("objects").to_string_lossy().into_owned(),
            })
            .expect("working storage"),
        );
        let gateway = Arc::new(parking_lot::RwLock::new(crate::rwi::RwiGateway::new()));
        let mut event_rx = gateway.read().subscribe_events();
        let worker = RecordingRetryWorker::with_runtime(runtime.clone())
            .with_rwi_gateway(gateway.clone());
        worker
            .scan_once(worker.runtime.resolve_targets().ok().flatten())
            .await
            .expect("scan");
        assert!(!marker.exists(), "marker cleared after retry success");

        let mut seen = 0;
        let deadline = std::time::Duration::from_millis(500);
        let start = std::time::Instant::now();
        loop {
            match tokio::time::timeout(deadline.saturating_sub(start.elapsed()), event_rx.recv())
                .await
            {
                Ok(Ok(entry)) => {
                    if entry.call_id != "s3-retry-call"
                        || entry.event.event_type != "recording_metadata_available"
                    {
                        continue;
                    }
                    seen += 1;
                    assert_eq!(entry.event.payload["metadata"]["unique_id"], "uid-s3");
                    assert_eq!(entry.event.payload["metadata"]["source"], "agent");
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                    panic!("event tap lagged by {n} messages");
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_timeout) => break,
            }
        }
        assert_eq!(
            seen, 1,
            "a retried queued upload must re-emit exactly one ready notification"
        );
    }

    /// 2026-12-24 review: five uploads failed first and succeeded on retry;
    /// the files existed in storage but never reached the recording index —
    /// the initial attempt only notifies on success and the retry success
    /// branch did not re-emit. The marker keeps the segment's notification
    /// snapshot; a successful retry re-emits it with the final URL.
    #[tokio::test]
    async fn retry_success_re_emits_the_segment_ready_notification() {
        use axum::{Router, body::Bytes, routing::post};

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("retry-notify.wav");
        tokio::fs::write(&path, b"wav-bytes").await.expect("write");
        let marker = crate::callrecord::upload_failed_marker_path(&path);
        let now = chrono::Utc::now().to_rfc3339();
        let body = serde_json::json!({
            "time": now,
            "address": "http://placeholder",
            "duration_ms": 1,
            "error": "previous failure",
            "attempts": 1,
            "call_id": "retry-notify-call",
            "segment": {
                "call_id": "retry-notify-call",
                "session_id": "retry-notify-call",
                "caller": "sip:1001@pbx.test",
                "callee": "sip:customer@trunk.test",
                "direction": "outbound",
                "start_time": now,
                "end_time": now,
                "metadata": {"agent_id": "1001"},
                "media": {
                    "uniqueId": "uid-retry",
                    "trackId": "segment:agent:1",
                    "path": "retry-notify.wav",
                    "size": 9,
                    "extra": {"segment_type": "agent"}
                }
            }
        });
        tokio::fs::write(&marker, serde_json::to_vec_pretty(&body).unwrap())
            .await
            .expect("write marker");

        let app = Router::new().route(
            "/recording",
            post(|_body: Bytes| async { axum::http::StatusCode::OK }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let gateway = Arc::new(parking_lot::RwLock::new(crate::rwi::RwiGateway::new()));
        let mut event_rx = gateway.read().subscribe_events();
        let db = trace_test_db("retry-notify-call").await;
        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            path: Some(dir.path().to_string_lossy().into_owned()),
            url: Some(format!("http://{addr}/recording")),
            retry_interval_secs: Some(60),
            ..Default::default()
        };
        let worker = RecordingRetryWorker::with_runtime(Arc::new(
            RecordingUploadRuntime::for_policy(Some(policy)),
        ))
        .with_db(db.clone())
        .with_rwi_gateway(gateway.clone());
        worker
            .scan_once(worker.runtime.resolve_targets().ok().flatten())
            .await
            .expect("scan");
        assert!(!marker.exists(), "marker cleared after retry success");

        let mut seen = 0u32;
        let deadline = std::time::Duration::from_millis(500);
        let start = std::time::Instant::now();
        loop {
            match tokio::time::timeout(deadline.saturating_sub(start.elapsed()), event_rx.recv())
                .await
            {
                Ok(Ok(entry)) => {
                    if entry.call_id != "retry-notify-call"
                        || entry.event.event_type != "recording_metadata_available"
                    {
                        continue;
                    }
                    seen += 1;
                    let metadata = &entry.event.payload["metadata"];
                    assert_eq!(metadata["unique_id"], "uid-retry");
                    assert_eq!(metadata["filename"], "retry-notify.wav");
                    assert_eq!(metadata["source"], "agent");
                    assert_eq!(metadata["agent_id"], "1001", "call-level extras ride along");
                    assert!(
                        entry.event.payload.to_string().contains(&format!("http://{addr}/recording")),
                        "the notification must carry the final URL: {}",
                        entry.event.payload
                    );
                    assert_eq!(metadata["full"], false, "one notification per segment");
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                    panic!("event tap lagged by {n} messages");
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_timeout) => break,
            }
        }
        assert_eq!(
            seen, 1,
            "a successful retry must re-emit exactly one ready notification"
        );
    }

    #[tokio::test]
    async fn enrich_storage_failure_appends_trace_before_save() {
        // Valid policy at startup (with_runtime validates), then a hot-reload
        // to a broken S3 config (partial credentials) — the exact production
        // path where `resolve_targets` starts failing.
        let runtime = Arc::new(RecordingUploadRuntime::for_policy(Some(RecordingPolicy {
            recording_type: Some(RecordingType::Local),
            ..Default::default()
        })));
        let (hook, _, _) = RecordingUploadHook::with_runtime(runtime.clone()).expect("hook");
        runtime.slot.store(Arc::new(Some(RecordingPolicy {
            recording_type: Some(RecordingType::S3),
            bucket: Some("bucket".into()),
            access_key: Some("ak".into()),
            secret_key: None,
            ..Default::default()
        })));

        let mut record = CallRecord {
            call_id: "enrich-fail".into(),
            start_time: chrono::Utc::now(),
            end_time: chrono::Utc::now(),
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".into(),
                path: "/recorders/enrich-fail.wav".into(),
                size: 3,
                extra: None,
            }],
            details: CallDetails::default(),
            ..Default::default()
        };
        let result = hook
            .on_record_enrich(std::slice::from_mut(&mut record))
            .await;
        assert!(result.is_err(), "storage build failure must propagate");

        // Enrich runs BEFORE the saver persists the row, so the in-memory
        // trace is what reaches the CDR for every saver type.
        let metadata = record.details.metadata.expect("metadata written");
        let trace = metadata
            .get("trace")
            .and_then(|value| value.as_array())
            .expect("trace array");
        let entry = trace_entry(trace, "recording.storage_unavailable");
        assert!(
            entry["detail"]["error"]
                .as_str()
                .is_some_and(|e| e.contains("access_key and secret_key")),
            "detail must carry the storage build error: {entry}"
        );
    }

    #[tokio::test]
    async fn enrich_policy_missing_records_local_file_reason() {
        let runtime = Arc::new(RecordingUploadRuntime::for_policy(None));
        let (hook, _, _) = RecordingUploadHook::with_runtime(runtime).expect("hook");
        let mut record = CallRecord {
            call_id: "policy-missing".into(),
            start_time: chrono::Utc::now(),
            end_time: chrono::Utc::now(),
            recorder: vec![CallRecordMedia {
                unique_id: None,
                track_id: "mixed".into(),
                path: "/recorders/pm.wav".into(),
                size: 3,
                extra: None,
            }],
            details: CallDetails::default(),
            ..Default::default()
        };
        hook.on_record_enrich(std::slice::from_mut(&mut record))
            .await
            .expect("enrich");
        let metadata = record.details.metadata.expect("metadata written");
        let trace = metadata
            .get("trace")
            .and_then(|value| value.as_array())
            .expect("trace array");
        let entry = trace_entry(trace, "recording.policy_missing");
        assert_eq!(entry["severity"], "warn");
    }

    /// Shared fixture: a recording + exhausted marker (attempts == max) and
    /// an HTTP endpoint counting uploads. `marker_age_secs` backdates the
    /// marker FILE mtime (the revival quiet-window clock); the marker's
    /// `time` field stays fresh so the SLA branch is silent.
    async fn revival_fixture(
        dir: &tempfile::TempDir,
        revival_secs: u64,
    ) -> (RecordingRetryWorker, Arc<std::sync::atomic::AtomicUsize>, std::path::PathBuf) {
        use axum::{Router, body::Bytes, routing::post};
        use std::net::SocketAddr;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let path = dir.path().join("revive.wav");
        tokio::fs::write(&path, b"wav-bytes").await.expect("write recording");
        let marker = crate::callrecord::upload_failed_marker_path(&path);
        let body = serde_json::json!({
            "time": chrono::Utc::now().to_rfc3339(),
            "address": "http://placeholder",
            "duration_ms": 1,
            "error": "previous failure",
            "attempts": 5,
            "call_id": "revive-call",
        });
        tokio::fs::write(&marker, serde_json::to_vec_pretty(&body).unwrap())
            .await
            .expect("write marker");

        let hits = Arc::new(AtomicUsize::new(0));
        let hit_flag = hits.clone();
        let app = Router::new().route(
            "/recording",
            post(move |_body: Bytes| {
                let hit_flag = hit_flag.clone();
                async move {
                    hit_flag.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::OK
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr: SocketAddr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let policy = RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(RecordingType::Http),
            path: Some(dir.path().to_string_lossy().into_owned()),
            url: Some(format!("http://{addr}/recording")),
            retry_interval_secs: Some(60),
            retry_max_attempts: Some(5),
            retry_revival_after_secs: Some(revival_secs),
            upload_sla_secs: Some(600),
            // Keep the source across scans: with the default (delete on
            // upload success) the first successful retry removes the wav
            // and the next scan would treat the marker as an orphan.
            keep_local_days: Some(1),
            ..Default::default()
        };
        let worker = RecordingRetryWorker::with_runtime(Arc::new(
            RecordingUploadRuntime::for_policy(Some(policy)),
        ));
        (worker, hits, marker)
    }

    fn backdate_marker_mtime(marker: &Path, age_secs: u64) {
        std::fs::File::options()
            .write(true)
            .open(marker)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs),
            ))
            .unwrap();
    }

    /// An exhausted marker inside the quiet window is still skipped —
    /// revival must not collapse the cool-down into per-tick retries.
    #[tokio::test]
    async fn exhausted_marker_inside_the_quiet_window_is_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (worker, hits, marker) = revival_fixture(&dir, 21_600).await;

        worker
            .scan_once(worker.runtime.resolve_targets().ok().flatten())
            .await
            .expect("scan");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0, "budget exhausted and marker fresh: no retry");
        assert!(marker.exists(), "marker kept");
    }

    /// After the quiet window the budget revives: the retry fires, and a
    /// successful upload clears the marker — the stranded recording
    /// recovers without operator intervention.
    #[tokio::test]
    async fn exhausted_marker_is_revived_after_the_quiet_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (worker, hits, marker) = revival_fixture(&dir, 21_600).await;
        backdate_marker_mtime(&marker, 7 * 3600);

        worker
            .scan_once(worker.runtime.resolve_targets().ok().flatten())
            .await
            .expect("scan");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1, "revived retry fired");
        assert!(!marker.exists(), "successful retry clears the marker");
    }

    /// Revival only reopens the budget after the quiet window: a marker
    /// rewritten by a failed retry (fresh mtime, attempts beyond max) is
    /// not retried again until the window elapses.
    #[tokio::test]
    async fn revived_budget_still_respects_the_next_quiet_window() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().expect("tempdir");
        let (worker, hits, marker) = revival_fixture(&dir, 21_600).await;
        backdate_marker_mtime(&marker, 7 * 3600);

        worker
            .scan_once(worker.runtime.resolve_targets().ok().flatten())
            .await
            .expect("scan");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Simulate another failure after revival: attempts beyond max, but
        // the marker was just rewritten (fresh mtime).
        let body = serde_json::json!({
            "time": chrono::Utc::now().to_rfc3339(),
            "address": "http://placeholder",
            "duration_ms": 1,
            "error": "failed again after revival",
            "attempts": 6,
            "call_id": "revive-call",
        });
        tokio::fs::write(&marker, serde_json::to_vec_pretty(&body).unwrap())
            .await
            .expect("rewrite marker");

        worker
            .scan_once(worker.runtime.resolve_targets().ok().flatten())
            .await
            .expect("scan");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "fresh marker mtime inside the quiet window: no second retry"
        );

        backdate_marker_mtime(&marker, 7 * 3600);
        worker
            .scan_once(worker.runtime.resolve_targets().ok().flatten())
            .await
            .expect("scan");
        assert_eq!(hits.load(Ordering::SeqCst), 2, "next window revives again");
        assert!(!marker.exists());
    }

    /// `retry_revival_after_secs = 0` disables revival entirely: an
    /// exhausted marker is never retried, however old it is.
    #[tokio::test]
    async fn revival_disabled_never_retries_an_exhausted_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (worker, hits, marker) = revival_fixture(&dir, 0).await;
        backdate_marker_mtime(&marker, 30 * 3600);

        worker
            .scan_once(worker.runtime.resolve_targets().ok().flatten())
            .await
            .expect("scan");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0, "revival off: no retry");
        assert!(marker.exists());
    }
}
