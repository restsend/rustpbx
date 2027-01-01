//! Shared helpers for call-recording artifacts: segment naming, local
//! archival layout, upload-failure markers, and signaling JSONL paths.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::utils::sanitize_id;

/// How local recordings are archived under `[recording].path`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RecordingSubdir {
    #[default]
    Daily,
    Hourly,
}

impl RecordingSubdir {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("hourly") => Self::Hourly,
            _ => Self::Daily,
        }
    }

    /// Directory relative to the recording root for `at`.
    pub fn relative_dir(&self, at: DateTime<Utc>) -> String {
        match self {
            Self::Daily => at.format("%Y%m%d").to_string(),
            Self::Hourly => at.format("%Y%m%d/%H").to_string(),
        }
    }
}

/// Canonical recording-source classification. Derived from the free-form
/// `segment_type` tag: known values map to their source, anything else —
/// including RWI/API custom tags — classifies as [`RecordingSource::External`].
/// Drives the lifecycle-ownership invariants (e.g. app-scoped IVR segments
/// are closed when the session hands off to a successor app) and the
/// `source` field of `recording_metadata_available`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RecordingSource {
    /// Global policy full-call recording (`[recording] auto_start`); owned by
    /// the session for the whole call.
    Full,
    /// IVR smart-node segment (`record start`); lifecycle bound to the IVR
    /// app — closed when the app hands off or exits.
    Ivr,
    /// Agent-side segment started when an agent answers; bound to the agent
    /// leg.
    Agent,
    /// Consulted-agent segment on an attended-transfer consult leg; bound to
    /// the consult session.
    Consult,
    /// Pre-answer ringback segment on outbound calls; discarded when the call
    /// is answered, kept when it is not.
    Ringing,
    /// Voicemail message capture (self-terminating: the app waits for the
    /// recording to finish).
    Voicemail,
    /// Anything else: custom `segment_type` values, generic `"segment"`
    /// captures, CSAT surveys, and other app-owned recordings.
    #[default]
    External,
}

impl RecordingSource {
    /// Wire/storage label (`source` in events and CDR extras).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Ivr => "ivr",
            Self::Agent => "agent",
            Self::Consult => "consult",
            Self::Ringing => "ringing",
            Self::Voicemail => "voicemail",
            Self::External => "external",
        }
    }

    /// Classify a free-form `segment_type` tag.
    pub fn classify(segment_type: &str) -> Self {
        match segment_type.trim().to_ascii_lowercase().as_str() {
            "full" => Self::Full,
            "ivr" => Self::Ivr,
            "agent" => Self::Agent,
            "consult" => Self::Consult,
            "ringing" => Self::Ringing,
            "voicemail" => Self::Voicemail,
            _ => Self::External,
        }
    }
}

/// One completed recording segment (full-call or mid-call slice).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingSegment {
    pub path: String,
    pub size: u64,
    pub segment_type: String,
    pub segment_id: String,
    /// 1-based sequence of the recording within the logical call, mirrored
    /// into auto-generated file names (`{session}_{seq}_{label}.wav`).
    #[serde(default)]
    pub seq: u32,
    /// File-name label resolved at start time (ivr name / agent id); falls
    /// back to `segment_type` when nothing more specific is known.
    #[serde(default)]
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    pub duration_secs: f64,
    /// Recording-level unique identifier (UUID v4) generated when the segment
    /// started. Shared by `record_started` / `record_stopped` /
    /// `recording_metadata_available` so consumers can reconcile the same
    /// artifact across real-time and CDR-pipeline events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unique_id: Option<String>,
    /// Session context captured when this segment started. Later call stages
    /// must not change the attribution of an already completed recording.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub metadata: std::collections::HashMap<String, String>,
}

/// In-flight recording bookkeeping owned by `SipSession`.
#[derive(Debug, Clone)]
pub struct ActiveRecording {
    pub path: String,
    pub segment_type: String,
    /// Canonical source classification of [`Self::segment_type`] — the
    /// lifecycle-ownership key (e.g. app-scoped closing checks for
    /// [`RecordingSource::Ivr`]).
    pub source: RecordingSource,
    pub segment_id: String,
    /// Sequence and file-name label resolved when the segment started.
    pub seq: u32,
    pub label: String,
    pub started_at: DateTime<Utc>,
    /// Recording-level unique identifier generated at start time; flows into
    /// the completed [`RecordingSegment`] and every RWI recording event.
    pub unique_id: String,
    /// When true, `RecordingComplete` is delivered to the running CallApp
    /// (voicemail / IVR `torecord`). Mid-call `record_start` segments set
    /// this to false so a later `record_stop` does not hijack the IVR flow.
    pub notify_app: bool,
    /// When true, stopping this segment deletes its file and suppresses all
    /// recording events / CDR registration. Used by the outbound
    /// pre-answer ringback segment: kept only when the call is NOT answered.
    pub discard: bool,
    pub metadata: std::collections::HashMap<String, String>,
}

/// Build `{session_id}_{YYYYMMDDHHMMSS}_{type}_{id}.wav` under `root`.
pub fn segment_wav_path(
    root: &str,
    session_id: &str,
    segment_type: &str,
    segment_id: &str,
    at: DateTime<Utc>,
) -> PathBuf {
    let safe_session = sanitize_id(session_id);
    let safe_type = sanitize_component(segment_type, "seg");
    let safe_id = sanitize_component(segment_id, "id");
    let name = format!(
        "{}_{}_{}_{}.wav",
        safe_session,
        at.format("%Y%m%d%H%M%S"),
        safe_type,
        safe_id
    );
    PathBuf::from(root).join(name)
}

/// Build `{session_id}_{seq:02}_{label}.wav` under `root`, bumping `seq`
/// while the candidate file already exists (segments started in different
/// sessions of the same logical call — e.g. before/after a transfer — share
/// the root session id, so per-session counters can collide). Returns the
/// resolved seq together with the path.
pub fn segmented_wav_path(root: &str, session_id: &str, seq: u32, label: &str) -> (u32, PathBuf) {
    let safe_session = sanitize_id(session_id);
    let safe_label = sanitize_component(label.trim(), "segment");
    let mut seq = seq.max(1);
    loop {
        let path =
            PathBuf::from(root).join(format!("{}_{:02}_{}.wav", safe_session, seq, safe_label));
        if seq == u32::MAX || !path.exists() {
            return (seq, path);
        }
        seq = seq.saturating_add(1);
    }
}

/// Signaling sidecar path for a call: `{root}/{session_id}_{call_id}.jsonl`
/// when session ≠ call, else `{root}/{session_id}.jsonl`.
pub fn signaling_jsonl_path(root: &str, session_id: &str, call_id: &str) -> PathBuf {
    let safe_session = sanitize_id(session_id);
    let safe_call = sanitize_id(call_id);
    let name = if safe_session == safe_call || safe_call.is_empty() {
        format!("{}.jsonl", safe_session)
    } else {
        format!("{}_{}.jsonl", safe_session, safe_call)
    };
    PathBuf::from(root).join(name)
}

/// Archive destination for `type=local`: `{root}/{daily|hourly}/{filename}`.
pub fn local_archive_path(
    root: &str,
    source: &Path,
    subdir: RecordingSubdir,
    at: DateTime<Utc>,
) -> PathBuf {
    let file_name = source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "recording.wav".to_string());
    PathBuf::from(root)
        .join(subdir.relative_dir(at))
        .join(file_name)
}

/// True when `path` sits directly inside `root` (ignoring `./` prefixes),
/// i.e. it is a pipeline-generated artifact name like `{root}/{file}.wav`.
/// Operator-supplied custom paths (e.g. an RWI `record` option pointing
/// outside the root) are never archived, so both the renamer and the
/// event-address prediction must agree on this predicate.
pub fn is_direct_child_of_root(root: &str, path: &Path) -> bool {
    let normalize = |p: &Path| -> Vec<String> {
        p.components()
            .filter(|c| !matches!(c, std::path::Component::CurDir))
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    match path.parent() {
        Some(parent) => normalize(parent) == normalize(Path::new(root)),
        None => false,
    }
}

/// Final on-disk location the recorder pipeline archives `path` into:
/// `{root}/{YYYYMMDD}[/{HH}]/{filename}` for pipeline-generated artifacts
/// (direct children of the recording root), or `path` unchanged for
/// operator-supplied custom locations. Call-site invariant: `at` must be the
/// call's start time — the renamer (`archive_local_artifacts`) derives the
/// date directory from `record.start_time`, not from the recording moment.
pub fn predicted_archive_path(
    root: &str,
    path: &Path,
    subdir: RecordingSubdir,
    at: DateTime<Utc>,
) -> String {
    if is_direct_child_of_root(root, path) {
        return local_archive_path(root, path, subdir, at)
            .to_string_lossy()
            .into_owned();
    }
    path.to_string_lossy().into_owned()
}

/// Marker file beside a failed upload: `.upload_failed.{filename}`.
pub fn upload_failed_marker_path(source: &Path) -> PathBuf {
    let file_name = source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "recording".to_string());
    source
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".upload_failed.{}", file_name))
}

/// Receipt retained with an uploaded local file until its retention window expires.
pub(crate) fn upload_success_marker_path(source: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".upload_succeeded.");
    name.push(source.file_name().unwrap_or_default());
    source.with_file_name(name)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadFailedMarker {
    pub time: String,
    pub address: String,
    pub duration_ms: u64,
    pub error: String,
    /// Number of upload attempts that have failed so far (including the first).
    #[serde(default = "default_attempts")]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// Candidate row IDs while the built-in saver is awaiting CDR replay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_rows: Vec<String>,
    /// The file is already remote. Only the CDR write-back remains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploaded_url: Option<String>,
    /// Canonical source tag (`agent` / `ivr` / …) the upload was routed to,
    /// so the retry worker re-uploads into the same per-source bucket.
    /// Absent on markers written before per-source routing existed — those
    /// retry into the default bucket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// What the segment's `recording_metadata_available` needs. The initial
    /// attempt only notifies on success, so a retried upload would otherwise
    /// exist in storage without ever reaching the recording index
    /// (2026-12-24: five retried uploads, index miss on all five). Absent on
    /// markers written before the snapshot existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment: Option<SegmentReadySnapshot>,
}

/// The slice of a call record that `recording_metadata_available` of ONE
/// segment is built from; kept with a failed-upload marker so the retry
/// worker can re-emit the notification once the upload succeeds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentReadySnapshot {
    pub call_id: String,
    pub session_id: Option<String>,
    pub caller: String,
    pub callee: String,
    pub direction: String,
    pub start_time: chrono::DateTime<chrono::Utc>,
    pub end_time: chrono::DateTime<chrono::Utc>,
    pub metadata: Option<std::collections::HashMap<String, serde_json::Value>>,
    pub media: crate::callrecord::CallRecordMedia,
}

fn default_attempts() -> u32 {
    1
}

pub async fn write_upload_failed_marker(
    source: &Path,
    address: &str,
    duration_ms: u64,
    error: &str,
) -> std::io::Result<()> {
    write_upload_failed_marker_ex(source, address, duration_ms, error, None, None).await
}

#[allow(clippy::too_many_arguments)]
pub async fn write_upload_failed_marker_ex(
    source: &Path,
    address: &str,
    duration_ms: u64,
    error: &str,
    call_id: Option<&str>,
    recording_source: Option<&str>,
) -> std::io::Result<()> {
    write_upload_failed_marker_with_segment(
        source,
        address,
        duration_ms,
        error,
        call_id,
        recording_source,
        None,
    )
    .await
}

/// [`write_upload_failed_marker_ex`] plus the segment's ready-notification
/// snapshot. A rewrite without a snapshot (a retry that failed again) keeps
/// the snapshot the first failure stored.
#[allow(clippy::too_many_arguments)]
pub async fn write_upload_failed_marker_with_segment(
    source: &Path,
    address: &str,
    duration_ms: u64,
    error: &str,
    call_id: Option<&str>,
    recording_source: Option<&str>,
    segment: Option<SegmentReadySnapshot>,
) -> std::io::Result<()> {
    write_upload_marker(
        source,
        address,
        duration_ms,
        Some(error),
        call_id,
        recording_source,
        Vec::new(),
        segment,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn write_upload_marker(
    source: &Path,
    address: &str,
    duration_ms: u64,
    error: Option<&str>,
    call_id: Option<&str>,
    recording_source: Option<&str>,
    pending_rows: Vec<String>,
    segment: Option<SegmentReadySnapshot>,
    uploaded_url: Option<&str>,
) -> std::io::Result<()> {
    let path = upload_failed_marker_path(source);
    let prior = tokio::fs::read(&path)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<UploadFailedMarker>(&bytes).ok());
    let marker = UploadFailedMarker {
        time: prior
            .as_ref()
            .map(|m| m.time.clone())
            .unwrap_or_else(|| Utc::now().to_rfc3339()),
        address: address.to_string(),
        duration_ms,
        error: error.unwrap_or("shutdown interrupted upload").to_owned(),
        attempts: prior
            .as_ref()
            .map_or(0, |m| m.attempts)
            .saturating_add(u32::from(error.is_some())),
        call_id: call_id
            .map(|s| s.to_string())
            .or_else(|| prior.as_ref().and_then(|m| m.call_id.clone())),
        uploaded_url: uploaded_url
            .map(str::to_owned)
            .or_else(|| prior.as_ref()?.uploaded_url.clone()),
        pending_rows: if pending_rows.is_empty() {
            prior.as_ref().map(|m| m.pending_rows.clone()).unwrap_or_default()
        } else {
            pending_rows
        },
        source: recording_source
            .map(|s| s.to_string())
            .or_else(|| prior.as_ref().and_then(|m| m.source.clone())),
        segment: segment.or_else(|| prior.as_ref().and_then(|m| m.segment.clone())),
    };
    let body = serde_json::to_vec_pretty(&marker).unwrap_or_default();
    tokio::fs::write(path, body).await
}

fn sanitize_component(raw: &str, fallback: &str) -> String {
    let cleaned = sanitize_id(raw.trim());
    if cleaned.is_empty() || cleaned.chars().all(|c| c == '_') {
        fallback.to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn recording_segment_reads_legacy_and_preserves_frozen_context() {
        let legacy = serde_json::json!({
            "path": "call.wav", "size": 16044, "segmentType": "agent",
            "segmentId": "segment-1", "durationSecs": 1.0
        });
        let mut segment: RecordingSegment = serde_json::from_value(legacy).unwrap();
        assert!(segment.metadata.is_empty());
        assert!(
            serde_json::to_value(&segment)
                .unwrap()
                .get("metadata")
                .is_none()
        );
        segment
            .metadata
            .insert("agent_id".into(), "original-agent".into());
        let persisted = serde_json::to_value(&segment).unwrap();
        let loaded: RecordingSegment = serde_json::from_value(persisted).unwrap();
        assert_eq!(loaded.metadata["agent_id"], "original-agent");
    }

    #[test]
    fn recording_source_classifies_known_tags() {
        assert_eq!(RecordingSource::classify("full"), RecordingSource::Full);
        assert_eq!(RecordingSource::classify("ivr"), RecordingSource::Ivr);
        assert_eq!(RecordingSource::classify("agent"), RecordingSource::Agent);
        assert_eq!(
            RecordingSource::classify("consult"),
            RecordingSource::Consult
        );
        assert_eq!(
            RecordingSource::classify("ringing"),
            RecordingSource::Ringing
        );
        assert_eq!(
            RecordingSource::classify("voicemail"),
            RecordingSource::Voicemail
        );
    }

    #[test]
    fn recording_source_classifies_unknown_and_messy_tags() {
        // RWI custom tags fall to External, never panic.
        assert_eq!(
            RecordingSource::classify("my-custom-tag"),
            RecordingSource::External
        );
        assert_eq!(RecordingSource::classify(""), RecordingSource::External);
        assert_eq!(
            RecordingSource::classify("  IVR  "),
            RecordingSource::Ivr
        );
        assert_eq!(RecordingSource::classify("Full"), RecordingSource::Full);
    }

    #[test]
    fn recording_source_labels_round_trip() {
        for tag in ["full", "ivr", "agent", "consult", "ringing", "voicemail"] {
            assert_eq!(RecordingSource::classify(tag).as_str(), tag);
        }
        assert_eq!(RecordingSource::External.as_str(), "external");
        assert_eq!(RecordingSource::default(), RecordingSource::External);
    }

    #[test]
    fn segment_path_uses_session_type_id() {
        let at = Utc.with_ymd_and_hms(2026, 8, 20, 1, 2, 3).unwrap();
        let path = segment_wav_path("/rec", "sess-1", "ivr", "a1b2", at);
        assert_eq!(
            path,
            PathBuf::from("/rec/sess-1_20260820010203_ivr_a1b2.wav")
        );
    }

    #[test]
    fn segmented_path_uses_session_seq_label() {
        let (seq, path) = segmented_wav_path("/rec", "sess-1", 1, "main-ivr");
        assert_eq!(seq, 1);
        assert_eq!(path, PathBuf::from("/rec/sess-1_01_main-ivr.wav"));
    }

    #[test]
    fn segmented_path_falls_back_on_empty_label() {
        let (seq, path) = segmented_wav_path("/rec", "sess-1", 3, " / ");
        assert_eq!(seq, 3);
        assert_eq!(path, PathBuf::from("/rec/sess-1_03_segment.wav"));
    }

    #[test]
    fn segmented_path_bumps_seq_when_file_exists() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        std::fs::write(dir.path().join("sess_01_ivr.wav"), b"x").unwrap();
        std::fs::write(dir.path().join("sess_02_ivr.wav"), b"x").unwrap();
        let (seq, path) = segmented_wav_path(&root, "sess", 1, "ivr");
        assert_eq!(seq, 3);
        assert_eq!(path, dir.path().join("sess_03_ivr.wav"));
    }

    #[test]
    fn segmented_path_floors_seq_to_one() {
        let (seq, path) = segmented_wav_path("/rec", "sess", 0, "agent");
        assert_eq!(seq, 1);
        assert_eq!(path, PathBuf::from("/rec/sess_01_agent.wav"));
    }

    #[test]
    fn signaling_path_collapses_when_ids_match() {
        let path = signaling_jsonl_path("/rec", "abc", "abc");
        assert_eq!(path, PathBuf::from("/rec/abc.jsonl"));
        let path = signaling_jsonl_path("/rec", "root", "leg");
        assert_eq!(path, PathBuf::from("/rec/root_leg.jsonl"));
    }

    #[test]
    fn local_archive_daily_and_hourly() {
        let at = Utc.with_ymd_and_hms(2026, 8, 20, 15, 0, 0).unwrap();
        let src = Path::new("/tmp/foo.wav");
        assert_eq!(
            local_archive_path("/rec", src, RecordingSubdir::Daily, at),
            PathBuf::from("/rec/20260820/foo.wav")
        );
        assert_eq!(
            local_archive_path("/rec", src, RecordingSubdir::Hourly, at),
            PathBuf::from("/rec/20260820/15/foo.wav")
        );
    }

    #[test]
    fn direct_child_matches_archiver_predicate() {
        assert!(is_direct_child_of_root("/rec", Path::new("/rec/a.wav")));
        assert!(is_direct_child_of_root("./rec", Path::new("./rec/a.wav")));
        assert!(!is_direct_child_of_root(
            "/rec",
            Path::new("/rec/20260907/a.wav")
        ));
        assert!(!is_direct_child_of_root("/rec", Path::new("/tmp/a.wav")));
        assert!(!is_direct_child_of_root("/rec", Path::new("a.wav")));
    }

    #[test]
    fn predicted_matches_local_archive_path_for_pipeline_artifacts() {
        let at = Utc.with_ymd_and_hms(2026, 9, 7, 8, 0, 0).unwrap();
        let root = "/sipflow";
        let src = Path::new("/sipflow/call-1.wav");
        let expected = local_archive_path(root, src, RecordingSubdir::Daily, at);
        assert_eq!(
            predicted_archive_path(root, src, RecordingSubdir::Daily, at),
            expected.to_string_lossy()
        );
        assert_eq!(
            predicted_archive_path(root, src, RecordingSubdir::Daily, at),
            "/sipflow/20260907/call-1.wav"
        );
    }

    #[test]
    fn predicted_keeps_custom_paths_untouched() {
        let at = Utc.with_ymd_and_hms(2026, 9, 7, 8, 0, 0).unwrap();
        let custom = "/data/ob/call.wav";
        assert_eq!(
            predicted_archive_path("/rec", Path::new(custom), RecordingSubdir::Daily, at),
            custom
        );
    }

    #[test]
    fn upload_failed_marker_name() {
        let path = upload_failed_marker_path(Path::new("/rec/a.wav"));
        assert_eq!(path, PathBuf::from("/rec/.upload_failed.a.wav"));
    }

    #[tokio::test]
    async fn write_upload_failed_marker_json_fields() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("clip.wav");
        std::fs::write(&src, b"x").unwrap();
        write_upload_failed_marker(&src, "s3://bucket/key", 42, "timeout")
            .await
            .unwrap();
        let marker = upload_failed_marker_path(&src);
        let body: UploadFailedMarker =
            serde_json::from_str(&std::fs::read_to_string(marker).unwrap()).unwrap();
        assert_eq!(body.address, "s3://bucket/key");
        assert_eq!(body.duration_ms, 42);
        assert_eq!(body.error, "timeout");
        assert!(!body.time.is_empty());
    }

    #[test]
    fn recording_subdir_parse_defaults_to_daily() {
        assert_eq!(RecordingSubdir::parse(None), RecordingSubdir::Daily);
        assert_eq!(RecordingSubdir::parse(Some("")), RecordingSubdir::Daily);
        assert_eq!(
            RecordingSubdir::parse(Some("hourly")),
            RecordingSubdir::Hourly
        );
        assert_eq!(
            RecordingSubdir::parse(Some("DAILY")),
            RecordingSubdir::Daily
        );
    }
}
