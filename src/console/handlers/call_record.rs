use crate::callrecord::CallRecord;
use crate::callrecord::storage;
use crate::callrecord::storage::CdrStorage;
use crate::console::config_helpers::{bad_request, find_or_404, internal_error};
use crate::console::{ConsoleState, handlers::forms, middleware::AuthRequired};
use crate::storage::Storage;
use crate::models::{
    call_record::{
        ActiveModel as CallRecordActiveModel, Column as CallRecordColumn,
        Entity as CallRecordEntity, Model as CallRecordModel,
    },
    department::{
        Column as DepartmentColumn, Entity as DepartmentEntity, Model as DepartmentModel,
    },
    extension::{Entity as ExtensionEntity, Model as ExtensionModel},
    sip_trunk::{Column as SipTrunkColumn, Entity as SipTrunkEntity, Model as SipTrunkModel},
};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path as AxumPath, Query, State},
    http::{self, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sea_orm::sea_query::Order;
use sea_orm::QuerySelect;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, DatabaseConnection, DbErr,
    EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use tracing::{debug, warn};

use crate::media::wav_reader::{WavReader, WavSpec, WavWriter};

const OUTBOUND_TRUNK_NAME_KEY: &str = "outbound_trunk_name";
const OUTBOUND_TRUNK_DEST_KEY: &str = "outbound_trunk_dest";

/// Local recording artifacts are archived into `{root}/{YYYYMMDD}[/{HH}]`
/// subdirectories after the call completes. Rows persisted before that rename
/// (e.g. written by older builds) store the pre-archive path, so try the
/// recorded path first and fall back to the daily/hourly layouts derived
/// from the call's start time.
fn resolve_archived_artifact_path(path: &str, at: DateTime<Utc>) -> String {
    if path.is_empty() || Path::new(path).exists() {
        return path.to_string();
    }
    let Some(root) = Path::new(path).parent() else {
        return path.to_string();
    };
    let Some(name) = Path::new(path).file_name() else {
        return path.to_string();
    };
    let candidates = [
        crate::callrecord::RecordingSubdir::Daily.relative_dir(at),
        crate::callrecord::RecordingSubdir::Hourly.relative_dir(at),
    ];
    for dir in candidates {
        let candidate = root.join(dir).join(name);
        if candidate.exists() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    path.to_string()
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueryCallRecordFilters {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    date_from: Option<String>,
    #[serde(default)]
    date_to: Option<String>,
    #[serde(default)]
    only_transcribed: Option<bool>,
    #[serde(default)]
    department_ids: Option<Vec<i64>>,
    #[serde(default)]
    sip_trunk_ids: Option<Vec<i64>>,
    #[serde(default)]
    outbound_sip_trunk_ids: Option<Vec<i64>>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    caller: Option<String>,
    /// `true`: `caller` is the whole number (an indexed equality); the
    /// default matches numbers that contain it.
    #[serde(default)]
    caller_exact: Option<bool>,
    #[serde(default)]
    callee: Option<String>,
    /// `true`: `callee` is the whole number (an indexed equality); the
    /// default matches numbers that contain it.
    #[serde(default)]
    callee_exact: Option<bool>,
    /// `false` (default): only primary CDRs — one row per logical call.
    /// `true`: include every child leg (queue dispatch, REFER transfer).
    #[serde(default)]
    all_legs: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RecordingPlaybackQuery {
    #[serde(default)]
    stream: Option<String>,
    /// Select one recording segment of a segmented call: the media entry's
    /// `unique_id` (preferred, same id as `recording_metadata_available`)
    /// or its `track_id` as fallback. Absent → the first existing file.
    #[serde(default)]
    segment: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SipFlowRequestQuery {
    #[serde(default)]
    detail: bool,
    /// Set to `0`/`false` to skip the pre-query flush (stale-but-fast reads).
    #[serde(default)]
    flush: Option<bool>,
    /// `leg` (default): only the signaling legs known to this CDR.
    /// `session`: merge every CDR leg of the logical call — all rows sharing
    /// this record's `session_id` contribute their `sip_leg_roles`, and the
    /// query window widens to cover every leg. This is what makes the
    /// REFER/transfer target leg visible on the primary's flow diagram.
    #[serde(default)]
    scope: Option<String>,
}

impl SipFlowRequestQuery {
    fn flush_enabled(&self) -> bool {
        self.flush.unwrap_or(true)
    }

    fn session_scope(&self) -> bool {
        self.scope
            .as_deref()
            .map(|scope| scope.eq_ignore_ascii_case("session"))
            .unwrap_or(false)
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct UpdateCallRecordPayload {
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    note: Option<NotePayload>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NotePayload {
    text: Option<String>,
}

pub fn urls() -> Router<Arc<ConsoleState>> {
    Router::new()
        .route(
            "/call-records",
            get(page_call_records).post(query_call_records),
        )
        .route(
            "/call-records/{id}",
            get(page_call_record_detail)
                .patch(update_call_record)
                .delete(delete_call_record),
        )
        .route(
            "/call-records/{id}/sip-flow",
            get(download_call_record_sip_flow),
        )
        .route(
            "/call-records/{id}/media-quality",
            get(query_call_record_media_quality),
        )
        .route(
            "/call-records/{id}/cdr-json",
            get(download_call_record_cdr_json),
        )
        .route(
            "/call-records/{id}/reveal-phone",
            post(reveal_call_record_phone),
        )
        .route(
            "/call-records/masking",
            get(get_call_record_masking).put(update_call_record_masking),
        )
        .route("/call-records/{id}/recording", get(stream_call_recording))
        .route(
            "/call-records/by-session/{session_id}/artifacts",
            get(list_session_artifacts),
        )
}

pub fn api_urls() -> Router<Arc<ConsoleState>> {
    Router::new()
        .route(
            "/call-records",
            get(query_call_records).post(query_call_records),
        )
        .route("/call-records/export", get(export_call_records_csv))
        .route(
            "/call-records/{id}",
            patch(update_call_record).delete(delete_call_record),
        )
        .route(
            "/call-records/{id}/sip-flow",
            get(download_call_record_sip_flow),
        )
        .route(
            "/call-records/{id}/media-quality",
            get(query_call_record_media_quality),
        )
        .route(
            "/call-records/{id}/cdr-json",
            get(download_call_record_cdr_json),
        )
        .route(
            "/call-records/{id}/reveal-phone",
            post(reveal_call_record_phone),
        )
        .route(
            "/call-records/masking",
            get(get_call_record_masking).put(update_call_record_masking),
        )
        .route("/call-records/{id}/recording", get(stream_call_recording))
        .route(
            "/call-records/by-session/{session_id}/artifacts",
            get(list_session_artifacts),
        )
}

/// Hard cap for a single CSV export — prevents one request from pulling the
/// whole table through memory.
const EXPORT_MAX_ROWS: u64 = 50_000;

/// A rotated query reads one UTC file. Reject ranges instead of returning
/// the first day's rows as if they covered the entire selection.
async fn filtered_cdr_db(
    state: &ConsoleState,
    filters: &mut QueryCallRecordFilters,
) -> Result<DatabaseConnection, Response> {
    if state.daily_cdr().is_none() {
        return Ok(state.db().clone());
    }
    let mut selected = None;
    for raw in [&filters.date_from, &filters.date_to].into_iter().flatten() {
        if raw.trim().is_empty() {
            continue;
        }
        let day = NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d")
            .map_err(|_| bad_request("Expected a UTC date in YYYY-MM-DD format"))?;
        if selected.is_some_and(|previous| previous != day) {
            return Err(bad_request(
                "Daily SQLite records require a single UTC date",
            ));
        }
        selected = Some(day);
    }
    let day = selected.unwrap_or_else(|| Utc::now().date_naive());
    filters.date_from = Some(day.to_string());
    filters.date_to = Some(day.to_string());
    state
        .try_cdr_db(Some(&day.format("%Y%m%d").to_string()))
        .await
        .map_err(|_| internal_error("Failed to open daily CDR file"))
}

/// CSV export of the CDR list with the same filters as the console list
/// view. Batched fetch (cursor by id) so a large result does not need to be
/// materialized as sea-orm models all at once.
pub(crate) async fn export_call_records_csv(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_): AuthRequired,
    Query(filters): Query<QueryCallRecordFilters>,
) -> Response {
    let mut filters = filters;
    let cdb = match filtered_cdr_db(&state, &mut filters).await {
        Ok(db) => db,
        Err(response) => return response,
    };
    let candidates = query_candidates(&state, &Some(filters.clone())).await;
    // The export keeps the whole history: a window the caller did not ask
    // for would make it a silently truncated export.
    let condition = build_condition(&Some(filters), &candidates, cdb.get_database_backend(), None);

    let mut csv = String::from(
        "call_id,session_id,direction,status,started_at,ended_at,duration_secs,from_number,to_number,agent_name,queue,department_id,sip_trunk_id,hangup_reason,sip_status_code,recording_url\n",
    );

    let mut last_id: i64 = 0;
    let mut exported: u64 = 0;
    loop {
        let mut selector = CallRecordEntity::find()
            .filter(condition.clone())
            .order_by_asc(CallRecordColumn::Id)
            .limit(1000);
        if last_id > 0 {
            selector = selector.filter(CallRecordColumn::Id.gt(last_id));
        }
        let batch = match selector.all(&cdb).await {
            Ok(b) => b,
            Err(err) => {
                warn!("failed to export call records: {}", err);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "message": err.to_string() })),
                )
                    .into_response();
            }
        };
        if batch.is_empty() || exported >= EXPORT_MAX_ROWS {
            break;
        }
        let mut batch = batch;
        decipher_and_mask_record_views(&state, &mut batch).await;
        for r in &batch {
            last_id = r.id;
            exported += 1;
            if exported > EXPORT_MAX_ROWS {
                break;
            }
            csv.push_str(&format!(
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},\n",
                csv_escape(&r.call_id),
                csv_escape(r.session_id.as_deref().unwrap_or("")),
                csv_escape(&r.direction),
                csv_escape(&r.status),
                csv_escape(&r.started_at.to_rfc3339()),
                csv_escape(
                    &r.ended_at
                        .map(|t| t.to_rfc3339())
                        .unwrap_or_default()
                ),
                r.duration_secs,
                csv_escape(r.from_number.as_deref().unwrap_or("")),
                csv_escape(r.to_number.as_deref().unwrap_or("")),
                csv_escape(r.agent_name.as_deref().unwrap_or("")),
                csv_escape(r.queue.as_deref().unwrap_or("")),
                r.department_id.map(|v| v.to_string()).unwrap_or_default(),
                r.sip_trunk_id.map(|v| v.to_string()).unwrap_or_default(),
                csv_escape(r.hangup_reason.as_deref().unwrap_or("")),
                r.sip_status_code
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                csv_escape(r.recording_url.as_deref().unwrap_or("")),
            ));
        }
        if batch.len() < 1000 {
            break;
        }
    }

    (
        [
            (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                axum::http::header::CONTENT_DISPOSITION,
                "attachment; filename=\"call_records.csv\"",
            ),
        ],
        csv,
    )
        .into_response()
}

/// RFC4180: quote fields containing comma, quote, or newline; double any
/// embedded quotes.
fn csv_escape(value: &str) -> String {
    if value.contains(',') || value.contains('"') || value.contains('\n') || value.contains('\r') {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

async fn resolve_call_record_by_id_or_call_id(
    db: &sea_orm::DatabaseConnection,
    identifier: &str,
) -> Result<crate::models::call_record::Model, Response> {
    // Try to lookup by integer ID first
    if let Ok(id) = identifier.parse::<i64>() {
        match CallRecordEntity::find_by_id(id).one(db).await {
            Ok(Some(model)) => return Ok(model),
            Ok(None) => {}
            Err(err) => {
                warn!(id = id, "failed to load call record: {}", err);
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "message": format!("Failed to load call record: {}", err) })),
                )
                    .into_response());
            }
        }
    }

    // Fallback to lookup by call_id
    match CallRecordEntity::find()
        .filter(crate::models::call_record::Column::CallId.eq(identifier))
        .one(db)
        .await
    {
        Ok(Some(model)) => Ok(model),
        Ok(None) => Err((
            StatusCode::NOT_FOUND,
            Json(json!({
                "message": format!("Call record not found for identifier: {}", identifier),
                "hint": "Provide either the numeric call record ID or the SIP Call-ID."
            })),
        )
            .into_response()),
        Err(err) => {
            warn!(call_id = %identifier, "failed to load call record by call_id: {}", err);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": format!("Failed to load call record: {}", err) })),
            )
                .into_response())
        }
    }
}

/// Download the entire CDR JSON of a call record as an attachment.
/// The record may be addressed by numeric id or SIP Call-ID.
///
/// Serves the archived CDR JSON file when available; when the file is
/// missing (e.g. `[callrecord]` storage disabled, or the artifact was
/// pruned), falls back to synthesizing the CDR JSON from the database row.
async fn download_call_record_cdr_json(
    AxumPath(identifier): AxumPath<String>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    headers: HeaderMap,
) -> Response {
    // The CDR JSON document carries the decrypted nested bags
    // (metadata.user_data, leg_timeline, trace) — the same raw-value exit as
    // sip-flow, so it demands the same dedicated permission and audit trail.
    if let Err(resp) = state.require_permission(&user, "call_records", "reveal_phone").await {
        return resp;
    }
    let client_ip = client_ip_from(&headers);
    tracing::info!(
        target: "audit::reveal_phone",
        operator_id = user.id,
        operator_username = %user.username,
        record_id = %identifier,
        field = "cdr_json",
        client_ip = %client_ip,
        "call-record cdr json downloaded"
    );
    let mut record = match resolve_call_record_by_id_or_call_id(state.db(), &identifier).await {
        Ok(record) => record,
        Err(response) => return response,
    };
    decipher_and_mask_record_views(&state, std::slice::from_mut(&mut record)).await;

    let (raw, filename) = if let Some((raw, path, _storage)) = read_cdr_raw(&state, &record).await {
        let filename = Path::new(&path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("cdr.json")
            .to_string();
        // Deliver the deciphered document (legacy plaintext passes through).
        let raw = match state.app_state() {
            Some(app) => {
                let parsed = crate::callrecord::parse_call_record_ciphered(
                    &raw,
                    app.core.cipher.cdr.as_ref(),
                )
                .await;
                let masked = parsed.map(|mut record| {
                    if let Some(masker) = app.core.masking.as_ref() {
                        crate::callrecord::mask_call_record(&mut record, masker);
                    }
                    record
                });
                masked
                    .and_then(|record| {
                        serde_json::to_string_pretty(&record).map_err(anyhow::Error::from)
                    })
                    .unwrap_or(raw)
            }
            None => raw,
        };
        (raw, filename)
    } else {
        let callrecord: CallRecord = record.clone().into();
        let raw = match serde_json::to_string_pretty(&callrecord) {
            Ok(raw) => raw,
            Err(err) => {
                warn!(call_id = %record.call_id, "failed to serialize CDR from database: {}", err);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "message": format!("Failed to serialize CDR: {err}") })),
                )
                    .into_response();
            }
        };
        let filename = crate::callrecord::default_cdr_file_name(&callrecord);
        (raw, filename)
    };

    let disposition =
        HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
            .unwrap_or(HeaderValue::from_static("attachment"));
    let content_type = HeaderValue::from_static("application/json; charset=utf-8");

    (
        [
            (axum::http::header::CONTENT_TYPE, content_type),
            (axum::http::header::CONTENT_DISPOSITION, disposition),
        ],
        raw,
    )
        .into_response()
}

/// List recording + signaling artifacts for every CDR leg under a logical
/// `session_id` (root session id). Matches rows whose `session_id` column
/// equals the given id, plus the root row itself (whose `session_id` is
/// NULL or equal to its `call_id` — legacy rows predate the column).
async fn list_session_artifacts(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_): AuthRequired,
) -> Response {
    let db = state.db();
    let mut session_match = Condition::any();
    session_match = session_match.add(CallRecordColumn::SessionId.eq(session_id.clone()));
    session_match = session_match.add(CallRecordColumn::CallId.eq(session_id.clone()));
    let records = match CallRecordEntity::find()
        .filter(session_match)
        .order_by_asc(CallRecordColumn::StartedAt)
        .all(db)
        .await
    {
        Ok(rows) => rows,
        Err(err) => {
            warn!(%session_id, %err, "failed to list call records by session_id");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": format!("Failed to query session artifacts: {err}") })),
            )
                .into_response();
        }
    };

    if records.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "message": format!("No call records found for session_id: {session_id}")
            })),
        )
            .into_response();
    }

    Json(json!({
        "session_id": session_id,
        "legs": records.iter().map(session_leg_artifacts).collect::<Vec<_>>(),
    }))
    .into_response()
}

fn session_leg_artifacts(record: &CallRecordModel) -> Value {
    let segments = record
        .metadata
        .as_ref()
        .and_then(|m| m.get("recording_segments"))
        .cloned()
        .unwrap_or(Value::Null);
    let sipflow_jsonl = record
        .metadata
        .as_ref()
        .and_then(|m| m.get("sipflow_jsonl"))
        .cloned()
        .or_else(|| {
            record
                .recording_url
                .as_ref()
                .filter(|u| u.ends_with(".jsonl"))
                .map(|u| Value::String(u.clone()))
        })
        .unwrap_or(Value::Null);
    json!({
        "id": record.id,
        "call_id": record.call_id,
        "leg_role": leg_role(record),
        "direction": record.direction,
        "status": record.status,
        "started_at": record.started_at,
        "ended_at": record.ended_at,
        "recording_url": record.recording_url,
        "recording_segments": segments,
        "sipflow_jsonl": sipflow_jsonl,
        "download_recording": format!("/call-records/{}/recording", record.id),
        "download_sip_flow": format!("/call-records/{}/sip-flow", record.id),
    })
}

/// Derive the logical-call role of a CDR row: the root session's own record
/// (`session_id` NULL or equal to its `call_id`) is the primary; every child
/// leg (queue dispatch, REFER transfer, cluster hop) is a child.
fn leg_role(record: &CallRecordModel) -> &'static str {
    match record.session_id.as_deref() {
        None => "primary",
        Some(session_id) => {
            if session_id == record.call_id {
                "primary"
            } else {
                "child"
            }
        }
    }
}

/// Render an uploaded or local signaling-sidecar JSONL file in the same
/// structured shape as the live backend path.
async fn read_record_archived_flow(
    state: &ConsoleState,
    record: &CallRecordModel,
    detail: bool,
) -> Option<Result<Value, Response>> {
    let metadata = record.metadata.as_ref()?;
    let invalid_index = || (StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"message": "Invalid signaling fragment index"}))).into_response();
    let mut locations = Vec::new();
    if let Some(index) = metadata.get("sipflow_fragments") {
        let Some(index) = index.as_object() else {
            return Some(Err(invalid_index()));
        };
        for location in index.values() {
            let Some(location) = location.as_str().filter(|value| !value.is_empty()) else {
                return Some(Err(invalid_index()));
            };
            locations.push(location);
        }
    }
    // Older records and rolling upgrades retain the existing single-archive location.
    if let Some(location) = metadata.get("sipflow_jsonl").and_then(Value::as_str)
        .filter(|value| !value.is_empty()) {
        locations.push(location);
    }
    let mut seen = HashSet::new();
    locations.retain(|location| seen.insert(*location));
    let mut merged: Option<Value> = None;
    for location in locations {
        let resolved = if location.starts_with("http://")
            || location.starts_with("https://") || location.starts_with("s3://")
        {
            presign_artifact_url(state, location).await.unwrap_or_else(|| location.to_string())
        } else {
            resolve_archived_artifact_path(location, record.started_at)
        };
        let mut part = match read_archived_jsonl_flow(record, &resolved, detail, state.http_client()).await {
            Ok(part) => part,
            Err(error) => return Some(Err(error)),
        };
        if let Some(merged) = &mut merged {
            let malformed = merged["diagnostics"]["malformed_lines"].as_u64().unwrap_or(0)
                + part["diagnostics"]["malformed_lines"].as_u64().unwrap_or(0);
            merged["diagnostics"]["malformed_lines"] = json!(malformed);
            merged["flow"].as_array_mut().unwrap().append(part["flow"].as_array_mut().unwrap());
        } else {
            merged = Some(part);
        }
    }
    merged.map(|mut value| {
        let flow = value["flow"].as_array_mut().unwrap();
        flow.sort_by(|a, b| a["timestamp"].as_f64().unwrap_or(0.0)
            .partial_cmp(&b["timestamp"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal));
        value["diagnostics"]["total_sip_msgs"] = json!(flow.len());
        Ok(value)
    })
}

async fn read_archived_jsonl_flow(
    record: &CallRecordModel,
    location: &str,
    detail_requested: bool,
    client: &reqwest::Client,
) -> Result<Value, Response> {
    let remote_error = |phase, err: reqwest::Error| {
        let status = if err.is_timeout() {
            StatusCode::GATEWAY_TIMEOUT
        } else if err.status() == Some(StatusCode::NOT_FOUND) {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::BAD_GATEWAY
        };
        (phase, status, anyhow::Error::from(err.without_url()))
    };
    let bytes_result = if location.starts_with("http://") || location.starts_with("https://") {
        match client.get(location).send().await {
            Ok(response) => match response.error_for_status() {
                Ok(response) => response.bytes().await
                    .map(|bytes| bytes.to_vec())
                    .map_err(|err| remote_error("body", err)),
                Err(err) => Err(remote_error("http-status", err)),
            },
            Err(err) => Err(remote_error("request", err)),
        }
    } else {
        tokio::fs::read(location).await.map_err(|err| {
            let status = if err.kind() == std::io::ErrorKind::NotFound {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            ("file", status, anyhow::Error::from(err))
        })
    };
    let bytes = match bytes_result {
        Ok(bytes) => bytes,
        Err((phase, status, err)) => {
            // The caller may disconnect before a slow upstream fails. Preserve
            // the cause here, without leaking a presigned URL into logs or JSON.
            let cause = format!("{err:#}");
            warn!(call_id = %record.call_id, leg = leg_role(record),
                direction = %record.direction, phase, status = status.as_u16(),
                error = %cause, "Archived SIP flow read failed");
            return Err((status, Json(json!({
                "message": "Archived sipflow JSONL read failed",
                "call_id": record.call_id,
                "phase": phase,
                "reason": cause,
            }))).into_response());
        }
    };

    let text = String::from_utf8_lossy(&bytes);
    let mut flow: Vec<Value> = Vec::new();
    let mut malformed_lines = 0usize;
    let roles = record.metadata.as_ref()
        .and_then(|metadata| metadata.get("sip_leg_roles"))
        .and_then(Value::as_str)
        .and_then(|roles| serde_json::from_str::<HashMap<String, String>>(roles).ok());
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(obj) => {
                let raw_message = obj
                    .get("payload")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let item_call_id = crate::sipflow::storage::extract_callid(raw_message.as_bytes())
                    .unwrap_or_else(|| record.call_id.clone());
                // A logical session ID can differ from both SIP dialog IDs.
                let role = roles.as_ref().and_then(|roles| roles.get(&item_call_id))
                    .map(String::as_str)
                    .unwrap_or(if item_call_id == record.call_id { "caller" } else { "callee" });
                flow.push(json!({
                    "timestamp": obj.get("timestamp").cloned().unwrap_or(Value::Null),
                    "seq": obj.get("seq").cloned().unwrap_or(Value::Null),
                    "msg_type": obj.get("msg_type").cloned().unwrap_or(Value::Null),
                    "src_addr": obj.get("src_addr").cloned().unwrap_or(Value::Null),
                    "dst_addr": obj.get("dst_addr").cloned().unwrap_or(Value::Null),
                    "raw_message": obj.get("payload").cloned().unwrap_or(Value::Null),
                    "role": role,
                    "call_id": item_call_id,
                }));
            }
            Err(_) => malformed_lines += 1,
        }
    }

    flow.sort_by(|a, b| {
        let a_ts = a.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0);
        let b_ts = b.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0);
        a_ts.partial_cmp(&b_ts).unwrap_or(std::cmp::Ordering::Equal)
    });

    let total_sip_msgs = flow.len();
    let end_time = record.ended_at.unwrap_or(record.started_at);

    Ok(json!({
        "call_id": record.call_id,
        "start_time": record.started_at,
        "status": "success",
        "flow": flow,
        "rtp_streams": [],
        "diagnostics": {
            "backend_configured": false,
            "backend_type": "local-jsonl",
            "detail_requested": detail_requested,
            "time_window": {
                "start": record.started_at,
                "end": end_time,
                "base": "jsonl_file",
            },
            "sip_leg_roles_source": if roles.is_some() { "db_metadata" } else { "jsonl_payload" },
            "cdr_loaded": false,
            "sip_dropped_count": 0,
            "malformed_lines": malformed_lines,
            "total_sip_msgs": total_sip_msgs,
            "total_rtp_streams": 0,
            "legs": [],
        },
    }))
}

const QUALITY_DEFAULT_BUCKET_MS: u64 = 1_000;
const QUALITY_MAX_CALL_IDS: usize = 32;
const QUALITY_CAPTURE_MAX_BYTES: usize = 64 * 1024 * 1024;
const QUALITY_CAPTURE_MAX_PACKETS: usize = 250_000;
const QUALITY_QUERY_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaQualityQuery {
    start: DateTime<chrono::Local>,
    end: DateTime<chrono::Local>,
    #[serde(default = "default_quality_bucket_ms")]
    bucket_ms: u64,
    scope: Option<String>,
}

fn default_quality_bucket_ms() -> u64 {
    QUALITY_DEFAULT_BUCKET_MS
}

#[derive(Serialize)]
struct CallQualityPoint {
    call_id: String,
    role: String,
    direction: &'static str,
    #[serde(flatten)]
    observation: crate::sipflow::SipFlowQualityPoint,
}

async fn query_call_record_media_quality(
    AxumPath(identifier): AxumPath<String>,
    Query(query): Query<MediaQualityQuery>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_): AuthRequired,
) -> Response {
    match tokio::time::timeout(
        QUALITY_QUERY_TIMEOUT,
        call_record_media_quality(&identifier, &query, &state),
    )
    .await
    {
        Ok(response) => response,
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({"status":"failed", "reason":"query_deadline_exceeded"})),
        )
            .into_response(),
    }
}

async fn call_record_media_quality(
    identifier: &str,
    query: &MediaQualityQuery,
    state: &Arc<ConsoleState>,
) -> Response {
    if let Err(err) =
        crate::sipflow::storage::validate_quality_window(query.start, query.end, query.bucket_ms)
    {
        return bad_request(&err.to_string());
    }
    let scope = query.scope.as_deref().unwrap_or("leg");
    if !scope.eq_ignore_ascii_case("leg") && !scope.eq_ignore_ascii_case("session") {
        return bad_request("media quality scope must be leg or session");
    }
    let record = match resolve_call_record_by_id_or_call_id(state.db(), identifier).await {
        Ok(record) => record,
        Err(response) => return response,
    };
    let Some(server) = state.sip_server() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"unavailable", "reason":"sip_server_unavailable"})),
        )
            .into_response();
    };
    let Some(sipflow) = &server.sip_flow else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"unavailable", "reason":"sipflow_not_configured"})),
        )
            .into_response();
    };
    let Some(backend) = sipflow.backend() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"unavailable", "reason":"sipflow_backend_unavailable"})),
        )
            .into_response();
    };
    if backend.kind() != "local" {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"status":"unavailable", "reason":"backend_series_unavailable"})),
        )
            .into_response();
    }
    let mut gaps = Vec::new();
    let mut roles = HashMap::from([(record.call_id.clone(), "primary".to_string())]);
    let mut records = if scope.eq_ignore_ascii_case("session") {
        let records = load_session_leg_records_limited(
            state.db(),
            &record,
            Some((QUALITY_MAX_CALL_IDS + 1) as u64),
        )
        .await;
        if records.is_empty() {
            gaps.push(json!({"call_id":record.call_id,"reason":"session_legs_unavailable"}));
        }
        records
    } else {
        Vec::new()
    };
    if !records.iter().any(|leg| leg.call_id == record.call_id) {
        records.push(record.clone());
    }
    for leg in &records {
        roles
            .entry(leg.call_id.clone())
            .or_insert_with(|| leg_role(leg).to_string());
        if let Some(json_str) = leg
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("sip_leg_roles"))
            .and_then(Value::as_str)
        {
            match serde_json::from_str::<HashMap<String, String>>(json_str) {
                Ok(leg_roles) => {
                    for (call_id, role) in leg_roles {
                        roles.entry(call_id).or_insert(role);
                    }
                }
                Err(_) => gaps.push(json!({"call_id":leg.call_id,"reason":"leg_roles_invalid"})),
            }
        } else if let Some(cdr) = load_cdr_data(state, leg).await {
            for (call_id, role) in cdr.record.sip_leg_roles {
                roles.entry(call_id).or_insert(role);
            }
        }
    }
    if roles.len() > QUALITY_MAX_CALL_IDS {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"status":"failed", "reason":"call_leg_limit_exceeded"})),
        )
            .into_response();
    }
    crate::callrecord::sipflow::flush_with_deadline(sipflow).await;
    let mut roles: Vec<_> = roles.into_iter().collect();
    roles.sort_by(|a, b| a.0.cmp(&b.0));
    let mut points: Vec<CallQualityPoint> = Vec::new();
    let mut remaining_bytes = QUALITY_CAPTURE_MAX_BYTES;
    let mut truncated = false;
    let mut remaining_packets = QUALITY_CAPTURE_MAX_PACKETS;
    for (call_id, role) in roles {
        match backend
            .query_media_quality(
                &call_id,
                query.start,
                query.end,
                query.bucket_ms,
                remaining_bytes,
                remaining_packets,
            )
            .await
        {
            Ok(observations) => {
                if points.len() + observations.len() > crate::sipflow::storage::QUALITY_MAX_POINTS {
                    gaps.push(json!({"call_id":call_id,"reason":"point_limit_exceeded"}));
                    truncated = true;
                    break;
                }
                remaining_bytes = remaining_bytes.saturating_sub(
                    observations
                        .iter()
                        .map(|point| point.packet_bytes)
                        .sum::<usize>(),
                );
                remaining_packets = remaining_packets.saturating_sub(
                    observations
                        .iter()
                        .map(|point| point.packet_count)
                        .sum::<usize>(),
                );
                for observation in observations {
                    points.push(CallQualityPoint {
                        call_id: call_id.clone(),
                        role: role.clone(),
                        direction: match observation.leg {
                            0 => "ingress",
                            1 => "egress",
                            _ => "unknown",
                        },
                        observation,
                    });
                }
            }
            Err(err) => {
                warn!(call_id = %call_id, "failed to query media quality: {}", err);
                gaps.push(json!({"call_id":call_id,"reason":"captured_media_query_failed"}));
                truncated = true;
                break;
            }
        }
    }
    points.sort_by_key(|point| point.observation.timestamp_micros);
    let partial = !gaps.is_empty();
    Json(json!({
        "status": if partial { "partial" } else { "success" },
        "partial": partial,
        "truncated": truncated,
        "call_id": record.call_id,
        "session_id": record.session_id,
        "measurement": "pbx_plaintext_rtp_observer",
        "loss_scope": "capture_sequence_gaps",
        "capture_complete": false,
        "bucket_ms": query.bucket_ms,
        "points": points,
        "availability": {
            "rtp": if points.is_empty() { "empty" } else { "collected" },
            "rtt": "not_captured", "one_way_delay": "not_measured", "volume": "not_captured",
        },
        "gaps": gaps,
    }))
    .into_response()
}

async fn download_call_record_sip_flow(
    AxumPath(identifier): AxumPath<String>,
    Query(query): Query<SipFlowRequestQuery>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    headers: HeaderMap,
) -> Response {
    // Raw SIP messages carry plaintext numbers: this side door demands the
    // same dedicated permission as reveal-phone and is audited alike (the
    // signaling itself is never rewritten — masking raw SIP is unreliable).
    if let Err(resp) = state.require_permission(&user, "call_records", "reveal_phone").await {
        return resp;
    }
    let record = match resolve_call_record_by_id_or_call_id(state.db(), &identifier).await {
        Ok(model) => model,
        Err(resp) => return resp,
    };
    let response = sip_flow_response(&state, &record, &query).await;
    // Audit: only a flow that was actually returned is a download. An
    // unknown record or a record without a flow source answers 404 — an
    // attempt, not a download — and the line names the resolved record.
    if response.status().is_success() {
        let client_ip = client_ip_from(&headers);
        tracing::info!(
            target: "audit::reveal_phone",
            operator_id = user.id,
            operator_username = %user.username,
            record_id = record.id,
            call_id = %record.call_id,
            field = "sip_flow",
            client_ip = %client_ip,
            "call-record sip flow downloaded"
        );
    }
    response
}

/// The SIP flow of one CDR record: the archived artifact the record names,
/// else the live sipflow backend.
async fn sip_flow_response(
    state: &Arc<ConsoleState>,
    record: &CallRecordModel,
    query: &SipFlowRequestQuery,
) -> Response {
    let db = state.db();

    // Session scope aggregates every CDR leg of the logical call.
    let session_scope = query.session_scope();
    let session_legs = if session_scope {
        load_session_leg_records(db, &record).await
    } else {
        Vec::new()
    };

    // New records persist the exact uploaded JSONL URL. Prefer that archived
    // artifact; older records without it continue through the live-backend
    // query path below.
    if !session_scope {
        if let Some(archived) = read_record_archived_flow(&state, &record, query.detail).await {
            return match archived {
                Ok(flow) => Json(flow).into_response(),
                Err(response) => response,
            };
        }
    }

    let Some(server) = state.sip_server() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": "SIP server not available" })),
        )
            .into_response();
    };

    let Some(sipflow) = &server.sip_flow else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": "SIP flow not configured" })),
        )
            .into_response();
    };

    let Some(backend) = sipflow.backend() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": "SIP flow backend not available" })),
        )
            .into_response();
    };

    // Query window. Session scope widens it to span every leg of the logical
    // call — a REFER transfer leg can start minutes after the primary CDR was
    // created, so a window derived from the primary row alone misses it.
    let window_start_base = session_legs
        .iter()
        .map(|leg| leg.created_at)
        .chain(std::iter::once(record.created_at))
        .min()
        .unwrap_or(record.created_at);
    let window_end_base = session_legs
        .iter()
        .map(|leg| leg.ended_at.unwrap_or(leg.created_at))
        .chain(std::iter::once(record.ended_at.unwrap_or(record.created_at)))
        .max()
        .unwrap_or(record.created_at);
    let start_time = (window_start_base - chrono::Duration::hours(1)).with_timezone(&chrono::Local);
    let end_time = (window_end_base + chrono::Duration::hours(2)).with_timezone(&chrono::Local);

    let mut call_id_roles: HashMap<String, String> = HashMap::new();
    // Track where each call_id came from, for diagnostics.
    let mut call_id_sources: HashMap<String, &'static str> = HashMap::new();
    // Default main call_id to "primary" if not overridden
    call_id_roles.insert(record.call_id.clone(), "primary".to_string());
    call_id_sources.insert(record.call_id.clone(), "default");

    // Load sip_leg_roles from DB metadata first (faster, no file I/O),
    // then fall back to the CDR JSON file.
    let mut sip_leg_roles_source = "default_only";
    let mut cdr_loaded = false;
    let mut sip_leg_roles_loaded = false;
    if let Some(ref meta) = record.metadata {
        if let Some(meta_map) = meta.as_object() {
            if let Some(json_str) = meta_map.get("sip_leg_roles").and_then(|v| v.as_str()) {
                if let Ok(roles) = serde_json::from_str::<HashMap<String, String>>(json_str) {
                    for (cid, role) in roles {
                        call_id_roles.insert(cid.clone(), role);
                        call_id_sources.insert(cid, "db_metadata");
                    }
                    sip_leg_roles_loaded = true;
                    sip_leg_roles_source = "db_metadata";
                }
            }
        }
    }

    if !sip_leg_roles_loaded {
        let cdr_data = load_cdr_data(&state, &record).await;
        if let Some(cdr) = &cdr_data {
            cdr_loaded = true;
            for (cid, role) in &cdr.record.sip_leg_roles {
                call_id_roles.insert(cid.clone(), role.clone());
                call_id_sources.insert(cid.clone(), "cdr_file");
            }
            sip_leg_roles_source = "cdr_file";
        }
    }

    // Session scope: fold in every sibling CDR's own legs so the transfer /
    // queue-dispatch / cluster-hop Call-IDs are queried alongside the
    // primary's. The primary's own map wins on conflicts (insert-if-absent).
    if session_scope {
        for leg in &session_legs {
            if call_id_roles.contains_key(&leg.call_id) {
                continue;
            }
            call_id_roles.insert(leg.call_id.clone(), leg_role(leg).to_string());
            call_id_sources.insert(leg.call_id.clone(), "session_leg");
        }
        sip_leg_roles_source = "session_merged";
    }

    let mut archived_flow = Vec::new();
    let mut archived_ids = HashSet::new();
    let mut malformed_lines = 0;
    if session_scope && query.detail {
        // Completed signaling is shared in archives; instance-local stores are not shared.
        for leg in std::iter::once(record).chain(session_legs.iter().filter(|leg| leg.id != record.id)) {
            if let Some(archived) = read_record_archived_flow(&state, leg, true).await {
                let mut archived = match archived {
                    Ok(flow) => flow,
                    Err(response) => return response,
                };
                malformed_lines += archived["diagnostics"]["malformed_lines"].as_u64().unwrap_or(0);
                if let Some(flow) = archived["flow"].as_array_mut() {
                    for item in flow.drain(..) {
                        if let Some(cid) = item["call_id"].as_str() {
                            archived_ids.insert(cid.to_string());
                        }
                        archived_flow.push(item);
                    }
                }
            }
        }
    }

    let mut flow_items = Vec::new();
    let mut rtp_streams = Vec::new();
    let mut legs_diag: Vec<Value> = Vec::new();

    for (cid, role) in &call_id_roles {
        let source = call_id_sources.get(cid).copied().unwrap_or("default");
        let mut sip_msg_count: usize = 0;
        let mut rtp_stream_count: usize = 0;
        let mut leg_error: Option<String> = None;

        if query.detail && !archived_ids.contains(cid) {
            // Flush first (bounded) so a query issued right after a call
            // ends sees the tail messages still in the write pipeline.
            if query.flush_enabled() {
                crate::callrecord::sipflow::flush_with_deadline(sipflow).await;
            }
            match backend.query_flow(cid, start_time, end_time).await {
                Ok(items) => {
                    sip_msg_count = items.len();
                    for item in items {
                        flow_items.push((item, role.clone(), cid.clone()));
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    warn!(record_id = record.id, call_id = %cid, "failed to query sip flow for leg: {}", err);
                    leg_error = Some(msg);
                }
            }
        } else if query.detail {
            sip_msg_count = archived_flow.iter().filter(|item| item["call_id"] == *cid).count();
        }

        match backend.query_media_stats(cid, start_time, end_time).await {
            Ok(stats) => {
                rtp_stream_count = stats.len();
                for stat in stats {
                    let src_addr = if stat.src.is_empty() {
                        format!("Leg {}", stat.leg)
                    } else {
                        stat.src
                    };
                    rtp_streams.push(json!({
                        "role": match stat.leg {
                            0 => "caller",
                            1 => "callee",
                            _ => role.as_str(),
                        },
                        "leg": stat.leg,
                        "src_addr": src_addr,
                        "dst_addr": "RTP",
                        "packet_count": stat.packet_count,
                        "lost_packets": stat.lost_packets,
                        "expected_packets": stat.expected_packets,
                        "loss_percent": stat.loss_percent,
                        "jitter_ms": stat.jitter_ms,
                        "ssrc": stat.ssrc,
                        "ssrc_hex": stat.ssrc.map(|ssrc| format!("0x{ssrc:08x}")),
                        "payload_type": stat.payload_type,
                        "clock_rate": stat.clock_rate,
                    }));
                }
            }
            Err(err) => {
                let msg = err.to_string();
                warn!(record_id = record.id, call_id = %cid, "failed to query media stats for leg: {}", err);
                leg_error = Some(msg);
            }
        }

        legs_diag.push(json!({
            "call_id": cid,
            "role": role,
            "source": source,
            "sip_msg_count": sip_msg_count,
            "rtp_stream_count": rtp_stream_count,
            "error": leg_error,
        }));
    }

    let total_rtp_streams = rtp_streams.len();

    let mut response = json!({
        "call_id": record.call_id,
        "start_time": record.started_at,
        "status": "success",
        "flow": [],
        "rtp_streams": rtp_streams,
    });

    if query.detail {
        let mut flow_json = archived_flow;

        for (item, role, cid) in flow_items {
            let raw_message = String::from_utf8_lossy(&item.payload).to_string();
            flow_json.push(json!({
                "timestamp": item.timestamp,
                "seq": item.seq,
                "msg_type": "Sip",
                "src_addr": item.src_addr,
                "dst_addr": item.dst_addr,
                "raw_message": raw_message,
                "role": role,
                "call_id": cid,
            }));
        }

        flow_json.sort_by(|a, b| {
            let timestamp = |item: &Value| item["timestamp"].as_f64().unwrap_or(0.0);
            timestamp(a).partial_cmp(&timestamp(b)).unwrap_or(std::cmp::Ordering::Equal)
        });
        response["flow"] = Value::Array(flow_json);
    }

    let total_sip_msgs = response["flow"].as_array().map(|f| f.len()).unwrap_or(0);

    response["diagnostics"] = json!({
        "backend_configured": true,
        "backend_type": backend.kind(),
        "detail_requested": query.detail,
        "scope": if session_scope { "session" } else { "leg" },
        "session_id": record.session_id,
        "time_window": {
            "start": start_time.to_rfc3339(),
            "end": end_time.to_rfc3339(),
            "base": if session_scope { "session_legs" } else { "created_at" },
            "before_secs": 3600,
            "after_secs": 7200,
        },
        "sip_leg_roles_source": sip_leg_roles_source,
        "cdr_loaded": cdr_loaded,
        "sip_dropped_count": sipflow.dropped_count(),
        "malformed_lines": malformed_lines,
        "total_sip_msgs": total_sip_msgs,
        "total_rtp_streams": total_rtp_streams,
        "legs": legs_diag,
    });

    Json(response).into_response()
}

/// Every CDR row of the logical call that a session-scope sip-flow query must
/// cover: all rows sharing the record's `session_id`, plus the root row that
/// predates the `session_id` column (`call_id` equals the session key).
async fn load_session_leg_records(
    db: &DatabaseConnection,
    record: &CallRecordModel,
) -> Vec<CallRecordModel> {
    load_session_leg_records_limited(db, record, None).await
}

async fn load_session_leg_records_limited(
    db: &DatabaseConnection,
    record: &CallRecordModel,
    limit: Option<u64>,
) -> Vec<CallRecordModel> {
    let session_key = record
        .session_id
        .clone()
        .unwrap_or_else(|| record.call_id.clone());
    let mut session_match = Condition::any();
    session_match = session_match.add(CallRecordColumn::SessionId.eq(session_key.clone()));
    session_match = session_match.add(CallRecordColumn::CallId.eq(session_key));
    let mut query = CallRecordEntity::find()
        .filter(session_match)
        .order_by_asc(CallRecordColumn::StartedAt);
    if let Some(limit) = limit {
        query = query.limit(limit);
    }
    match query.all(db).await {
        Ok(rows) => rows,
        Err(err) => {
            warn!(
                call_id = %record.call_id,
                "failed to load session legs for session-scope sip flow: {}",
                err
            );
            Vec::new()
        }
    }
}

/// CDR count per logical call for one page of (primary) rows. Counts every
/// row whose `session_id` matches a page session key, plus legacy root rows
/// (`session_id` NULL) matched through `call_id`. Includes the primary row
/// itself, so a plain single-leg call counts 1.
async fn count_session_legs(
    db: &DatabaseConnection,
    records: &[CallRecordModel],
) -> HashMap<String, i64> {
    let mut keys: Vec<String> = records
        .iter()
        .map(|record| {
            record
                .session_id
                .clone()
                .unwrap_or_else(|| record.call_id.clone())
        })
        .collect();
    keys.sort();
    keys.dedup();
    if keys.is_empty() {
        return HashMap::new();
    }

    let mut condition = Condition::any();
    condition = condition.add(CallRecordColumn::SessionId.is_in(keys.clone()));
    condition = condition.add(CallRecordColumn::CallId.is_in(keys));
    let rows = match CallRecordEntity::find().filter(condition).all(db).await {
        Ok(rows) => rows,
        Err(err) => {
            warn!("failed to count session legs for call record list: {}", err);
            return HashMap::new();
        }
    };

    let mut counts: HashMap<String, i64> = HashMap::new();
    for row in rows {
        let key = row.session_id.unwrap_or_else(|| row.call_id.clone());
        *counts.entry(key).or_insert(0) += 1;
    }
    counts
}

/// Maps trusted, addon-owned leg metadata to the recording UUID assigned by its owner.
#[derive(Clone, Copy)]
pub struct DeliveredRecordingId(pub fn(&Value) -> Option<&str>);

fn delivered_segment<'a>(state: &ConsoleState, leg: &'a CallRecordModel) -> Option<&'a str> {
    if leg_role(leg) != "child"
        || leg
            .recording_url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty())
    {
        return None;
    }
    let resolver = state.get_addon_state::<DeliveredRecordingId>()?;
    (resolver.0)(leg.metadata.as_ref()?)
}

fn uploaded_segment_url<'a>(owner: &'a CallRecordModel, id: &str) -> Option<&'a str> {
    use crate::callrecord::recording_upload::recording_trace_codes::{RETRY_SUCCEEDED, UPLOADED};

    let metadata = owner.metadata.as_ref()?;
    let segment = metadata
        .get("recording_segments")?
        .as_array()?
        .iter()
        .find(|segment| segment["uniqueId"].as_str() == Some(id))?;
    let path = segment.get("path")?.as_str().filter(|s| !s.is_empty())?;
    metadata
        .get("trace")?
        .as_array()?
        .iter()
        .rev()
        .find_map(|event| {
            let detail = &event["detail"];
            if matches!(event["code"].as_str(), Some(UPLOADED | RETRY_SUCCEEDED))
                && detail["path"].as_str() == Some(path)
            {
                return detail["url"]
                    .as_str()
                    .filter(|url| url.starts_with("https://") || url.starts_with("http://"));
            }
            None
        })
}

fn with_delivered_recording<'a>(
    state: &ConsoleState,
    leg: &'a CallRecordModel,
    root: Option<&CallRecordModel>,
) -> std::borrow::Cow<'a, CallRecordModel> {
    let mut result = std::borrow::Cow::Borrowed(leg);
    if let Some(id) = delivered_segment(state, leg)
        && let Some(root) = root
        && leg.session_id.as_deref() == Some(root.call_id.as_str())
        && let Some(url) = uploaded_segment_url(root, id)
    {
        result.to_mut().recording_url = Some(url.to_owned());
    }
    result
}

async fn stream_call_recording(
    AxumPath(pk): AxumPath<i64>,
    Query(query): Query<RecordingPlaybackQuery>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_): AuthRequired,
    headers: HeaderMap,
) -> Response {
    let stream_leg = match parse_recording_stream_selector(query.stream.as_deref()) {
        Ok(selection) => selection,
        Err(message) => {
            return bad_request(
                json!({
                    "message": message,
                    "allowed": ["A", "B", "mixed", "caller", "callee"],
                })
                .to_string(),
            );
        }
    };

    let db = state.db();
    let record = find_or_404!(CallRecordEntity, pk, db, "Call record");

    let cdr_data = load_cdr_data(&state, &record).await;
    // A `?segment=` selector pins the playback to one recording segment of a
    // segmented call (unique_id / track_id). A missing match must 404 rather
    // than silently falling back to another segment or the whole-call
    // SipFlow rendition.
    let requested_segment = query
        .segment
        .as_deref()
        .map(str::trim)
        .filter(|selector| !selector.is_empty());
    let recording_path = match requested_segment {
        Some(id) => select_recording_segment_path(&record, cdr_data.as_ref(), Some(id)),
        None => select_recording_path(&record, cdr_data.as_ref()),
    };
    if recording_path.is_none() {
        // Uploaded files contain the complete recording. Keep explicit channel selection local.
        if query.stream.is_none() || stream_leg.is_none() {
            let mut url = requested_segment
                .and_then(|id| uploaded_segment_url(&record, id))
                .map(str::to_owned);
            if url.is_none()
                && let Some(id) = delivered_segment(&state, &record)
                && requested_segment.is_none_or(|selector| selector == id)
                && let Some(session) = &record.session_id
            {
                match CallRecordEntity::find()
                    .filter(CallRecordColumn::CallId.eq(session))
                    .one(db)
                    .await
                {
                    Ok(Some(root)) if leg_role(&root) == "primary" => {
                        url = uploaded_segment_url(&root, id).map(str::to_owned);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        return internal_error(format!("Failed to load recording owner: {err}"));
                    }
                }
            }
            if let Some(url) = url {
                let url = presign_artifact_url(&state, &url).await.unwrap_or(url);
                if let Ok(location) = HeaderValue::from_str(&url) {
                    return (
                        StatusCode::TEMPORARY_REDIRECT,
                        [(http::header::LOCATION, location)],
                    )
                        .into_response();
                }
            }
        }
        if let Some(selector) = requested_segment {
            return (
                StatusCode::NOT_FOUND,
                [(http::header::CACHE_CONTROL, "no-store")],
                Json(json!({"message": "Recording segment not found", "segment": selector})),
            )
                .into_response();
        }
    }

    // Try to stream from file first
    if let Some(ref path) = recording_path
        && let Ok(meta) = tokio::fs::metadata(path).await
        && meta.is_file()
        && meta.len() > 0
    {
        // Handle stream selection (A=caller/left, B=callee/right, mixed=full stereo)
        // for file-based recordings (non-sipflow).
        if let Some(stream) = stream_leg
            && let Ok(channel_data) = extract_channel_from_wav(path, stream)
        {
            return Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "audio/wav")
                .header(http::header::CONTENT_LENGTH, channel_data.len())
                .header("x-available-streams", "A,B,mixed")
                .header(
                    http::header::CONTENT_DISPOSITION,
                    "inline; filename=\"recording.wav\"",
                )
                .body(Body::from(channel_data))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        // Fall through for mixed stream, non-WAV files, or extraction failure
        return stream_file_with_range(path, meta.len(), &headers).await;
    }

    // Fallback: Try to get recording from sipflow backend
    if let Some(server) = state.sip_server()
        && let Some(sipflow) = &server.sip_flow
        && let Some(backend) = sipflow.backend()
    {
        let call_time = record.created_at;
        let start_time = (call_time - chrono::Duration::hours(1)).with_timezone(&chrono::Local);
        let end_time = (call_time + chrono::Duration::hours(2)).with_timezone(&chrono::Local);

        crate::callrecord::sipflow::flush_with_deadline(sipflow).await;

        let wav_result: Result<tempfile::NamedTempFile, _> = backend
            .generate_wav_file(&record.call_id, start_time, end_time, stream_leg)
            .await;

        if let Ok(temp_file) = wav_result {
            let temp_path = temp_file.path().to_owned();
            let file_len = match tokio::fs::metadata(&temp_path).await {
                Ok(m) => m.len(),
                Err(_) => 0,
            };

            if file_len <= 44 {
                return Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .header(http::header::CACHE_CONTROL, "no-store")
                    .header(http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "message": "Recording is not ready" }).to_string(),
                    ))
                    .unwrap_or_else(|_| StatusCode::NOT_FOUND.into_response());
            }

            let mut header_buf = [0u8; 4];
            if let Ok(mut f) = tokio::fs::File::open(&temp_path).await {
                let _ = f.seek(std::io::SeekFrom::Start(40)).await;
                let _ = f.read_exact(&mut header_buf).await;
            }
            let data_size = u32::from_le_bytes(header_buf);
            if record.duration_secs > 1 && data_size <= 1280 {
                return Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .header(http::header::CACHE_CONTROL, "no-store")
                    .header(http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "message": "Recording is not ready" }).to_string(),
                    ))
                    .unwrap_or_else(|_| StatusCode::NOT_FOUND.into_response());
            }

            let tmp_path = temp_file.into_temp_path();
            let path_str = tmp_path.to_string_lossy().to_string();
            let response = stream_file_with_range(&path_str, file_len, &headers).await;
            let _ = tokio::fs::remove_file(&path_str).await;
            drop(tmp_path);
            return response;
        }
    }

    (
        StatusCode::NOT_FOUND,
        [(http::header::CACHE_CONTROL, "no-store")],
        Json(json!({ "message": "Recording not found" })),
    )
        .into_response()
}

async fn stream_file_with_range(
    recording_path: &str,
    file_len: u64,
    headers: &HeaderMap,
) -> Response {
    let range_header = headers
        .get(http::header::RANGE)
        .and_then(|value| value.to_str().ok());
    let (status, start, end) =
        match range_header.and_then(|value| parse_range_header(value, file_len)) {
            Some((start, end)) => (StatusCode::PARTIAL_CONTENT, start, end),
            None if range_header.is_some() => {
                let mut response = Response::new(Body::empty());
                *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                response.headers_mut().insert(
                    http::header::CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes */{}", file_len))
                        .unwrap_or_else(|_| HeaderValue::from_static("bytes */0")),
                );
                return response;
            }
            _ => (StatusCode::OK, 0, file_len.saturating_sub(1)),
        };

    let mut file = match tokio::fs::File::open(&recording_path).await {
        Ok(file) => file,
        Err(err) => {
            warn!(path = %recording_path, "failed to open recording file: {}", err);
            return internal_error(format!("Failed to open recording file: {}", err));
        }
    };

    if start > 0
        && let Err(err) = file.seek(std::io::SeekFrom::Start(start)).await
    {
        warn!(path = %recording_path, "failed to seek recording file: {}", err);
        return internal_error(format!("Failed to read recording file: {}", err));
    }

    let bytes_to_send = end.saturating_sub(start) + 1;
    let stream = ReaderStream::new(file.take(bytes_to_send));

    let body = Body::from_stream(stream);
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers_mut = response.headers_mut();
    headers_mut.insert(
        http::header::ACCEPT_RANGES,
        HeaderValue::from_static("bytes"),
    );
    headers_mut.insert(
        http::header::CONTENT_LENGTH,
        HeaderValue::from_str(&bytes_to_send.to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
    );

    if status == StatusCode::PARTIAL_CONTENT {
        headers_mut.insert(
            http::header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {}-{}/{}", start, end, file_len))
                .unwrap_or_else(|_| HeaderValue::from_static("bytes */0")),
        );
    }

    let file_name = Path::new(&recording_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("recording");
    let mime = guess_audio_mime(file_name);
    let safe_file_name = crate::utils::sanitize_header_value(file_name);
    if let Ok(mime_value) = HeaderValue::from_str(mime) {
        headers_mut.insert(http::header::CONTENT_TYPE, mime_value);
    }

    if let Ok(disposition) =
        HeaderValue::from_str(&format!("inline; filename=\"{}\"", safe_file_name))
    {
        headers_mut.insert(http::header::CONTENT_DISPOSITION, disposition);
    }

    response
}

fn parse_range_header(range: &str, file_len: u64) -> Option<(u64, u64)> {
    let value = range.strip_prefix("bytes=")?;
    let range_value = value.split(',').next()?.trim();
    if range_value.is_empty() {
        return None;
    }

    let mut parts = range_value.splitn(2, '-');
    let start_part = parts.next().unwrap_or("");
    let end_part = parts.next().unwrap_or("");

    if start_part.is_empty() {
        let suffix_len = end_part.parse::<u64>().ok()?;
        if suffix_len == 0 {
            return None;
        }
        if suffix_len >= file_len {
            return Some((0, file_len.saturating_sub(1)));
        }
        let start_pos = file_len - suffix_len;
        return Some((start_pos, file_len.saturating_sub(1)));
    }

    let start_pos = start_part.parse::<u64>().ok()?;
    if start_pos >= file_len {
        return None;
    }

    if end_part.is_empty() {
        return Some((start_pos, file_len.saturating_sub(1)));
    }

    let end_pos = end_part.parse::<u64>().ok()?;
    if end_pos < start_pos || end_pos >= file_len {
        return None;
    }

    Some((start_pos, end_pos))
}

async fn page_call_records(
    State(state): State<Arc<ConsoleState>>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
) -> Response {
    let filters = match load_filters(state.db()).await {
        Ok(filters) => filters,
        Err(err) => {
            warn!("failed to load call record filters: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": format!("Failed to load call records: {}", err) })),
            )
                .into_response();
        }
    };

    let current_user = state.build_current_user_ctx(&user).await;

    state.render_with_headers(
        "console/call_records.html",
        json!({
            "nav_active": "call-records",
            "base_path": state.base_path(),
            "daily_cdr": state.daily_cdr().is_some(),
            "filter_options": filters,
            "list_url": state.url_for("/call-records"),
            "page_size_options": vec![10, 25, 50],
            "current_user": current_user,
        }),
        &headers,
    )
}

async fn query_call_records(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_): AuthRequired,
    Json(payload): Json<forms::ListQuery<QueryCallRecordFilters>>,
) -> Response {
    // A request without a filters object is an empty one, so that the
    // default window below applies to it as well (GET without parameters).
    let mut filters = payload.filters.clone().unwrap_or_default();
    let cdb = match filtered_cdr_db(&state, &mut filters).await {
        Ok(db) => db,
        Err(response) => return response,
    };
    let filters = Some(filters);
    let rdb = state.db();
    let candidates = query_candidates(&state, &filters).await;
    let condition = build_condition(
        &filters,
        &candidates,
        cdb.get_database_backend(),
        Some(LIST_WINDOW_DAYS),
    );
    // Said to the client whenever the window above was not requested, so a
    // caller that meant the whole history can see which start date to send.
    let default_date_from = filters
        .as_ref()
        .and_then(|f| default_started_at_bound(f, Some(LIST_WINDOW_DAYS)))
        .map(|from| from.format("%Y-%m-%d").to_string());

    let mut selector = CallRecordEntity::find().filter(condition.clone());

    let sort_key = payload.sort.as_deref().unwrap_or("started_at_desc");
    match sort_key {
        "started_at_asc" => {
            selector = selector.order_by(CallRecordColumn::StartedAt, Order::Asc);
        }
        "duration_desc" => {
            selector = selector.order_by(CallRecordColumn::DurationSecs, Order::Desc);
        }
        "duration_asc" => {
            selector = selector.order_by(CallRecordColumn::DurationSecs, Order::Asc);
        }
        _ => {
            selector = selector.order_by(CallRecordColumn::StartedAt, Order::Desc);
        }
    }
    selector = selector.order_by(CallRecordColumn::Id, Order::Desc);

    let (summary, pagination) =
        match summary_and_page(&cdb, selector, condition, &payload).await {
            Ok(page) => page,
            Err(err) => {
                warn!("failed to load the call record page and summary: {}", err);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "message": err.to_string() })),
                )
                    .into_response();
            }
        };
    // One batched decipher + mask for the whole page before any rendering
    // (per-row payload builders then see plaintext and skip the cipher).
    let mut pagination = pagination;
    decipher_and_mask_record_views(&state, &mut pagination.items).await;

    let related = match load_related_context(&rdb, &pagination.items).await {
        Ok(related) => related,
        Err(err) => {
            warn!("failed to load related data for call records: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": err.to_string() })),
            )
                .into_response();
        }
    };

    let mut inline_recordings: Vec<Option<String>> = Vec::with_capacity(pagination.items.len());
    for record in &pagination.items {
        let has_recording_url = record
            .recording_url
            .as_ref()
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        if has_recording_url {
            inline_recordings.push(None);
            continue;
        }

        let inline_url = match load_cdr_data(&state, record).await {
            Some(cdr_data) => select_recording_path(record, Some(&cdr_data))
                .map(|_| state.url_for(&format!("/call-records/{}/recording", record.id))),
            None => None,
        };

        inline_recordings.push(inline_url);
    }

    let mut items: Vec<Value> = Vec::with_capacity(pagination.items.len());
    for (record, inline) in pagination.items.iter().zip(inline_recordings.iter()) {
        items.push(build_record_payload_prepared(record, &related, &state, inline.as_deref()).await);
    }

    // Related-leg counts for the page's logical calls: powers the "N legs"
    // badge in the list UI so a multi-leg (queued / transferred) call is
    // recognizable before opening its detail page.
    let leg_counts = count_session_legs(&cdb, &pagination.items).await;
    for (record, item) in pagination.items.iter().zip(items.iter_mut()) {
        let session_key = record
            .session_id
            .clone()
            .unwrap_or_else(|| record.call_id.clone());
        if let Some(count) = leg_counts.get(&session_key) {
            item["leg_count"] = json!(count);
        }
    }

    Json(json!({
        "page": pagination.current_page,
        "per_page": pagination.per_page,
        "total_pages": pagination.total_pages,
        "total_items": pagination.total_items,
        "items": items,
        "summary": summary,
        "default_date_from": default_date_from,
    }))
    .into_response()
}

/// One page of the list together with its summary. The summary's `total` is
/// the page total, so a request reads its rows once for both; the list used
/// to count, fetch the page and then aggregate the same condition.
async fn summary_and_page(
    cdb: &DatabaseConnection,
    selector: sea_orm::Select<CallRecordEntity>,
    condition: Condition,
    payload: &forms::ListQuery<QueryCallRecordFilters>,
) -> Result<(Value, forms::Pagination<CallRecordModel>), DbErr> {
    let summary = build_summary(cdb, condition).await?;
    let total_items = summary.get("total").and_then(Value::as_u64).unwrap_or(0);
    let pagination = forms::paginate_with_total(
        selector.paginate(cdb, payload.normalize().1),
        payload,
        total_items,
    )
    .await?;
    Ok((summary, pagination))
}

#[derive(Deserialize)]
struct CallRecordDetailQuery {
    by: Option<String>,
}

async fn page_call_record_detail(
    AxumPath(id_param): AxumPath<String>,
    State(state): State<Arc<ConsoleState>>,
    Query(query): Query<CallRecordDetailQuery>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
) -> Response {
    let db = state.db();
    let row_id = if query.by.as_deref() == Some("call_id") {
        None
    } else {
        id_param.parse::<i64>().ok()
    };
    let model_result = if let Some(pk) = row_id {
        CallRecordEntity::find_by_id(pk).one(db).await
    } else {
        CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq(&id_param))
            .one(db)
            .await
    };

    let model = match model_result {
        Ok(Some(model)) => model,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "message": "Call record not found" })),
            )
                .into_response();
        }
        Err(err) => {
            warn!("failed to load call record '{}': {}", id_param, err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": err.to_string() })),
            )
                .into_response();
        }
    };

    let related = match load_related_context(db, std::slice::from_ref(&model)).await {
        Ok(related) => related,
        Err(err) => {
            warn!(
                "failed to load related data for call record '{}': {}",
                id_param, err
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": err.to_string() })),
            )
                .into_response();
        }
    };

    let cdr_data = load_cdr_data(&state, &model).await;

    // Sibling CDR legs of the same logical call: everything whose
    // `session_id` matches this record's logical call, excluding the record
    // itself. Resolving by `session_id` (falling back to `call_id` for root
    // rows) keeps queue-dispatch / REFER-transfer / cluster-hop legs visible
    // on the detail page of the primary CDR.
    let session_key = model
        .session_id
        .clone()
        .unwrap_or_else(|| model.call_id.clone());
    let child_legs = match CallRecordEntity::find()
        .filter(CallRecordColumn::SessionId.eq(session_key.clone()))
        .filter(CallRecordColumn::CallId.ne(model.call_id.clone()))
        .order_by_asc(CallRecordColumn::StartedAt)
        .all(db)
        .await
    {
        Ok(legs) => legs,
        Err(err) => {
            warn!(
                "failed to load child legs for call record '{}': {}",
                id_param, err
            );
            Vec::new()
        }
    };

    let payload =
        build_detail_payload(&model, &related, &state, cdr_data.as_ref(), &child_legs).await;
    let current_user = state.build_current_user_ctx(&user).await;

    state.render_with_headers(
        "console/call_record_detail.html",
        json!({
            "nav_active": "call-records",
            "page_title": format!("Call record · {}", model.id),
            "call_id": model.call_id,
            "call_data": serde_json::to_string(&payload).unwrap_or_default(),

            "addon_scripts": state.get_injected_scripts(&format!("{}/call-records/{}", state.base_path(), model.id)),
            "current_user": current_user,
        }),
        &headers,
    )
}

async fn update_call_record(
    AxumPath(pk): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_user): AuthRequired,
    Json(payload): Json<UpdateCallRecordPayload>,
) -> Response {
    if payload.tags.is_none() && payload.note.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "message": "No updates supplied" })),
        )
            .into_response();
    }

    let db = state.db();
    let mut record =
        crate::console::config_helpers::find_or_404!(CallRecordEntity, pk, db, "Call record");

    let mut active: CallRecordActiveModel = record.clone().into();
    let mut changed = false;

    if let Some(tags_input) = payload.tags.as_ref() {
        let normalized = normalize_string_list(Some(tags_input));
        let new_tags_value = if normalized.is_empty() {
            None
        } else {
            Some(Value::Array(
                normalized
                    .iter()
                    .map(|value| Value::String(value.clone()))
                    .collect(),
            ))
        };
        let tags_changed = match (&record.tags, &new_tags_value) {
            (None, None) => false,
            (Some(old), Some(new)) => old != new,
            _ => true,
        };
        if tags_changed {
            active.tags = Set(new_tags_value.clone());
            record.tags = new_tags_value;
            changed = true;
        }
    }

    let notes_payload = if let Some(note) = &payload.note {
        let new_text = note.text.as_deref().unwrap_or("").to_string();
        let existing_text = record
            .metadata
            .as_ref()
            .and_then(|m| m.get("call_notes"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if new_text != existing_text {
            let mut merged = match record.metadata.take() {
                Some(Value::Object(map)) => map,
                _ => serde_json::Map::new(),
            };
            merged.insert("call_notes".into(), Value::String(new_text.clone()));
            active.metadata = Set(Some(Value::Object(merged)));
            changed = true;
        }
        Some(json!({
            "text": new_text,
            "updated_at": Utc::now(),
            "updated_by": Value::Null,
        }))
    } else {
        None
    };

    if !changed {
        let response = json!({
            "status": "noop",
            "record": {
                "id": record.id,
                "tags": extract_tags(&record.tags),
            },
            "notes": notes_payload.unwrap_or(Value::Null),
        });
        return Json(response).into_response();
    }

    active.updated_at = Set(Utc::now());
    let updated_record = match active.update(db).await {
        Ok(model) => model,
        Err(err) => {
            warn!(call_record_id = pk, "failed to update call record: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": format!("Failed to update call record: {}", err) })),
            )
                .into_response();
        }
    };

    let response = json!({
        "status": "ok",
        "record": {
            "id": updated_record.id,
            "tags": extract_tags(&updated_record.tags),
        },
        "notes": notes_payload.unwrap_or(Value::Null),
    });
    Json(response).into_response()
}

async fn delete_call_record(
    AxumPath(pk): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "cdr", "delete").await {
        return resp;
    }
    match CallRecordEntity::delete_by_id(pk).exec(state.db()).await {
        Ok(result) => {
            if result.rows_affected == 0 {
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "message": "Call record not found" })),
                )
                    .into_response()
            } else {
                StatusCode::NO_CONTENT.into_response()
            }
        }
        Err(err) => {
            warn!("failed to delete call record '{}': {}", pk, err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": err.to_string() })),
            )
                .into_response()
        }
    }
}

async fn load_filters(db: &DatabaseConnection) -> Result<Value, DbErr> {
    let departments: Vec<Value> = DepartmentEntity::find()
        .order_by_asc(DepartmentColumn::Name)
        .all(db)
        .await?
        .into_iter()
        .map(|dept| json!({ "id": dept.id, "name": dept.name }))
        .collect();

    let sip_trunks: Vec<Value> = SipTrunkEntity::find()
        .order_by_asc(SipTrunkColumn::Name)
        .all(db)
        .await?
        .into_iter()
        .map(|trunk| {
            json!({
                "id": trunk.id,
                "name": trunk.name,
                "display_name": trunk.display_name,
            })
        })
        .collect();

    Ok(json!({
        "status": ["any", "completed", "missed", "failed"],
        "direction": ["any", "inbound", "outbound", "internal"],
        "departments": departments,
        "sip_trunks": sip_trunks,
        "tags": [],
    }))
}

/// Ciphertext candidates for the plaintext query terms, precomputed
/// asynchronously. Empty vectors (the default for every cipher without
/// deterministic encryption) keep the original query logic untouched.
#[derive(Default)]
struct QueryCandidates {
    q: Vec<String>,
    caller: Vec<String>,
    callee: Vec<String>,
}

/// Ask the cipher for the ciphertext forms of the active number filters so
/// exact matches keep working when numbers are stored encrypted
/// deterministically (key rotation yields several candidates; legacy
/// plaintext rows are still matched by the literal term).
async fn query_candidates(
    state: &ConsoleState,
    filters: &Option<QueryCallRecordFilters>,
) -> QueryCandidates {
    let mut out = QueryCandidates::default();
    let (Some(filters), Some(app)) = (filters, state.app_state()) else {
        return out;
    };
    let cipher = app.core.cipher.cdr.as_ref();
    if !cipher.is_enabled() {
        return out;
    }
    let term = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let mut terms = Vec::new();
    if let Some(q) = term(&filters.q) {
        terms.push(q);
    }
    if let Some(caller) = term(&filters.caller) {
        terms.push(caller);
    }
    if let Some(callee) = term(&filters.callee) {
        terms.push(callee);
    }
    let mut by_term = std::collections::HashMap::new();
    for value in &terms {
        if by_term.contains_key(value) {
            continue;
        }
        // A failing cipher leaves the plaintext match only: reads never
        // break because of crypto (the query also serves call-id terms).
        let candidates = cipher.encode_for_query(value).await.unwrap_or_else(|error| {
            warn!(%error, term = %value, "cipher could not encode a query term; matching plaintext rows only");
            Vec::new()
        });
        by_term.insert(value.clone(), candidates);
    }
    // The same number may sit in several filters: each keeps a copy of the
    // candidates (a `remove` handed them to the first filter and left the
    // others with the plaintext match alone).
    if let Some(q) = term(&filters.q) {
        out.q = by_term.get(&q).cloned().unwrap_or_default();
    }
    if let Some(caller) = term(&filters.caller) {
        out.caller = by_term.get(&caller).cloned().unwrap_or_default();
    }
    if let Some(callee) = term(&filters.callee) {
        out.callee = by_term.get(&callee).cloned().unwrap_or_default();
    }
    out
}

/// Exact match against deterministic ciphertext candidates. On MySQL, pair
/// `col IN (...)` (keeps index usage under `utf8mb4_unicode_ci`) with
/// `BINARY \`col\` IN (...)` so Base64 case sensitivity is enforced with zero
/// DDL. SQLite and PostgreSQL compare strings case-sensitively by default.
fn exact_cipher_match(
    column: CallRecordColumn,
    candidates: &[String],
    backend: sea_orm::DbBackend,
) -> Condition {
    use sea_orm::IdenStatic;
    use sea_orm::sea_query::Expr;

    let index_match = column.is_in(candidates.iter().cloned());
    if backend != sea_orm::DbBackend::MySql {
        return Condition::all().add(index_match);
    }
    let col_name = column.as_str();
    let slots = vec!["?"; candidates.len()].join(", ");
    let values: Vec<sea_orm::Value> = candidates.iter().cloned().map(Into::into).collect();
    Condition::all().add(index_match).add(Expr::cust_with_values(
        format!("BINARY `{col_name}` IN ({slots})"),
        values,
    ))
}

/// Days a list request reads when it names no start date and carries no
/// search term. The console page opens on the same range.
const LIST_WINDOW_DAYS: i64 = 7;

/// Days a `q` search reads when it names no start date.
const SEARCH_WINDOW_DAYS: i64 = 30;

/// Lower bound a request without a usable `date_from` gets on `started_at`,
/// or `None` when it names one. The window ends at `date_to` (end of that
/// day) or at now, so a request that only names an end date still reads the
/// days before it. A `q` search always reads the search window. Otherwise
/// `default_days` decides: the list passes its window, the CSV export passes
/// `None` and keeps the whole history (a silently truncated export would be
/// data loss). An unbounded list read the whole table twice per request
/// (2026-12-24 PRD slow log: COUNT and summary at 9.4s and 12.9s over
/// 414k rows).
fn default_started_at_bound(
    filters: &QueryCallRecordFilters,
    default_days: Option<i64>,
) -> Option<DateTime<Utc>> {
    if parse_date(filters.date_from.as_ref(), false).is_some() {
        return None;
    }
    let days = if filters.q.is_some() {
        SEARCH_WINDOW_DAYS
    } else {
        default_days?
    };
    Some(
        parse_date(filters.date_to.as_ref(), true).unwrap_or_else(Utc::now)
            - chrono::Duration::days(days),
    )
}

/// How a caller or callee filter compares the number column. The default
/// ("contains") is a leading-wildcard `LIKE`, which no index can serve and
/// which therefore scans the whole time range: the 2026-12-24 PRD slow log
/// has it at 5.0s for a page that returned nothing. An exact request is an
/// equality on the number indexes (`idx_rustpbx_call_records_from_number`,
/// `idx_rustpbx_call_records_to_number` and their `(started_at, number)`
/// pairs).
fn number_match(column: CallRecordColumn, number: &str, exact: bool) -> sea_orm::sea_query::SimpleExpr {
    if exact {
        column.eq(number)
    } else {
        column.like(format!("%{number}%"))
    }
}

fn build_condition(
    filters: &Option<QueryCallRecordFilters>,
    candidates: &QueryCandidates,
    backend: sea_orm::DbBackend,
    default_days: Option<i64>,
) -> Condition {
    use sea_orm::sea_query::{Expr, ExprTrait};
    let mut condition = Condition::all();

    // Logical-call view (default): only root-session CDRs, so a transferred
    // call lists once. `all_legs` opts into per-leg rows. `session_id` equals
    // `call_id` on the root row and is NULL on legacy rows.
    let include_all_legs = filters.as_ref().and_then(|f| f.all_legs).unwrap_or(false);
    if !include_all_legs {
        let mut primary_only = Condition::any();
        primary_only = primary_only.add(CallRecordColumn::SessionId.is_null());
        primary_only = primary_only.add(
            Expr::col((CallRecordEntity, CallRecordColumn::SessionId))
                .equals((CallRecordEntity, CallRecordColumn::CallId)),
        );
        condition = condition.add(primary_only);
    }

    if let Some(filters) = filters {
        if let Some(q_raw) = filters.q.as_ref() {
            let trimmed = q_raw.trim();
            if !trimmed.is_empty() {
                let mut q_condition = Condition::any();
                q_condition = q_condition.add(CallRecordColumn::CallId.eq(trimmed));
                q_condition = q_condition.add(CallRecordColumn::ToNumber.eq(trimmed));
                q_condition = q_condition.add(CallRecordColumn::FromNumber.eq(trimmed));
                if !candidates.q.is_empty() {
                    q_condition = q_condition.add(exact_cipher_match(
                        CallRecordColumn::ToNumber,
                        &candidates.q,
                        backend,
                    ));
                    q_condition = q_condition.add(exact_cipher_match(
                        CallRecordColumn::FromNumber,
                        &candidates.q,
                        backend,
                    ));
                }
                condition = condition.add(q_condition);
            }
        }

        if let Some(status_raw) = filters.status.as_ref() {
            let status_trimmed = status_raw.trim();
            if !status_trimmed.is_empty() && !equals_ignore_ascii_case(status_trimmed, "any") {
                condition = condition.add(CallRecordColumn::Status.eq(status_trimmed));
            }
        }

        if let Some(direction_raw) = filters.direction.as_ref() {
            let direction_trimmed = direction_raw.trim();
            if !direction_trimmed.is_empty() && !equals_ignore_ascii_case(direction_trimmed, "any")
            {
                condition = condition.add(CallRecordColumn::Direction.eq(direction_trimmed));
            }
        }

        if let Some(caller_raw) = filters.caller.as_ref() {
            let caller_trimmed = caller_raw.trim();
            if !caller_trimmed.is_empty() {
                let mut caller_condition = Condition::any();
                caller_condition = caller_condition.add(number_match(
                    CallRecordColumn::FromNumber,
                    caller_trimmed,
                    filters.caller_exact.unwrap_or(false),
                ));
                if !candidates.caller.is_empty() {
                    caller_condition = caller_condition.add(exact_cipher_match(
                        CallRecordColumn::FromNumber,
                        &candidates.caller,
                        backend,
                    ));
                }
                condition = condition.add(caller_condition);
            }
        }

        if let Some(callee_raw) = filters.callee.as_ref() {
            let callee_trimmed = callee_raw.trim();
            if !callee_trimmed.is_empty() {
                let mut callee_condition = Condition::any();
                callee_condition = callee_condition.add(number_match(
                    CallRecordColumn::ToNumber,
                    callee_trimmed,
                    filters.callee_exact.unwrap_or(false),
                ));
                if !candidates.callee.is_empty() {
                    callee_condition = callee_condition.add(exact_cipher_match(
                        CallRecordColumn::ToNumber,
                        &candidates.callee,
                        backend,
                    ));
                }
                condition = condition.add(callee_condition);
            }
        }

        let date_from = parse_date(filters.date_from.as_ref(), false);
        let date_to = parse_date(filters.date_to.as_ref(), true);

        // The requested start date, or else the window that
        // `default_started_at_bound` describes for a request naming none.
        let from = date_from.or_else(|| default_started_at_bound(filters, default_days));
        if let Some(from) = from {
            condition = condition.add(CallRecordColumn::StartedAt.gte(from));
        }

        if let Some(to) = date_to {
            condition = condition.add(CallRecordColumn::StartedAt.lte(to));
        }

        if filters.only_transcribed.unwrap_or(false) {
            condition = condition.add(CallRecordColumn::HasTranscript.eq(true));
        }

        let department_ids = normalize_i64_list(filters.department_ids.as_ref());
        if !department_ids.is_empty() {
            condition = condition.add(CallRecordColumn::DepartmentId.is_in(department_ids));
        }

        let sip_trunk_ids = normalize_i64_list(filters.sip_trunk_ids.as_ref());
        if !sip_trunk_ids.is_empty() {
            condition = condition.add(CallRecordColumn::SipTrunkId.is_in(sip_trunk_ids));
        }

        let outbound_sip_trunk_ids = normalize_i64_list(filters.outbound_sip_trunk_ids.as_ref());
        if !outbound_sip_trunk_ids.is_empty() {
            condition =
                condition.add(CallRecordColumn::OutboundSipTrunkId.is_in(outbound_sip_trunk_ids));
        }

        let tags = normalize_string_list(filters.tags.as_ref());
        if !tags.is_empty() {
            let mut any_tag = Condition::any();
            for tag in tags {
                let escaped = tag.replace('"', "\\\"");
                let pattern = format!("%\"{}\"%", escaped);
                any_tag = any_tag.add(CallRecordColumn::Tags.like(pattern));
            }
            condition = condition.add(any_tag);
        }
    }

    condition
}

fn parse_date(raw: Option<&String>, end_of_day: bool) -> Option<DateTime<Utc>> {
    let value = raw?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let date = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").ok()?;
    let naive = if end_of_day {
        date.and_hms_opt(23, 59, 59)?
    } else {
        date.and_hms_opt(0, 0, 0)?
    };
    Utc.from_local_datetime(&naive).single()
}

fn normalize_i64_list(input: Option<&Vec<i64>>) -> Vec<i64> {
    let mut values = input.cloned().unwrap_or_default();
    values.sort_unstable();
    values.dedup();
    values
}

fn normalize_string_list(input: Option<&Vec<String>>) -> Vec<String> {
    let mut values: Vec<String> = input
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect();
    values.sort();
    values.dedup();
    values
}

async fn load_related_context(
    db: &DatabaseConnection,
    records: &[CallRecordModel],
) -> Result<RelatedContext, DbErr> {
    let mut extension_ids = HashSet::new();
    let mut department_ids = HashSet::new();
    let mut sip_trunk_ids = HashSet::new();

    for record in records {
        if let Some(id) = record.extension_id {
            extension_ids.insert(id);
        }
        if let Some(id) = record.department_id {
            department_ids.insert(id);
        }
        if let Some(id) = record.sip_trunk_id {
            sip_trunk_ids.insert(id);
        }
        if let Some(id) = record.outbound_sip_trunk_id {
            sip_trunk_ids.insert(id); // Using the same sip_trunk_ids pool for query
        }
    }

    let extensions = if extension_ids.is_empty() {
        HashMap::new()
    } else {
        let ids: Vec<i64> = extension_ids.into_iter().collect();
        ExtensionEntity::find()
            .filter(crate::models::extension::Column::Id.is_in(ids.clone()))
            .all(db)
            .await?
            .into_iter()
            .map(|model| (model.id, model))
            .collect()
    };

    let departments = if department_ids.is_empty() {
        HashMap::new()
    } else {
        let ids: Vec<i64> = department_ids.into_iter().collect();
        DepartmentEntity::find()
            .filter(DepartmentColumn::Id.is_in(ids.clone()))
            .all(db)
            .await?
            .into_iter()
            .map(|model| (model.id, model))
            .collect()
    };

    let sip_trunks = if sip_trunk_ids.is_empty() {
        HashMap::new()
    } else {
        let ids: Vec<i64> = sip_trunk_ids.into_iter().collect();
        SipTrunkEntity::find()
            .filter(SipTrunkColumn::Id.is_in(ids.clone()))
            .all(db)
            .await?
            .into_iter()
            .map(|model| (model.id, model))
            .collect()
    };

    Ok(RelatedContext {
        extensions,
        departments,
        sip_trunks,
    })
}

struct RelatedContext {
    extensions: HashMap<i64, ExtensionModel>,
    departments: HashMap<i64, DepartmentModel>,
    sip_trunks: HashMap<i64, SipTrunkModel>,
}

fn resolve_cdr_storage(state: &ConsoleState) -> Option<CdrStorage> {
    let app = state.app_state()?;
    match storage::resolve_storage(app.config().callrecord.as_ref()) {
        Ok(storage) => storage,
        Err(err) => {
            warn!("failed to resolve call record storage: {}", err);
            None
        }
    }
}

pub struct CdrData {
    pub record: CallRecord,
    pub raw_content: String,
    pub cdr_path: String,
    pub storage: Option<CdrStorage>,
}

/// Decipher one row view (clone + batch decipher; identity → unchanged).
async fn decipher_and_mask_record_view(
    state: &ConsoleState,
    record: &CallRecordModel,
) -> CallRecordModel {
    let mut model = record.clone();
    decipher_and_mask_record_views(state, std::slice::from_mut(&mut model)).await;
    model
}

/// Decipher a page of row views through the process cipher (identity when
/// encryption is off).
async fn decipher_and_mask_record_views(state: &ConsoleState, records: &mut [CallRecordModel]) {
    let Some(app) = state.app_state() else {
        return;
    };
    crate::callrecord::decipher_call_record_models(records, app.core.cipher.cdr.as_ref()).await;
    if let Some(masker) = app.core.masking.as_ref() {
        crate::callrecord::mask_call_record_models(records, masker);
    }
}

#[cfg(test)]
async fn build_record_payload(
    record: &CallRecordModel,
    related: &RelatedContext,
    state: &ConsoleState,
    inline_recording_url: Option<&str>,
) -> Value {
    // Detail/list views must show plaintext numbers: decipher a local copy
    // (identity cipher → byte-identical clone).
    let record = decipher_and_mask_record_view(state, record).await;
    build_record_payload_prepared(&record, related, state, inline_recording_url).await
}

/// Render a record that was already batch-deciphered and masked by the caller
/// (e.g. `query_call_records` / `build_detail_payload`), avoiding a second
/// per-row cipher call even when an undecryptable envelope remains encoded.
async fn build_record_payload_prepared(
    record: &CallRecordModel,
    related: &RelatedContext,
    state: &ConsoleState,
    inline_recording_url: Option<&str>,
) -> Value {
    let tags = extract_tags(&record.tags);
    let extension_number = record
        .extension_id
        .and_then(|id| related.extensions.get(&id))
        .map(|ext| ext.extension.clone());
    let department_name = record
        .department_id
        .and_then(|id| related.departments.get(&id))
        .map(|dept| dept.name.clone());
    let sip_trunk_name = record
        .sip_trunk_id
        .and_then(|id| related.sip_trunks.get(&id))
        .map(|trunk| {
            trunk
                .display_name
                .clone()
                .unwrap_or_else(|| trunk.name.clone())
        });
    let sip_gateway = record
        .sip_gateway
        .clone()
        .or_else(|| sip_trunk_name.clone());
    let outbound_trunk_name = record
        .outbound_sip_trunk_id
        .and_then(|id| related.sip_trunks.get(&id))
        .map(|trunk| trunk.display_name.clone().unwrap_or(trunk.name.clone()))
        .or_else(|| metadata_string(record.metadata.as_ref(), OUTBOUND_TRUNK_NAME_KEY));

    let outbound_trunk_dest = metadata_string(record.metadata.as_ref(), OUTBOUND_TRUNK_DEST_KEY);

    // CC agent assignment + queue / skill-group attribution. The agent id
    // lives in metadata (written from session extensions by the reporter);
    // the queue column may be empty for CC skill-group calls, in which case
    // fall back to the metadata queue label/name.
    let agent_name = record
        .agent_name
        .clone()
        .or_else(|| metadata_string(record.metadata.as_ref(), "agent_name"));
    let agent_id = metadata_string(record.metadata.as_ref(), "agent_id")
        .or_else(|| metadata_string(record.metadata.as_ref(), "resolved_agent_id"));
    let skill_group = metadata_string(record.metadata.as_ref(), "skill_group_id");
    let queue = record
        .queue
        .clone()
        .or_else(|| metadata_string(record.metadata.as_ref(), "queue_label"))
        .or_else(|| metadata_string(record.metadata.as_ref(), "queue_name"));

    // The route rule matched during routing. `route_id` references
    // rustpbx_routes (None for config-file rules); the name comes from the
    // CDR metadata written by the reporter.
    let route_name = metadata_string(record.metadata.as_ref(), "route_name");

    let caller_uri = record.caller_uri.clone();
    let callee_uri = record.callee_uri.clone();

    let recording = build_recording_payload(state, record, inline_recording_url).await;
    let error = build_error_payload(record.metadata.as_ref());

    let rewrite_caller_original = record.rewrite_original_from.clone();
    let rewrite_caller_final = caller_uri.clone();
    let rewrite_callee_original = record.rewrite_original_to.clone();
    let rewrite_callee_final = callee_uri.clone();
    let rewrite_contact = Option::<String>::None;
    let rewrite_destination = Option::<String>::None;
    let status_code = Option::<u16>::None;
    let ring_time = metadata_string(record.metadata.as_ref(), "ring_time");
    let answer_time = metadata_string(record.metadata.as_ref(), "answer_time");
    let hangup_reason = Option::<String>::None;
    let hangup_messages = Vec::<Value>::new();
    let callrecord: CallRecord = record.clone().into();

    json!({
        "id": record.id,
        "call_id": record.call_id,
        "session_id": record.session_id,
        "leg_role": leg_role(record),
        "display_id": record.display_id,
        "direction": record.direction,
        "status": record.status,
        "from": record.from_number,
        "to": record.to_number,
        "caller_name": record.caller_name,
        "agent": agent_name,
        "agent_id": agent_id,
        "agent_extension": extension_number,
        "department": department_name,
        "queue": queue,
        "skill_group": skill_group,
        "caller_uri": caller_uri,
        "callee_uri": callee_uri,
        "sip_gateway": sip_gateway,
        "sip_trunk": sip_trunk_name,
        "outbound_trunk": outbound_trunk_name,
        "outbound_trunk_id": record.outbound_sip_trunk_id,
        "outbound_trunk_dest": outbound_trunk_dest,
        "route_id": record.route_id,
        "route_name": route_name,
        "self_ip": metadata_string(record.metadata.as_ref(), "self_ip"),
        "hostname": metadata_string(record.metadata.as_ref(), "hostname"),
        "tags": tags,
        "has_transcript": record.has_transcript,
        "transcript_status": record.transcript_status,
        "transcript_language": record.transcript_language,
        "duration_secs": record.duration_secs,
        "recording": recording,
        "started_at": callrecord.start_time.to_rfc3339(),
        "ring_time": ring_time,
        "answer_time": answer_time,
        "ended_at": record.ended_at.map(|_| callrecord.end_time.to_rfc3339()),
        "detail_url": state.url_for(&format!("/call-records/{}", record.id)),
        "status_code": status_code,
        "hangup_reason": hangup_reason,
        "hangup_messages": hangup_messages,
        "error": error,
        "rewrite": {
            "caller": {
                "original": rewrite_caller_original,
                "final": rewrite_caller_final,
            },
            "callee": {
                "original": rewrite_callee_original,
                "final": rewrite_callee_final,
            },
            "contact": rewrite_contact,
            "destination": rewrite_destination,
        },
    })
}

fn metadata_string(metadata: Option<&Value>, key: &str) -> Option<String> {
    metadata
        .and_then(|value| value.as_object())
        .and_then(|meta| meta.get(key))
        .and_then(|value| value.as_str())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Build the structured error payload for the record UI chip. Reads the/// standardized error fields written by the reporter into `metadata`, and
/// augments them with the catalog's `locale_key` / `remediation_key` (resolved
/// against the live [`CallErrRegistry`]) so templates can localize via `| t`.
///
/// Returns `Null` when no `error_code` is present (the template hides the chip
/// with `x-if`).
fn build_error_payload(metadata: Option<&Value>) -> Value {
    let Some(code) = metadata_string(metadata, "error_code") else {
        return Value::Null;
    };
    let app = metadata_string(metadata, "error_app");
    let severity = metadata_string(metadata, "error_severity");
    let message = metadata_string(metadata, "error_message");
    // Augment with catalog locale/remediation keys when the code is registered.
    let (locale_key, remediation_key) = match crate::call_errors::registry().find(&code) {
        Some(info) => (Some(info.locale_key), info.remediation_key),
        None => (None, None),
    };
    json!({
        "code": code,
        "app": app,
        "severity": severity,
        "message": message,
        "locale_key": locale_key,
        "remediation_key": remediation_key,
    })
}

/// Extract the call trace timeline from `metadata["trace"]` (a JSON array of
/// [`crate::call_errors::TraceEvent`] objects). Returns the array, or `Null`
/// when absent. Only surfaced on the detail page trace tab. Number-bearing
/// leaves (`detail.callee`, and any string leaf when display masking is on)
/// are masked here — UI display is the only place masking applies.
fn build_trace_payload(metadata: Option<&Value>, masker: Option<&rustpbx_crypto::masking::DefaultMasker>) -> Value {
    let mut trace = metadata
        .and_then(|value| value.as_object())
        .and_then(|meta| meta.get("trace"))
        .cloned()
        .unwrap_or(Value::Null);
    if let (Some(masker), Some(events)) = (masker, trace.as_array_mut()) {
        for event in events.iter_mut() {
            if let Some(detail) = event.get_mut("detail").and_then(|d| d.as_object_mut()) {
                if let Some(callee) = detail.get_mut("callee").and_then(|c| c.as_str()) {
                    let masked = masker.mask(callee);
                    detail.insert("callee".to_string(), Value::String(masked));
                }
            }
        }
    }
    trace
}

/// Lifetime applied to presigned URLs when the owning config section is
/// absent (should not happen in practice; kept as a safe fallback).
const FALLBACK_SIGNED_URL_EXPIRY_SECS: u64 = 86_400;

/// Rewrite a stored OSS/S3 object URL (`{endpoint}/{bucket}/{key}` or
/// `s3://{bucket}/{key}`) into a presigned download URL, so recordings and SIP-flow
/// remain accessible when the bucket is private. The signature is generated
/// on demand from the upload storage credentials and stays valid for the
/// configured `signed_url_expiry_secs` window (capped at 7 days by SigV4).
///
/// Returns `None` when no configured storage owns the URL or signing fails.
async fn presign_artifact_url(state: &ConsoleState, raw_url: &str) -> Option<String> {
    let app = state.app_state()?;
    let core = &app.core;

    // Resolve live storages + expiries from the late-bound upload runtimes so
    // hot-reloaded `[recording]` / `[sipflow.upload]` configs are honored.
    // Recording candidates cover the default bucket AND every
    // `[recording.sources.*]` per-source bucket, each presigned with its own
    // credentials.
    let mut candidates: Vec<(Storage, Duration)> = Vec::new();
    if let Some(recording) = core
        .recording_upload
        .as_ref()
        .and_then(|rt| rt.resolve_targets().ok().flatten())
    {
        let expiry = Duration::from_secs(recording.0.effective_signed_url_expiry_secs());
        for target in recording.1.s3_targets() {
            candidates.push((target.storage.clone(), expiry));
        }
    }
    if let Some(sipflow) = core.sipflow_upload.as_ref().and_then(|rt| {
        rt.resolve()
            .ok()
            .flatten()
            .and_then(|(policy, storage)| storage.map(|s| (s, policy.signed_url_expiry_secs())))
    }) {
        candidates.push((
            sipflow.0,
            Duration::from_secs(sipflow.1.unwrap_or(FALLBACK_SIGNED_URL_EXPIRY_SECS)),
        ));
    }

    for (storage, expiry_secs) in candidates.iter() {
        if !storage.supports_presign() {
            continue;
        }
        let Some(key) = storage.object_key_from_url(raw_url) else {
            continue;
        };
        return match storage.presign_read_url(&key, *expiry_secs).await {
            Ok(signed) => Some(signed),
            Err(err) => {
                debug!(%err, "failed to presign artifact URL");
                None
            }
        };
    }
    None
}

async fn build_recording_payload(
    state: &ConsoleState,
    record: &CallRecordModel,
    inline_recording_url: Option<&str>,
) -> Option<Value> {
    let raw = record
        .recording_url
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());

    let (url, supports_streams) = if let Some(raw_value) = raw {
        if raw_value.starts_with("http://") || raw_value.starts_with("https://") {
            // External URL – presign OSS/S3 objects when possible
            (
                presign_artifact_url(state, raw_value)
                    .await
                    .unwrap_or_else(|| raw_value.to_string()),
                false,
            )
        } else {
            // Local file path – serve through /recording endpoint with stream selection
            (
                state.url_for(&format!("/call-records/{}/recording", record.id)),
                true,
            )
        }
    } else if let Some(fallback) = inline_recording_url {
        // CDR data with recording file on disk – serve through /recording endpoint
        (fallback.to_string(), true)
    } else if state
        .sip_server()
        .map(|server| server.sip_flow.is_some())
        .unwrap_or(false)
    {
        // If sipflow is enabled, allow trying to play/download the recording
        (
            state.url_for(&format!("/call-records/{}/recording", record.id)),
            true,
        )
    } else {
        return None;
    };

    Some(json!({
        "url": url,
        "duration_secs": record.recording_duration_secs,
        "supports_streams": supports_streams,
    }))
}

async fn derive_recording_download_url(
    state: &ConsoleState,
    record: &CallRecordModel,
) -> Option<String> {
    if let Some(raw) = record
        .recording_url
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        if raw.starts_with("http://") || raw.starts_with("https://") {
            return Some(
                presign_artifact_url(state, raw)
                    .await
                    .unwrap_or_else(|| raw.to_string()),
            );
        } else {
            return Some(state.url_for(&format!("/call-records/{}/recording", record.id)));
        }
    }

    if state
        .sip_server()
        .map(|server| server.sip_flow.is_some())
        .unwrap_or(false)
    {
        return Some(state.url_for(&format!("/call-records/{}/recording", record.id)));
    }

    None
}

/// Per-segment playback list for segmented calls, sourced from the CDR
/// `recorder` media list (one entry per recording segment plus the
/// `signaling` sidecar). Returns `None` for calls with fewer than two
/// segments so single-file calls keep the existing payload shape.
///
/// Each entry's `playback_url` targets that segment only: the local
/// `/call-records/{id}/recording?segment={unique_id}` endpoint when the file
/// is on disk, otherwise the presigned per-segment upload URL when present.
async fn build_recording_segments_payload(
    state: &ConsoleState,
    record: &CallRecordModel,
    cdr: Option<&CdrData>,
) -> Option<Value> {
    let Some(cdr_data) = cdr else {
        // Database-backed CDRs retain segment identities even without a raw recorder list.
        let segments = record
            .metadata
            .as_ref()?
            .get("recording_segments")?
            .as_array()?;
        if segments.len() < 2 {
            return None;
        }
        let mut playback = Vec::with_capacity(segments.len());
        for segment in segments {
            let Some(id) = segment["uniqueId"].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            let Some(uploaded) = uploaded_segment_url(record, id) else {
                continue;
            };
            let url = presign_artifact_url(state, uploaded)
                .await
                .unwrap_or_else(|| uploaded.to_owned());
            playback.push(json!({
                "unique_id": id, "seq": segment["seq"], "label": segment["label"],
                "segment_type": segment["segmentType"], "duration_secs": segment["durationSecs"],
                "supports_streams": false, "playback_url": url,
            }));
        }
        return (playback.len() > 1).then(|| Value::Array(playback));
    };
    let entries: Vec<&crate::callrecord::CallRecordMedia> = cdr_data
        .record
        .recorder
        .iter()
        .filter(|media| media.track_id != "signaling" && !media.path.trim().is_empty())
        .collect();
    if entries.len() < 2 {
        return None;
    }

    let mut segments = Vec::with_capacity(entries.len());
    for media in entries {
        let extra = media.extra.as_ref();
        let string_extra = |key: &str| {
            extra
                .and_then(|bag| bag.get(key))
                .and_then(|value| value.as_str())
                .map(str::to_string)
        };
        let number_extra = |key: &str| {
            extra
                .and_then(|bag| bag.get(key))
                .and_then(|value| value.as_u64())
        };
        let duration_secs = match (string_extra("started_at"), string_extra("ended_at")) {
            (Some(started), Some(ended)) => chrono::DateTime::parse_from_rfc3339(&started)
                .ok()
                .zip(chrono::DateTime::parse_from_rfc3339(&ended).ok())
                .map(|(started, ended)| (ended - started).num_seconds().max(0)),
            _ => None,
        };
        // Selector used by `?segment=`: unique_id preferred (matches
        // `recording_metadata_available`), track_id fallback.
        let selector = media
            .unique_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .unwrap_or(&media.track_id);
        // Local files are served through the console endpoint, which also
        // accepts `?stream=`; remote objects are served by their presigned
        // upload URL, whose query string must stay untouched (signature).
        let local_playback = select_recording_segment_path(record, cdr, Some(selector)).is_some();
        let playback_url = if local_playback {
            Some(state.url_for(&format!(
                "/call-records/{}/recording?segment={}",
                record.id,
                urlencoding::encode(selector)
            )))
        } else {
            match extra
                .and_then(|bag| bag.get("uploadUrl"))
                .and_then(|value| value.as_str().map(str::trim).filter(|s| !s.is_empty()))
            {
                Some(upload_url)
                    if upload_url.starts_with("http://") || upload_url.starts_with("https://") =>
                {
                    Some(
                        presign_artifact_url(state, upload_url)
                            .await
                            .unwrap_or_else(|| upload_url.to_string()),
                    )
                }
                _ => None,
            }
        };
        segments.push(json!({
            "unique_id": media.unique_id,
            "track_id": media.track_id,
            "segment_type": string_extra("segment_type"),
            "segment_id": string_extra("segment_id"),
            "seq": number_extra("seq"),
            "label": string_extra("label"),
            "started_at": string_extra("started_at"),
            "ended_at": string_extra("ended_at"),
            "duration_secs": duration_secs,
            "size": media.size,
            "supports_streams": local_playback,
            "playback_url": playback_url,
        }));
    }
    Some(Value::Array(segments))
}

fn strip_storage_root(state: &ConsoleState, path: &str) -> String {
    if let Some(app) = state.app_state() {
        if let Some(config) = &app.config().callrecord {
            match &config.storage {
                crate::config::CallRecordStorageConfig::Local { root } => {
                    let root_path = Path::new(root);
                    let candidate_path = Path::new(path);
                    if let Ok(stripped) = candidate_path.strip_prefix(root_path) {
                        stripped.to_string_lossy().to_string()
                    } else {
                        let root_str = root.trim_end_matches('/');
                        if let Some(stripped) = path.strip_prefix(root_str) {
                            stripped.trim_start_matches('/').to_string()
                        } else {
                            path.to_string()
                        }
                    }
                }
                crate::config::CallRecordStorageConfig::S3 { root, .. } => {
                    let root_str = root.trim_end_matches('/');
                    if let Some(stripped) = path.strip_prefix(root_str) {
                        stripped.trim_start_matches('/').to_string()
                    } else {
                        path.to_string()
                    }
                }
                _ => path.to_string(),
            }
        } else {
            path.to_string()
        }
    } else {
        path.to_string()
    }
}

/// Read the raw CDR JSON content for a record, trying the path persisted at
/// write time first and then the path reconstructed from the current storage
/// root. Returns `(raw_content, resolved_path, storage)`.
async fn read_cdr_raw(
    state: &ConsoleState,
    record: &CallRecordModel,
) -> Option<(String, String, Option<CdrStorage>)> {
    let app = state.app_state()?;
    let root = match app
        .config()
        .callrecord
        .as_ref()
        .map(|config| &config.storage)
    {
        Some(crate::config::CallRecordStorageConfig::Local { root })
        | Some(crate::config::CallRecordStorageConfig::S3 { root, .. }) => root.as_str(),
        _ => "",
    };
    let storage = resolve_cdr_storage(state);
    let callrecord: CallRecord = record.clone().into();
    let reconstructed = crate::callrecord::format_file_name(root, &callrecord);

    // Candidate full-paths to try, in priority order:
    // 1. The path persisted at write time (survives storage root changes — #237).
    // 2. The path reconstructed from the current root (legacy / fallback).
    let mut candidates: Vec<String> = Vec::new();
    if let Some(stored) = record
        .metadata
        .as_ref()
        .and_then(|m| m.get("cdr_path"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        if !candidates.iter().any(|c| c == stored) {
            candidates.push(stored.to_string());
        }
    }
    candidates.push(reconstructed.clone());

    let is_local = storage.as_ref().map(|s| s.is_local()).unwrap_or(false);

    let mut content: Option<String> = None;
    let mut resolved_path: Option<String> = None;

    for candidate in &candidates {
        if content.is_some() {
            break;
        }

        // For local storage, try a direct filesystem read first. This recovers
        // historical CDRs whose file still lives under a previous storage root
        // (the absolute persisted path) after the operator changed the root —
        // see issue #237.
        if is_local && Path::new(candidate).is_absolute() {
            if let Ok(value) = tokio::fs::read_to_string(candidate).await {
                content = Some(value);
                resolved_path = Some(candidate.clone());
                continue;
            }
        }

        // Storage-backed read: strip the current root, then read via storage.
        if let Some(ref storage_ref) = storage {
            let path_to_read = strip_storage_root(state, candidate);
            match storage_ref.read_to_string(&path_to_read).await {
                Ok(value) => {
                    content = Some(value);
                    resolved_path = Some(candidate.clone());
                }
                Err(err) => {
                    warn!(call_id = %record.call_id, path = %path_to_read, "failed to load CDR from storage: {}", err);
                }
            }
        }
    }

    let cdr_path = resolved_path.unwrap_or(reconstructed);

    content.map(|raw| (raw, cdr_path, storage))
}

pub async fn load_cdr_data(state: &ConsoleState, record: &CallRecordModel) -> Option<CdrData> {
    let (raw, cdr_path, storage) = read_cdr_raw(state, record).await?;
    // Files written with the cipher carry envelopes in caller/callee/numbers/
    // metadata; decipher before parsing. Legacy plaintext files pass through.
    let parsed = match state.app_state() {
        Some(app) => {
            crate::callrecord::parse_call_record_ciphered(
                &raw,
                app.core.cipher.cdr.as_ref(),
            )
            .await
        }
        None => serde_json::from_str::<CallRecord>(&raw).map_err(anyhow::Error::from),
    };
    match parsed {
        Ok(mut parsed) => {
            if let Some(app) = state.app_state()
                && let Some(masker) = app.core.masking.as_ref()
            {
                crate::callrecord::mask_call_record(&mut parsed, masker);
            }
            return Some(CdrData {
                record: parsed,
                raw_content: raw,
                cdr_path,
                storage,
            });
        }
        Err(err) => {
            warn!(call_id = %record.call_id, path = %cdr_path, "failed to parse CDR file: {}", err);
        }
    }

    None
}

fn guess_audio_mime(file_name: &str) -> &'static str {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    match ext.as_deref() {
        Some("wav") => "audio/wav",
        Some("mp3") => "audio/mpeg",
        Some("ogg") | Some("oga") | Some("opus") => "audio/ogg",
        Some("flac") => "audio/flac",
        _ => "application/octet-stream",
    }
}

pub fn select_recording_path(record: &CallRecordModel, cdr: Option<&CdrData>) -> Option<String> {
    if let Some(cdr_data) = cdr {
        for media in &cdr_data.record.recorder {
            let path = media.path.trim();
            if path.is_empty() {
                continue;
            }
            let resolved = resolve_archived_artifact_path(path, record.started_at);
            if Path::new(&resolved).exists() {
                return Some(resolved);
            }
        }
    }

    if let Some(url) = record.recording_url.as_ref() {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            let resolved = resolve_archived_artifact_path(trimmed, record.started_at);
            if Path::new(&resolved).exists() {
                return Some(resolved);
            }
        }
    }

    None
}

/// Resolve the media entry matching a `?segment=` selector (`unique_id`
/// first, `track_id` fallback) and return its on-disk path. Returns `None`
/// when the selector is empty, no entry matches, or the file is gone — the
/// caller turns that into a 404 instead of silently playing another segment.
pub fn select_recording_segment_path(
    record: &CallRecordModel,
    cdr: Option<&CdrData>,
    segment: Option<&str>,
) -> Option<String> {
    let selector = segment.map(str::trim).filter(|s| !s.is_empty())?;
    let cdr_data = cdr?;
    for media in &cdr_data.record.recorder {
        let matches = media
            .unique_id
            .as_deref()
            .map(|id| id == selector)
            .unwrap_or(false)
            || media.track_id == selector;
        if !matches {
            continue;
        }
        let path = media.path.trim();
        if path.is_empty() {
            continue;
        }
        let resolved = resolve_archived_artifact_path(path, record.started_at);
        if Path::new(&resolved).exists() {
            return Some(resolved);
        }
    }
    None
}

/// Extract a single channel from a stereo WAV file and return it as a mono WAV.
/// Returns `Ok(data)` on success, `Err` if the file is not a valid 16-bit stereo WAV.
/// The caller should fall back to serving the full file on error.
fn extract_channel_from_wav(path: &str, stream_leg: i32) -> anyhow::Result<Vec<u8>> {
    let mut reader = WavReader::open(path)?;
    let spec = *reader.spec();

    if spec.channels < 2 || spec.bits_per_sample != 16 {
        anyhow::bail!("not a 16-bit stereo WAV");
    }

    let channel_idx = match stream_leg {
        0 => 0usize,
        1 => 1usize,
        _ => anyhow::bail!("invalid stream_leg: expected 0 or 1"),
    };

    let all_samples: Vec<i16> = reader
        .samples()
        .collect::<::std::result::Result<Vec<_>, _>>()?;

    let channel_samples: Vec<i16> = all_samples
        .chunks(spec.channels as usize)
        .map(|chunk| chunk[channel_idx])
        .collect();

    let mut buf = Vec::new();
    let mono_spec = WavSpec {
        channels: 1,
        sample_rate: spec.sample_rate,
        bits_per_sample: spec.bits_per_sample,
        sample_format: spec.sample_format,
    };
    let mut writer = WavWriter::new(std::io::Cursor::new(&mut buf), mono_spec)?;
    for sample in &channel_samples {
        writer.write_sample(*sample)?;
    }
    writer.finalize()?;

    Ok(buf)
}

async fn build_detail_payload(
    record: &CallRecordModel,
    related: &RelatedContext,
    state: &ConsoleState,
    cdr: Option<&CdrData>,
    child_legs: &[CallRecordModel],
) -> Value {
    // Views show plaintext numbers: decipher local copies (identity cipher →
    // unchanged clones). The CDR file payload (cdr) is deciphered at parse.
    let record = decipher_and_mask_record_view(state, record).await;
    let record = &record;
    let mut child_legs_owned = child_legs.to_vec();
    decipher_and_mask_record_views(state, &mut child_legs_owned).await;
    let child_legs = &child_legs_owned;
    let root = std::iter::once(record)
        .chain(child_legs.iter())
        .find(|leg| {
            leg_role(leg) == "primary"
                && leg.call_id == record.session_id.as_deref().unwrap_or(&record.call_id)
        });
    let projected = with_delivered_recording(state, record, root);
    let record = projected.as_ref();
    let inline_recording_url = select_recording_path(record, cdr)
        .map(|_| state.url_for(&format!("/call-records/{}/recording", record.id)));
    let mut record_payload =
        build_record_payload_prepared(record, related, state, inline_recording_url.as_deref()).await;
    // Segmented calls: attach the per-segment playback list so the detail
    // page can offer a segment selector. Single-file calls keep the existing
    // payload shape (no `segments` key).
    if let Some(segments) = build_recording_segments_payload(state, record, cdr).await {
        if let Some(recording) = record_payload
            .get_mut("recording")
            .and_then(|value| value.as_object_mut())
        {
            recording.insert("segments".to_string(), segments);
        }
    }
    let participants = build_participants(record, related);

    // Per-leg media quality captured by the MediaBridge at call end (RTCP
    // jitter/RTT/loss + packet counters), stored in metadata["media_quality"].
    let media_metrics = record
        .metadata
        .as_ref()
        .and_then(|m| m.get("media_quality"))
        .cloned()
        .unwrap_or(Value::Null);

    let signaling = if let Some(data) = cdr {
        build_signaling_from_cdr(data)
    } else {
        Value::Null
    };

    let mut rewrite = record_payload
        .get("rewrite")
        .cloned()
        .unwrap_or(Value::Null);

    if let Some(data) = cdr {
        let details_rewrite = &data.record.details.rewrite;
        rewrite = json!({
            "caller": {
                "original": details_rewrite.caller_original,
                "final": details_rewrite.caller_final,
            },
            "callee": {
                "original": details_rewrite.callee_original,
                "final": details_rewrite.callee_final,
            },
            "contact": details_rewrite.contact,
            "destination": details_rewrite.destination,
        });
    }

    let sip_flow_download =
        state.url_for(&format!("/call-records/{}/sip-flow?detail=true", record.id));
    let cdr_json_download = state.url_for(&format!("/call-records/{}/cdr-json", record.id));

    let mut download_recording = derive_recording_download_url(state, record).await;
    if download_recording.is_none() {
        download_recording = inline_recording_url.clone();
    }

    let notes = record
        .metadata
        .as_ref()
        .and_then(|m| m.get("call_notes"))
        .and_then(|v| v.as_str())
        .filter(|t| !t.is_empty())
        .map(|text| {
            json!({
                "text": text,
                "updated_at": Value::Null,
                "updated_by": Value::Null,
            })
        });

    // Sibling CDR legs of the same logical call (queue dispatch, REFER
    // transfer, cluster hops). Empty for single-leg calls. Each entry carries
    // its own diagnostics affordances — recording playback URL, merged
    // session flow link and per-leg RTCP quality — so the primary's detail
    // page can triage every leg without navigating away.
    let mut child_legs_payload = Vec::with_capacity(child_legs.len());
    for leg in child_legs {
        let projected = with_delivered_recording(state, leg, root);
        let leg = projected.as_ref();
        let recording_url = derive_recording_download_url(state, leg).await;
        let media_quality = leg
            .metadata
            .as_ref()
            .and_then(|m| m.get("media_quality"))
            .cloned()
            .unwrap_or(Value::Null);
        child_legs_payload.push(json!({
            "id": leg.id,
            "call_id": leg.call_id,
            "leg_role": leg_role(leg),
            "direction": leg.direction,
            "status": leg.status,
            "from": leg.from_number,
            "to": leg.to_number,
            "agent": leg.agent_name,
            "queue": leg.queue,
            "duration_secs": leg.duration_secs,
            "started_at": leg.started_at.to_rfc3339(),
            "detail_url": state.url_for(&format!("/call-records/{}", leg.id)),
            // Playback/download through this leg's own endpoint (falls back
            // to a sipflow-synthesized WAV when no local file exists).
            "recording": {
                "url": recording_url,
                "duration_secs": leg.recording_duration_secs,
            },
            // Merged session-scope flow: covers this leg plus the primary's.
            "sip_flow_url": state.url_for(&format!(
                "/call-records/{}/sip-flow?detail=true&scope=session",
                leg.id
            )),
            "cdr_json_url": state.url_for(&format!("/call-records/{}/cdr-json", leg.id)),
            "media_quality": media_quality,
        }));
    }

    json!({
        "back_url": state.url_for("/call-records"),
        "error_codes_url": state.url_for("/error-codes"),
        "record": record_payload,
        "trace": build_trace_payload(
            record.metadata.as_ref(),
            state
                .app_state()
                .as_ref()
                .and_then(|app| app.core.masking.as_deref()),
        ),
        //"sip_flow": sip_flow_download,
        "media_metrics": media_metrics,
        "notes": notes.unwrap_or(Value::Null),
        "participants": participants,
        "signaling": signaling,
        "rewrite": rewrite,
        "child_legs": child_legs_payload,
        "actions": json!({
            "download_recording": download_recording,
            "download_sip_flow": sip_flow_download,
            "download_cdr_json": cdr_json_download,
            "transcript_url": state.api_url_for(&format!("/call-records/{}/transcript", record.id)),
            "update_record": state.api_url_for(&format!("/call-records/{}", record.id)),
        }),
    })
}

fn build_signaling_from_cdr(cdr: &CdrData) -> Value {
    let mut legs = Vec::new();
    append_cdr_leg(&mut legs, "primary", &cdr.record);
    if legs.is_empty() {
        return Value::Null;
    }
    json!({
        "is_b2bua": false,
        "legs": legs,
    })
}

fn append_cdr_leg(legs: &mut Vec<Value>, role: &str, record: &CallRecord) {
    legs.push(signaling_leg_payload(role, record));
}

fn signaling_leg_payload(role: &str, record: &CallRecord) -> Value {
    json!({
        "role": role,
        "call_id": record.call_id,
        "caller": record.caller,
        "callee": record.callee,
        "status_code": record.status_code,
        "hangup_reason": record
            .hangup_reason
            .as_ref()
            .map(|reason| reason.to_string()),
        "hangup_messages": record.hangup_messages,
        "last_error": record.details.last_error,
        "start_time": record.start_time,
        "ring_time": record.ring_time,
        "answer_time": record.answer_time,
        "end_time": record.end_time,
    })
}

fn build_participants(record: &CallRecordModel, related: &RelatedContext) -> Value {
    let extension_number = record
        .extension_id
        .and_then(|id| related.extensions.get(&id))
        .map(|ext| ext.extension.clone());

    let gateway_label = record
        .sip_gateway
        .clone()
        .unwrap_or_else(|| "External".to_string());

    let mut participants = Vec::new();

    participants.push(json!({
        "role": "caller",
        "label": "Caller",
        "name": record
            .caller_name
            .clone()
            .or_else(|| record.caller_uri.clone()),
        "number": record.from_number.clone(),
        "uri": record.caller_uri.clone(),
        "network": gateway_label.clone(),
    }));

    if record.callee_uri.is_some() || record.to_number.is_some() || record.agent_name.is_some() {
        let callee_name = record
            .callee_uri
            .clone()
            .or_else(|| record.to_number.clone())
            .or_else(|| record.agent_name.clone());
        let remote_network = record
            .sip_gateway
            .clone()
            .unwrap_or_else(|| "Remote".to_string());
        participants.push(json!({
            "role": "callee",
            "label": "Callee",
            "name": callee_name,
            "number": record.to_number.clone(),
            "uri": record.callee_uri.clone(),
            "network": remote_network,
        }));
    }

    if record.agent_name.is_some() || extension_number.is_some() {
        participants.push(json!({
            "role": "agent",
            "label": "Agent",
            "name": record.agent_name.clone(),
            "number": extension_number.clone(),
            "uri": extension_number.clone(),
            "network": "PBX",
        }));
    }

    Value::Array(participants)
}

fn extract_tags(tags: &Option<Value>) -> Vec<String> {
    match tags {
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(|value| value.as_str())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// Aggregate summary counts for the call record list (applies the same
/// filter condition as the list itself).
async fn build_summary(db: &DatabaseConnection, condition: Condition) -> Result<Value, DbErr> {
    use sea_orm::sea_query::{Expr, Func, IntoCondition, SimpleExpr};
    use sea_orm::{DatabaseBackend, ExprTrait, QuerySelect};

    fn count_when<C: IntoCondition>(cond: C) -> SimpleExpr {
        crate::utils::count_when(cond)
    }

    let sum_cast = match db.get_database_backend() {
        DatabaseBackend::Sqlite => "INTEGER",
        DatabaseBackend::MySql => "SIGNED",
        DatabaseBackend::Postgres => "BIGINT",
        _ => "BIGINT",
    };
    // MySQL 5.7 CAST() has no DOUBLE/REAL/FLOAT, and sqlx cannot decode DECIMAL
    // as f64. Promoting AVG(...) with + 0E0 yields a DOUBLE.
    let avg_expr = match db.get_database_backend() {
        DatabaseBackend::Sqlite => {
            SimpleExpr::from(Func::avg(Expr::col(CallRecordColumn::DurationSecs))).cast_as("REAL")
        }
        DatabaseBackend::MySql => Expr::cust_with_expr(
            "? + 0E0",
            Func::avg(Expr::col(CallRecordColumn::DurationSecs)),
        ),
        _ => {
            SimpleExpr::from(Func::avg(Expr::col(CallRecordColumn::DurationSecs))).cast_as("FLOAT8")
        }
    };

    #[derive(sea_orm::FromQueryResult)]
    struct SummaryAgg {
        total: i64,
        answered: i64,
        missed: i64,
        failed: i64,
        inbound: i64,
        outbound: i64,
        transcribed: i64,
        total_secs: Option<i64>,
        avg_secs: Option<f64>,
        unique_dids: i64,
    }

    let agg = CallRecordEntity::find()
        .filter(condition.clone())
        .select_only()
        .column_as(CallRecordColumn::Id.count(), "total")
        .column_as(
            count_when(CallRecordColumn::Status.eq("completed")),
            "answered",
        )
        .column_as(count_when(CallRecordColumn::Status.eq("missed")), "missed")
        .column_as(count_when(CallRecordColumn::Status.eq("failed")), "failed")
        .column_as(
            count_when(CallRecordColumn::Direction.eq("inbound")),
            "inbound",
        )
        .column_as(
            count_when(CallRecordColumn::Direction.eq("outbound")),
            "outbound",
        )
        .column_as(
            count_when(CallRecordColumn::HasTranscript.eq(true)),
            "transcribed",
        )
        .column_as(
            SimpleExpr::from(Func::sum(Expr::col(CallRecordColumn::DurationSecs)))
                .cast_as(sum_cast),
            "total_secs",
        )
        .column_as(avg_expr, "avg_secs")
        .column_as(
            Expr::col(CallRecordColumn::FromNumber).count_distinct(),
            "unique_dids",
        )
        .into_model::<SummaryAgg>()
        .one(db)
        .await?;

    let Some(agg) = agg else {
        return Ok(json!({
            "total": 0, "answered": 0, "missed": 0, "failed": 0,
            "transcribed": 0, "avg_duration": 0.0, "total_minutes": 0.0,
            "inbound": 0, "outbound": 0, "asr": 0.0, "unique_dids": 0,
        }));
    };

    let answered = std::cmp::max(agg.answered, 0) as u64;
    let total = std::cmp::max(agg.total, 0) as u64;
    let asr = if total > 0 {
        (answered as f64 / total as f64) * 100.0
    } else {
        0.0
    };
    let total_minutes = std::cmp::max(agg.total_secs.unwrap_or(0), 0) as f64 / 60.0;

    Ok(json!({
        "total": agg.total,
        "answered": agg.answered,
        "missed": agg.missed,
        "failed": agg.failed,
        "transcribed": agg.transcribed,
        "avg_duration": agg.avg_secs.unwrap_or(0.0).max(0.0),
        "total_minutes": total_minutes,
        "inbound": agg.inbound,
        "outbound": agg.outbound,
        "asr": asr,
        "unique_dids": agg.unique_dids,
    }))
}

fn equals_ignore_ascii_case(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

fn parse_recording_stream_selector(stream: Option<&str>) -> Result<Option<i32>, &'static str> {
    match stream.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(Some(0)),
        Some(value) if equals_ignore_ascii_case(value, "a") => Ok(Some(0)),
        Some(value) if equals_ignore_ascii_case(value, "caller") => Ok(Some(0)),
        Some(value) if equals_ignore_ascii_case(value, "b") => Ok(Some(1)),
        Some(value) if equals_ignore_ascii_case(value, "callee") => Ok(Some(1)),
        Some(value) if equals_ignore_ascii_case(value, "mixed") => Ok(None),
        Some(_) => Err("Invalid stream selector"),
    }
}

#[cfg(test)]
/// `pub(crate)`: sibling handler modules reuse [`cipher_app`] /
/// [`FakeCipher`] for their credential-write regression tests.
pub(crate) mod tests {
    use super::*;
    use crate::console::handlers::test_helpers::{superuser, unprivileged_user};
    use crate::media::wav_reader::SampleFormat;
    use crate::{
        config::ConsoleConfig,
        console::{ConsoleState, middleware::AuthRequired},
        models::{call_record, migration::Migrator, routing},
    };
    use axum::{Router, extract::State, http::StatusCode, routing::get};
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, Database, DatabaseConnection};
    use sea_orm_migration::MigratorTrait;

    /// Configurable field-cipher fake: envelopes are `<prefix><value>`, so
    /// `is_encoded` is a prefix test and decoding strips it. Counts batch
    /// calls so tests can assert "one round-trip per page".
    pub(crate) struct FakeCipher {
        pub prefix: &'static str,
        /// `encode_many` fails (cipher service outage).
        pub fail_encode: bool,
        /// Candidates returned by `encode_for_query`.
        pub query: std::sync::Mutex<Vec<String>>,
        pub encode_calls: std::sync::atomic::AtomicUsize,
        pub decode_calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeCipher {
        pub(crate) fn new(prefix: &'static str) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                prefix,
                fail_encode: false,
                query: std::sync::Mutex::new(Vec::new()),
                encode_calls: std::sync::atomic::AtomicUsize::new(0),
                decode_calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        /// A cipher whose `encode_many` always fails (service outage).
        pub(crate) fn failing(prefix: &'static str) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                prefix,
                fail_encode: true,
                query: std::sync::Mutex::new(Vec::new()),
                encode_calls: std::sync::atomic::AtomicUsize::new(0),
                decode_calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        pub(crate) fn calls(&self) -> (usize, usize) {
            use std::sync::atomic::Ordering;
            (
                self.encode_calls.load(Ordering::SeqCst),
                self.decode_calls.load(Ordering::SeqCst),
            )
        }
    }

    #[async_trait::async_trait]
    impl rustpbx_crypto::FieldCipher for FakeCipher {
        fn is_enabled(&self) -> bool {
            true
        }

        fn is_encoded(&self, value: &str) -> bool {
            value.starts_with(self.prefix)
        }

        async fn encode_many(
            &self,
            values: &[&str],
        ) -> anyhow::Result<Vec<String>> {
            use std::sync::atomic::Ordering;
            self.encode_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_encode {
                anyhow::bail!("cipher service unavailable");
            }
            Ok(values
                .iter()
                .map(|v| {
                    if v.is_empty() {
                        String::new()
                    } else {
                        format!("{}{v}", self.prefix)
                    }
                })
                .collect())
        }

        async fn decode_many(
            &self,
            values: &[&str],
        ) -> anyhow::Result<Vec<String>> {
            use std::sync::atomic::Ordering;
            self.decode_calls.fetch_add(1, Ordering::SeqCst);
            Ok(values
                .iter()
                .map(|v| {
                    v.strip_prefix(self.prefix)
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect())
        }

        async fn encode_for_query(&self, _plaintext: &str) -> anyhow::Result<Vec<String>> {
            Ok(self.query.lock().unwrap().clone())
        }
    }

    /// A real application state with the given cipher handles and an
    /// isolated, migrated sqlite database. Keep the returned temp dir alive
    /// for as long as the app is used.
    pub(crate) async fn cipher_app(
        handles: rustpbx_crypto::CipherHandles,
    ) -> (Arc<crate::app::AppStateInner>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        // Isolated sqlite file: the default URL is a repo-root file shared
        // by every test and by stale runs.
        config.database_url =
            format!("sqlite://{}/app.db?mode=rwc", dir.path().to_string_lossy());
        // Isolated generated-config directory for the same reason: every
        // app exports its trunks document there on boot, and concurrent
        // exports to the shared default rotate each other's file away
        // between the write and the read-back.
        config.proxy.generated_dir =
            dir.path().join("config").to_string_lossy().into_owned();
        // Same storage as "no [callrecord] section" (the main database),
        // with the overflow archive switched off. Without a section the app
        // falls back to the default archive directory, a shared one: the
        // replay worker scans it as soon as the app starts, ingests every
        // file older than a minute into this app's database and deletes it,
        // so a file left there by another test turned up in this fixture's
        // call records.
        config.callrecord = Some(crate::config::CallRecordConfig {
            storage: crate::config::CallRecordStorageConfig::Database {
                database_url: None,
                table_name: "rustpbx_call_records".to_string(),
                skip_create_table: false,
                rotate: crate::config::RotationMode::None,
            },
            fallback_dir: Some(String::new()),
            ..Default::default()
        });
        let app = crate::app::AppStateBuilder::new()
            .with_config(config)
            .with_skip_sip_bind()
            .with_cipher(handles)
            .build()
            .await
            .unwrap();
        (app, dir)
    }

    /// Handles whose CDR scope is `cipher` (other scopes passthrough).
    pub(crate) fn cdr_handles(
        cipher: Arc<dyn rustpbx_crypto::FieldCipher>,
    ) -> rustpbx_crypto::CipherHandles {
        rustpbx_crypto::CipherHandles {
            cdr: cipher,
            ..rustpbx_crypto::CipherHandles::identity()
        }
    }

    /// Handles whose credential scope is `cipher` (other scopes passthrough).
    pub(crate) fn credential_handles(
        cipher: Arc<dyn rustpbx_crypto::FieldCipher>,
    ) -> rustpbx_crypto::CipherHandles {
        rustpbx_crypto::CipherHandles {
            credential: cipher,
            ..rustpbx_crypto::CipherHandles::identity()
        }
    }
    use std::sync::Arc;

    async fn serve_archived_jsonl_flow(
        record: &CallRecordModel,
        location: &str,
        detail_requested: bool,
        client: &reqwest::Client,
    ) -> Response {
        match read_archived_jsonl_flow(record, location, detail_requested, client).await {
            Ok(flow) => Json(flow).into_response(),
            Err(response) => response,
        }
    }

    async fn setup_db() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        Migrator::up(&db, None).await.expect("migrations succeed");
        db
    }

    async fn create_console_state(db: DatabaseConnection) -> Arc<ConsoleState> {
        ConsoleState::initialize(db, ConsoleConfig::default(), None)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn call_record_detail_distinguishes_numeric_call_id_from_row_id() {
        use crate::console::middleware::ApiTokenAuth;
        use axum::{Extension, body::Body, http::Request};
        use tower::ServiceExt;

        let db = setup_db().await;
        for (id, call_id) in [(17, "ordinary-call"), (18, "17"), (19, "123456789")] {
            call_record::ActiveModel {
                id: Set(id),
                call_id: Set(call_id.into()),
                direction: Set("inbound".into()),
                status: Set("completed".into()),
                started_at: Set(Utc::now()),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
        }
        let router = urls()
            .with_state(create_console_state(db).await)
            .layer(Extension(ApiTokenAuth(superuser())));
        for (uri, expected_row) in [
            ("/call-records/17", 17),
            ("/call-records/ordinary-call", 17),
            ("/call-records/17?by=call_id", 18),
            ("/call-records/123456789?by=call_id", 19),
        ] {
            let response = router
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let html = std::str::from_utf8(&body).unwrap().replace("&#x2f;", "/");
            assert!(
                html.contains(&format!("/call-records/{expected_row}/sip-flow")),
                "expected detail page for row {expected_row} at {uri}"
            );
        }
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/call-records/18?by=call_id")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn cdr_json_database_fallback_preserves_call_outcome() {
        use crate::callrecord::{CallDetails, CallRecordHangupReason, CallRecordSaver};
        use sea_orm::{ConnectionTrait, Statement};

        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;
        let start = chrono::DateTime::parse_from_rfc3339("2026-10-05T06:29:14.674280865Z")
            .unwrap()
            .with_timezone(&Utc);
        for (mode, code, reason, wire_reason, answered) in [
            ("answer", 200, CallRecordHangupReason::ByCaller, "byCaller", true),
            ("busy", 486, CallRecordHangupReason::Rejected, "rejected", false),
            ("cancel", 487, CallRecordHangupReason::Canceled, "canceled", false),
            ("rtp-timeout", 200, CallRecordHangupReason::RtpTimeout, "rtpTimeout", true),
        ] {
            let record = CallRecord {
                call_id: format!("outbound-{mode}"),
                session_id: Some(format!("session-{mode}")),
                start_time: start,
                ring_time: Some(start + chrono::Duration::milliseconds(50)),
                answer_time: answered.then_some(start + chrono::Duration::nanoseconds(146_301_044)),
                end_time: start + chrono::Duration::nanoseconds(2_317_512_941),
                caller: "1001".into(),
                callee: "2001".into(),
                status_code: code,
                hangup_reason: Some(reason),
                details: CallDetails {
                    direction: "outbound".into(),
                    status: if answered { "completed" } else { "failed" }.into(),
                    from_number: Some("1001".into()),
                    to_number: Some("2001".into()),
                    ..Default::default()
                },
                ..Default::default()
            };
            if mode == "answer" {
                crate::callrecord::CustomDatabaseSaver {
                    db: db.clone(),
                    table_name: "rustpbx_call_records".into(),
                }
                .save(std::slice::from_ref(&record))
                .await
                .unwrap();
            } else {
                crate::callrecord::database::persist_call_records(&db, std::slice::from_ref(&record))
                    .await
                    .unwrap();
            }
            // SQLite retains fractions; reproduce the observed TIMESTAMP(0) storage boundary.
            db.execute_raw(Statement::from_sql_and_values(
                db.get_database_backend(),
                "UPDATE rustpbx_call_records SET started_at = ?, ended_at = ? WHERE call_id = ?",
                vec![
                    "2026-10-05 06:29:15+00:00".into(),
                    "2026-10-05 06:29:17+00:00".into(),
                    record.call_id.clone().into(),
                ],
            ))
            .await
            .unwrap();
            let response = download_call_record_cdr_json(
                AxumPath(record.call_id.clone()),
                State(state.clone()),
                AuthRequired(superuser()),
                HeaderMap::new(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
            let json: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["startTime"], json!(record.start_time), "{mode}");
            assert_eq!(json["endTime"], json!(record.end_time), "{mode}");
            assert_eq!(json["sessionId"], json!(record.session_id), "{mode}");
            assert_eq!(json["statusCode"], code, "{mode}");
            assert_eq!(json["hangupReason"], wire_reason, "{mode}");
            assert_eq!(json["ringTime"], json!(record.ring_time), "{mode}");
            assert_eq!(
                json.get("answerTime"),
                answered.then(|| json!(record.answer_time)).as_ref(),
                "{mode}"
            );
            assert_eq!(json["direction"], "outbound");
            assert_eq!(json["status"], record.details.status);
            assert_eq!(json["fromNumber"], "1001");
            assert_eq!(json["toNumber"], "2001");
            assert!(json.get("details").is_none());
            let response = query_call_records(
                State(state.clone()),
                AuthRequired(superuser()),
                Json(forms::ListQuery::<QueryCallRecordFilters> {
                    filters: Some(QueryCallRecordFilters {
                        all_legs: Some(true),
                        // The list reads the last seven days when no start
                        // date is named; these records are dated 2026-10-05.
                        date_from: Some("2000-01-01".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
            let list: Value = serde_json::from_slice(&body).unwrap();
            let item = list["items"].as_array().unwrap().iter()
                .find(|item| item["call_id"] == record.call_id)
                .expect("requested leg appears in public list");
            let time = |value: &Value| {
                chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap()).unwrap()
            };
            assert_eq!(time(&item["started_at"]), time(&json["startTime"]), "{mode}");
            assert_eq!(time(&item["ended_at"]), time(&json["endTime"]), "{mode}");
            assert_eq!(item["duration_secs"], if answered { 2 } else { 0 }, "{mode}");
            if answered {
                assert!(time(&json["startTime"]) < time(&json["ringTime"]));
                assert!(time(&json["ringTime"]) < time(&json["answerTime"]));
                assert!(time(&json["answerTime"]) < time(&json["endTime"]));
            }
        }
    }

    #[tokio::test]
    async fn private_artifacts_are_retrieved_using_signed_urls() {
        let temp = tempfile::tempdir().unwrap();
        let wav_path = temp.path().join("fixture.wav");
        create_test_stereo_wav(wav_path.to_str().unwrap());
        let wav = tokio::fs::read(&wav_path).await.unwrap();
        let served_wav = wav.clone();
        let mock = Router::new().route("/{*key}", get(move |headers: HeaderMap, uri: http::Uri| {
            let wav = served_wav.clone();
            async move {
                if headers.contains_key(http::header::AUTHORIZATION)
                    || !uri.query().unwrap_or_default().contains("X-Amz-Signature=")
                    || uri.query().unwrap_or_default().contains("stream=") {
                    return StatusCode::FORBIDDEN.into_response();
                }
                if uri.path().ends_with(".wav") {
                    ([(http::header::CONTENT_TYPE, "audio/wav")], wav).into_response()
                } else {
                    "{\"timestamp\":1,\"seq\":0,\"msg_type\":\"Sip\",\"payload\":\"INVITE sip:b SIP/2.0\\r\\n\"}\n".into_response()
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let mock_task = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        let config = crate::config::Config {
            database_url: "sqlite::memory:".into(),
            storage: Some(crate::storage::StorageConfig::Local {
                path: temp.path().join("storage").to_string_lossy().into_owned(),
            }),
            recording: Some(crate::config::RecordingPolicy {
                enabled: Some(true),
                recording_type: Some(crate::config::RecordingType::S3),
                vendor: Some(crate::storage::S3Vendor::Aliyun),
                endpoint: Some(endpoint.clone()),
                access_key: Some("test".into()),
                secret_key: Some("test".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let app = crate::app::AppStateBuilder::new()
            .with_config(config)
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let state = create_console_state(app.db().clone()).await;
        state.set_app_state(Some(Arc::downgrade(&app)));
        let record = call_record::ActiveModel {
            call_id: Set("private-artifacts".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            duration_secs: Set(10),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            recording_url: Set(Some(format!("{endpoint}/recordings/call.wav"))),
            metadata: Set(Some(
                json!({"sipflow_jsonl": format!("{endpoint}/sipflow/call.jsonl")}),
            )),
            ..Default::default()
        }
        .insert(app.db())
        .await
        .unwrap();
        let payload = build_recording_payload(&state, &record, None)
            .await
            .unwrap();
        let signed = payload["url"].as_str().unwrap();
        assert!(signed.starts_with(&format!("{endpoint}/recordings/call.wav?")));
        assert_eq!(payload["supports_streams"], false);
        let response = state.http_client().get(signed).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap().as_ref(), wav.as_slice());
        let location = format!("{endpoint}/sipflow/call.jsonl");
        let signed = presign_artifact_url(&state, &location).await.unwrap();
        let response = serve_archived_jsonl_flow(&record, &signed, true, state.http_client()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["flow"].as_array().unwrap().len(), 1);
        app.token().cancel();
        mock_task.abort();
    }

    #[tokio::test]
    async fn load_filters_returns_defaults() {
        let db = setup_db().await;
        let filters = load_filters(&db).await.expect("filters");
        assert!(filters.get("status").is_some());
        assert!(filters.get("direction").is_some());
    }

    #[test]
    fn parse_recording_stream_selector_defaults_to_a_leg() {
        assert_eq!(parse_recording_stream_selector(None).unwrap(), Some(0));
        assert_eq!(parse_recording_stream_selector(Some(" ")).unwrap(), Some(0));
    }

    #[test]
    fn parse_recording_stream_selector_accepts_aliases() {
        assert_eq!(parse_recording_stream_selector(Some("A")).unwrap(), Some(0));
        assert_eq!(
            parse_recording_stream_selector(Some("caller")).unwrap(),
            Some(0)
        );
        assert_eq!(parse_recording_stream_selector(Some("B")).unwrap(), Some(1));
        assert_eq!(
            parse_recording_stream_selector(Some("callee")).unwrap(),
            Some(1)
        );
        assert_eq!(
            parse_recording_stream_selector(Some("mixed")).unwrap(),
            None
        );
    }

    #[test]
    fn parse_recording_stream_selector_rejects_unknown_values() {
        assert!(parse_recording_stream_selector(Some("foobar")).is_err());
    }

    async fn insert_summary_fixture(db: &DatabaseConnection) {
        for (call_id, duration_secs) in [("summary-call-1", 60), ("summary-call-2", 30)] {
            call_record::ActiveModel {
                call_id: Set(call_id.into()),
                direction: Set("inbound".into()),
                status: Set("completed".into()),
                started_at: Set(Utc::now()),
                duration_secs: Set(duration_secs),
                has_transcript: Set(false),
                transcript_status: Set("pending".into()),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("insert call record");
        }
    }

    async fn assert_summary_aggregates(db: &DatabaseConnection) {
        let summary = build_summary(db, Condition::all())
            .await
            .expect("build summary");

        assert_eq!(summary["total"], 2);
        assert_eq!(summary["avg_duration"], 45.0);
        assert_eq!(summary["total_minutes"], 1.5);
    }

    #[tokio::test]
    async fn session_leg_artifacts_includes_segments_and_sipflow_jsonl() {
        let db = setup_db().await;
        let model = call_record::ActiveModel {
            call_id: Set("leg-a".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(10),
            recording_url: Set(Some("/rec/root.wav".into())),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            metadata: Set(Some(json!({
                "recording_segments": [{"path":"/rec/root_ts_ivr_1.wav","segmentType":"ivr"}],
                "sipflow_jsonl": "/rec/root_leg-a.jsonl"
            }))),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert");

        let artifacts = session_leg_artifacts(&model);
        assert_eq!(artifacts["call_id"], "leg-a");
        assert!(artifacts["recording_segments"].is_array());
        assert_eq!(artifacts["sipflow_jsonl"], "/rec/root_leg-a.jsonl");
        assert!(
            artifacts["download_recording"]
                .as_str()
                .unwrap()
                .contains(&model.id.to_string())
        );
    }

    /// The local-JSONL fallback must render the same structured JSON shape as
    /// the sipflow backend path (flow/rtp_streams/diagnostics), never a raw
    /// JSONL download, so the console UI can always consume `response.json()`.
    #[tokio::test]
    async fn serve_local_jsonl_flow_returns_structured_json() {
        let db = setup_db().await;
        let model = call_record::ActiveModel {
            call_id: Set("jsonl-call".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(10),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert");

        let dir = tempfile::tempdir().expect("tempdir");
        let jsonl = dir.path().join("jsonl-call.jsonl");
        let later_ts = chrono::Utc::now().timestamp_micros() as u64;
        let earlier_ts = later_ts - 5_000;
        std::fs::write(
            &jsonl,
            format!(
                "{{\"timestamp\":{later_ts},\"seq\":1,\"msg_type\":\"Sip\",\"src_addr\":\"\",\"dst_addr\":\"10.0.0.1:5060\",\"payload\":\"SIP/2.0 200 OK\\r\\nCall-ID: jsonl-call\\r\\n\"}}\n\
                 {{\"timestamp\":{earlier_ts},\"seq\":0,\"msg_type\":\"Sip\",\"src_addr\":\"10.0.0.1:5060\",\"dst_addr\":\"\",\"payload\":\"INVITE sip:b@x SIP/2.0\\r\\nCall-ID: callee-jsonl-call\\r\\n\"}}\n\
                 not-json\n"
            ),
        )
        .expect("write jsonl");

        let client = crate::http_util::build_keepalive_client(None, None).unwrap();
        let response =
            serve_archived_jsonl_flow(&model, jsonl.to_str().unwrap(), true, &client).await;
        let (parts, body) = response.into_parts();
        assert_eq!(parts.status, StatusCode::OK);
        assert!(
            parts
                .headers
                .get(http::header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("application/json")
        );
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(value["status"], "success");
        assert_eq!(value["call_id"], "jsonl-call");
        let flow = value["flow"].as_array().unwrap();
        assert_eq!(flow.len(), 2);
        // Sorted by timestamp ascending regardless of file line order.
        assert_eq!(flow[0]["seq"], 0);
        assert_eq!(flow[0]["role"], "callee");
        assert_eq!(flow[0]["call_id"], "callee-jsonl-call");
        assert_eq!(flow[1]["role"], "caller");
        assert_eq!(flow[1]["call_id"], "jsonl-call");
        assert_eq!(flow[1]["dst_addr"], "10.0.0.1:5060");
        let diag = &value["diagnostics"];
        assert_eq!(diag["backend_type"], "local-jsonl");
        assert_eq!(diag["backend_configured"], false);
        assert_eq!(diag["total_sip_msgs"], 2);
        assert_eq!(diag["total_rtp_streams"], 0);
        assert_eq!(diag["malformed_lines"], 1);
        assert_eq!(diag["sip_leg_roles_source"], "jsonl_payload");
        assert!(value["rtp_streams"].as_array().unwrap().is_empty());

        // Missing file yields 404, still JSON.
        let missing = dir.path().join("nope.jsonl");
        let response =
            serve_archived_jsonl_flow(&model, missing.to_str().unwrap(), true, &client).await;
        let (parts, _) = response.into_parts();
        assert_eq!(parts.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn serve_archived_jsonl_flow_reads_http_url() {
        #[derive(Clone)]
        struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for LogWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let output = log.clone();
        // Keep callsite interest dynamic while parallel tests use other
        // dispatches: the interest cache is PROCESS-GLOBAL, and a
        // subscriber-less test registering this test's warn callsites first
        // caches them as Never — muting THIS thread-local subscriber (the
        // captured log came back empty, failing the phase assertions,
        // load-only). Holding a live NoSubscriber dispatch forces re-evaluation.
        let _interest = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false).without_time().with_max_level(tracing::Level::WARN)
            .with_writer(move || LogWriter(output.clone())).finish();
        let _log_guard = tracing::subscriber::set_default(subscriber);
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(
            crate::sipflow::backend::local::LocalBackend::new(
                dir.path().to_str().unwrap().to_string(),
                crate::config::SipFlowSubdirs::None,
                1000, 3600, 128, None, 1, false, 16000, false,
            ).unwrap(),
        );
        let (server, _) =
            crate::proxy::tests::common::create_test_server_with_config_and_sipflow_backend(
                crate::config::ProxyConfig::default(), Some(backend),
            ).await;
        state.set_sip_server(Some(server));
        let mut jsonl = String::new();
        for (seq, (call_id, message)) in [
            ("caller-dialog", "INVITE sip:example.org SIP/2.0"),
            ("callee-dialog", "INVITE sip:example.org SIP/2.0"),
            ("callee-dialog", "SIP/2.0 200 OK"),
            ("caller-dialog", "SIP/2.0 200 OK"),
            ("caller-dialog", "ACK sip:example.org SIP/2.0"),
            ("callee-dialog", "ACK sip:example.org SIP/2.0"),
        ].into_iter().enumerate() {
            jsonl.push_str(&json!({
                "timestamp": seq + 1, "seq": seq, "msg_type": "Sip",
                "src_addr": "a", "dst_addr": "b",
                "payload": format!("{message}\r\nCall-ID: {call_id}\r\n"),
            }).to_string());
            jsonl.push('\n');
        }
        let caller: String = jsonl.lines().filter(|line| line.contains("caller-dialog"))
            .map(|line| format!("{line}\n")).collect();
        let callee: String = jsonl.lines().filter(|line| line.contains("callee-dialog"))
            .map(|line| format!("{line}\n")).collect();
        let app = Router::new()
            .route("/flow.jsonl", get(move || {
                let body = caller.clone();
                async move { body }
            }))
            .route("/peer.jsonl", get(move || {
                let body = callee.clone();
                async move { body }
            }))
            .route("/unavailable.jsonl", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let model = call_record::ActiveModel {
            call_id: Set("remote-jsonl-call".into()),
            session_id: Set(Some("remote-jsonl-call".into())),
            direction: Set("outbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(10),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            metadata: Set(Some(json!({
                "sipflow_jsonl": format!("http://{address}/flow.jsonl"),
                "sipflow_fragments": {
                    "caller": format!("http://{address}/flow.jsonl"),
                    "peer": format!("http://{address}/peer.jsonl"),
                },
                "sip_leg_roles": "{\"caller-dialog\":\"caller\",\"callee-dialog\":\"callee\"}",
            }))),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }.insert(&db).await.unwrap();
        for scope in ["session", "leg"] {
            let response = download_call_record_sip_flow(
                AxumPath(model.id.to_string()),
                Query(SipFlowRequestQuery { detail: true, scope: Some(scope.into()), ..Default::default() }),
                State(state.clone()), AuthRequired(superuser()), HeaderMap::new(),
            ).await;
            assert_eq!(response.status(), StatusCode::OK, "{scope}");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            let flow = value["flow"].as_array().unwrap();
            assert_eq!(flow.len(), 6, "{scope}: archived signaling must survive an empty instance store");
            for (call_id, role) in [("caller-dialog", "caller"), ("callee-dialog", "callee")] {
                let messages: Vec<_> = flow.iter().filter(|item| item["call_id"] == call_id).collect();
                assert_eq!(messages.len(), 3, "{scope}: {call_id}");
                assert!(messages.iter().all(|item| item["role"] == role), "{scope}: {call_id}");
                assert!(messages.iter().any(|item| item["raw_message"].as_str().unwrap().starts_with("SIP/2.0 200")));
            }
        }
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let refused = closed.local_addr().unwrap();
        drop(closed);
        let truncated = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let truncated_address = truncated.local_addr().unwrap();
        let truncated_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut stream, _) = truncated.accept().await.unwrap();
            let mut request = [0u8; 4096];
            stream.read(&mut request).await.unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nConnection: close\r\n\r\npartial").await.unwrap();
            stream.shutdown().await.unwrap();
        });
        for (location, expected, phase) in [
            (format!("http://{address}/missing.jsonl"), StatusCode::NOT_FOUND, "http-status"),
            (format!("http://{address}/unavailable.jsonl?X-Amz-Signature=fixture"), StatusCode::BAD_GATEWAY, "http-status"),
            (format!("http://{refused}/flow.jsonl"), StatusCode::BAD_GATEWAY, "request"),
            (format!("http://{truncated_address}/flow.jsonl?X-Amz-Signature=fixture"), StatusCode::BAD_GATEWAY, "body"),
        ] {
            let mut broken = model.metadata.clone().unwrap();
            broken["sipflow_fragments"]["failure"] = json!(location);
            let mut updated: call_record::ActiveModel = model.clone().into();
            updated.metadata = Set(Some(broken));
            let updated = updated.update(&db).await.unwrap();
            let response = download_call_record_sip_flow(
                AxumPath(updated.id.to_string()),
                Query(SipFlowRequestQuery { detail: true, scope: Some("session".into()), ..Default::default() }),
                State(state.clone()), AuthRequired(superuser()), HeaderMap::new(),
            ).await;
            assert_eq!(response.status(), expected,
                "phase={phase}: a port reused by a concurrent test flips the refused/broken shapes");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let value: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["phase"], phase);
            assert!(!String::from_utf8_lossy(&body).contains(&location),
                "archive failures must not expose the download URL");
        }
        truncated_task.await.unwrap();
        // This fixture never sends response headers. Its explicit test-client
        // deadline exercises timeout classification without changing production budgets.
        let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_address = stalled.local_addr().unwrap();
        let stalled_task = tokio::spawn(async move {
            let (_stream, _) = stalled.accept().await.unwrap();
            futures::future::pending::<()>().await;
        });
        let bounded = crate::http_util::build_keepalive_client(
            Some(std::time::Duration::from_millis(20)), None,
        ).unwrap();
        let response = serve_archived_jsonl_flow(&model,
            &format!("http://{stalled_address}/flow.jsonl?X-Amz-Signature=fixture"), true, &bounded).await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["phase"], "request");
        assert!(!String::from_utf8_lossy(&body).contains("X-Amz-Signature"));
        stalled_task.abort();
        let log = String::from_utf8(log.lock().unwrap().clone()).unwrap();
        for phase in ["http-status", "request", "body"] {
            assert!(log.lines().any(|line| line.contains("call_id=remote-jsonl-call")
                && line.contains(&format!("phase=\"{phase}\""))), "{log}");
        }
        assert!(!log.contains("X-Amz-Signature"), "download signatures must not be logged");
        task.abort();
    }

    #[tokio::test]
    async fn list_session_artifacts_matches_root_leg_by_call_id() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;
        for call_id in ["leg-1", "leg-2"] {
            call_record::ActiveModel {
                call_id: Set(call_id.into()),
                direction: Set("inbound".into()),
                status: Set("completed".into()),
                started_at: Set(Utc::now()),
                duration_secs: Set(5),
                has_transcript: Set(false),
                transcript_status: Set("pending".into()),
                metadata: Set(Some(
                    json!({"sipflow_jsonl": format!("/rec/{call_id}.jsonl")}),
                )),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(&db)
            .await
            .expect("insert");
        }

        let response = list_session_artifacts(
            AxumPath("leg-1".into()),
            State(state),
            AuthRequired(superuser()),
        )
        .await;
        let (parts, body) = response.into_parts();
        assert_eq!(parts.status, StatusCode::OK);
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["session_id"], "leg-1");
        assert_eq!(value["legs"].as_array().unwrap().len(), 1);
        assert_eq!(value["legs"][0]["call_id"], "leg-1");
    }

    #[tokio::test]
    async fn build_summary_aggregates_durations() {
        let db = setup_db().await;
        insert_summary_fixture(&db).await;
        assert_summary_aggregates(&db).await;
    }

    #[tokio::test]
    async fn build_summary_aggregates_durations_on_mysql57() {
        // Example: mysql://root:pass@127.0.0.1:13357/rustpbx_avg_cast_test?ssl-mode=DISABLED
        let Ok(url) = std::env::var("MYSQL57_URL") else {
            eprintln!("skipping: MYSQL57_URL not set");
            return;
        };
        if url.trim().is_empty() {
            eprintln!("skipping: MYSQL57_URL empty");
            return;
        }

        let db = Database::connect(url.trim())
            .await
            .expect("connect mysql 5.7");
        Migrator::up(&db, None)
            .await
            .expect("mysql 5.7 migrations succeed");
        call_record::Entity::delete_many()
            .filter(CallRecordColumn::CallId.is_in(["summary-call-1", "summary-call-2"]))
            .exec(&db)
            .await
            .expect("cleanup previous mysql fixture");
        insert_summary_fixture(&db).await;
        assert_summary_aggregates(&db).await;
    }

    #[tokio::test]
    async fn build_record_payload_contains_basic_fields() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;
        let ring_time = Utc::now();
        let answer_time = ring_time + chrono::Duration::seconds(5);

        let record = call_record::ActiveModel {
            call_id: Set("call-1".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(60),
            metadata: Set(Some(json!({
                "ring_time": ring_time.to_rfc3339(),
                "answer_time": answer_time.to_rfc3339(),
            }))),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let related = load_related_context(&db, &[record.clone()])
            .await
            .expect("related context");
        let payload = build_record_payload(&record, &related, &state, None).await;
        assert_eq!(payload["id"], 1);
        assert_eq!(payload["ring_time"], ring_time.to_rfc3339());
        assert_eq!(payload["answer_time"], answer_time.to_rfc3339());
    }

    #[tokio::test]
    async fn build_record_payload_includes_outbound_trunk_metadata() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;

        let record = call_record::ActiveModel {
            call_id: Set("call-outbound-meta-1".into()),
            direction: Set("outbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(60),
            metadata: Set(Some(json!({
                "outbound_trunk_name": "carrier-a",
                "outbound_trunk_dest": "sip:carrier-a.example.com:5060"
            }))),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let related = load_related_context(&db, &[record.clone()])
            .await
            .expect("related context");
        let payload = build_record_payload(&record, &related, &state, None).await;
        assert_eq!(payload["outbound_trunk"], "carrier-a");
        assert_eq!(
            payload["outbound_trunk_dest"],
            "sip:carrier-a.example.com:5060"
        );
    }

    #[tokio::test]
    #[cfg(feature = "addon-wholesale")]
    async fn build_record_payload_exposes_error_from_metadata() {
        // Empirically proves the call-record UI error chip data path: the
        // standardized error fields written by the reporter into the metadata
        // JSON column are surfaced as a structured `error` object for both the
        // list and detail templates.
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;

        let record = call_record::ActiveModel {
            call_id: Set("call-err-1".into()),
            direction: Set("inbound".into()),
            status: Set("failed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(0),
            metadata: Set(Some(json!({
                "error_code": "wholesale.insufficient_funds",
                "error_app": "wholesale",
                "error_severity": "error",
                "error_message": "Insufficient funds",
                "sip_code": "402",
            }))),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let related = load_related_context(&db, &[record.clone()])
            .await
            .expect("related context");
        let payload = build_record_payload(&record, &related, &state, None).await;
        assert_eq!(payload["error"]["code"], "wholesale.insufficient_funds");
        assert_eq!(payload["error"]["app"], "wholesale");
        assert_eq!(payload["error"]["severity"], "error");
        assert_eq!(payload["error"]["message"], "Insufficient funds");
        // registered code -> catalog locale/remediation keys are attached
        assert_eq!(
            payload["error"]["locale_key"],
            "errors.wholesale.insufficient_funds"
        );
        assert!(payload["error"]["remediation_key"].is_string());
    }

    #[tokio::test]
    async fn build_record_payload_error_null_when_no_error_code() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;
        let record = call_record::ActiveModel {
            call_id: Set("call-ok-1".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(30),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");
        let related = load_related_context(&db, &[record.clone()])
            .await
            .expect("related context");
        let payload = build_record_payload(&record, &related, &state, None).await;
        assert!(payload["error"].is_null());
        assert!(payload["ring_time"].is_null());
        assert!(payload["answer_time"].is_null());
    }

    #[tokio::test]
    async fn build_record_payload_exposes_matched_route() {
        // The matched route surfaces for the UI: route_id from the FK column,
        // route_name from the reporter-written metadata (also covering
        // config-file rules without a database id).
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;

        let route = routing::ActiveModel {
            name: Set("us-outbound".into()),
            direction: Set(routing::RoutingDirection::Outbound),
            priority: Set(100),
            is_active: Set(true),
            selection_strategy: Set(routing::RoutingSelectionStrategy::default()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert route");

        let record = call_record::ActiveModel {
            call_id: Set("call-route-1".into()),
            direction: Set("outbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(10),
            route_id: Set(Some(route.id)),
            metadata: Set(Some(json!({
                "route_name": "us-outbound"
            }))),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let related = load_related_context(&db, &[record.clone()])
            .await
            .expect("related context");
        let payload = build_record_payload(&record, &related, &state, None).await;
        assert_eq!(payload["route_id"], route.id);
        assert_eq!(payload["route_name"], "us-outbound");
    }

    #[tokio::test]
    async fn build_trace_payload_extracts_trace_array() {
        // The call trace (a JSON array under metadata["trace"]) must be surfaced
        // for the detail page trace tab.
        let db = setup_db().await;
        let _state = create_console_state(db.clone()).await;
        let record = call_record::ActiveModel {
            call_id: Set("call-trace-1".into()),
            direction: Set("inbound".into()),
            status: Set("failed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(0),
            metadata: Set(Some(json!({
                "trace": [
                    { "ts": 0, "kind": "ring", "message": "Dialing", "severity": "info" },
                    { "ts": 2500, "kind": "answer", "message": "Call answered", "severity": "info" },
                    { "ts": 5200, "kind": "play", "message": "Played prompt", "duration_ms": 1200, "interrupted": false, "severity": "info" },
                    { "ts": 8000, "kind": "end", "message": "Call ended", "code": "ivr.timeout", "severity": "warn" }
                ]
            }))),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let trace = build_trace_payload(record.metadata.as_ref(), None);
        let arr = trace.as_array().expect("trace is an array");
        assert_eq!(arr.len(), 4);
        assert_eq!(arr[0]["kind"], "ring");
        assert_eq!(arr[3]["kind"], "end");
        assert_eq!(arr[3]["severity"], "warn");
        // No trace -> Null
        let no_trace = build_trace_payload(Some(&json!({ "error_code": "proxy.callee_offline" })), None);
        assert!(no_trace.is_null());
    }

    #[tokio::test]
    async fn delete_call_record_denied_without_permission() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;
        let record = call_record::ActiveModel {
            call_id: Set("del-denied-1".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(10),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let user = unprivileged_user();
        let resp = delete_call_record(AxumPath(record.id), State(state), AuthRequired(user)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn delete_call_record_allowed_for_superuser() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;
        let record = call_record::ActiveModel {
            call_id: Set("del-super-1".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(10),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let user = superuser();
        let resp = delete_call_record(AxumPath(record.id), State(state), AuthRequired(user)).await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    // ── extract_channel_from_wav tests ─────────────────────────────────────

    fn create_test_stereo_wav(path: &str) {
        let spec = WavSpec {
            channels: 2,
            sample_rate: 8000,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let mut writer = WavWriter::create(path, spec).unwrap();
        // 10 samples: left = 100, right = 200 for each frame
        for _ in 0..10 {
            writer.write_sample(100i16).unwrap(); // left
            writer.write_sample(200i16).unwrap(); // right
        }
        writer.finalize().unwrap();
    }

    #[test]
    fn extract_channel_extracts_left_channel() {
        let dir = std::env::temp_dir();
        let path = dir.join("test_stereo_left.wav");
        let path_str = path.to_string_lossy().to_string();
        create_test_stereo_wav(&path_str);

        let result = extract_channel_from_wav(&path_str, 0).unwrap();
        assert!(!result.is_empty(), "should return WAV data");

        // Read the mono output and verify it contains only left channel values
        let mut mono_reader = WavReader::new(std::io::Cursor::new(&result)).unwrap();
        assert_eq!(mono_reader.spec().channels, 1, "should be mono");
        assert_eq!(mono_reader.spec().sample_rate, 8000);
        let mono_samples: Vec<i16> = mono_reader
            .samples()
            .collect::<::std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(mono_samples.len(), 10, "should have 10 samples");
        assert!(
            mono_samples.iter().all(|&s| s == 100),
            "all samples should be 100 (left)"
        );

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn extract_channel_extracts_right_channel() {
        let dir = std::env::temp_dir();
        let path = dir.join("test_stereo_right.wav");
        let path_str = path.to_string_lossy().to_string();
        create_test_stereo_wav(&path_str);

        let result = extract_channel_from_wav(&path_str, 1).unwrap();
        assert!(!result.is_empty(), "should return WAV data");

        let mut mono_reader = WavReader::new(std::io::Cursor::new(&result)).unwrap();
        assert_eq!(mono_reader.spec().channels, 1, "should be mono");
        let mono_samples: Vec<i16> = mono_reader
            .samples()
            .collect::<::std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(mono_samples.len(), 10, "should have 10 samples");
        assert!(
            mono_samples.iter().all(|&s| s == 200),
            "all samples should be 200 (right)"
        );

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn extract_channel_rejects_mono_wav() {
        let dir = std::env::temp_dir();
        let path = dir.join("test_mono.wav");
        let path_str = path.to_string_lossy().to_string();
        let spec = WavSpec {
            channels: 1,
            sample_rate: 8000,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let mut writer = WavWriter::create(&path, spec).unwrap();
        writer.write_sample(42i16).unwrap();
        writer.finalize().unwrap();

        let result = extract_channel_from_wav(&path_str, 0);
        assert!(result.is_err(), "mono file should be rejected");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn extract_channel_rejects_nonexistent_file() {
        let result = extract_channel_from_wav("/nonexistent/file.wav", 0);
        assert!(result.is_err());
    }

    #[test]
    fn extract_channel_output_is_valid_wav() {
        let dir = std::env::temp_dir();
        let path = dir.join("test_stereo_valid.wav");
        let path_str = path.to_string_lossy().to_string();
        create_test_stereo_wav(&path_str);

        let result = extract_channel_from_wav(&path_str, 0).unwrap();

        // Verify WAV header
        assert_eq!(&result[0..4], b"RIFF", "should have RIFF header");
        assert_eq!(&result[8..12], b"WAVE", "should have WAVE format");
        assert_eq!(&result[12..16], b"fmt ", "should have fmt chunk");

        // Verify mono: 1 channel at offset 22 (2 bytes LE)
        let channels = u16::from_le_bytes([result[22], result[23]]);
        assert_eq!(channels, 1, "output should be mono");

        // Verify sample rate
        let rate = u32::from_le_bytes([result[24], result[25], result[26], result[27]]);
        assert_eq!(rate, 8000);

        std::fs::remove_file(&path).ok();
    }

    // ── build_recording_payload tests ──────────────────────────────────────

    #[tokio::test]
    async fn recording_payload_supports_streams_for_local_file_path() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;

        let record = call_record::ActiveModel {
            call_id: Set("local-path-rec".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(10),
            recording_url: Set(Some("/var/recordings/test.wav".into())),
            recording_duration_secs: Set(Some(10)),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let payload = build_recording_payload(&state, &record, None).await;
        let payload = payload.expect("should return a recording payload");
        assert_eq!(
            payload["supports_streams"], true,
            "local path should support streams"
        );
        assert!(
            payload["url"].as_str().unwrap().contains("/call-records/"),
            "should route through /recording endpoint"
        );
    }

    #[tokio::test]
    async fn recording_payload_no_streams_for_external_url() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;

        let record = call_record::ActiveModel {
            call_id: Set("external-url-rec".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(10),
            recording_url: Set(Some("https://cdn.example.com/recording.wav".into())),
            recording_duration_secs: Set(Some(10)),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let payload = build_recording_payload(&state, &record, None).await;
        let payload = payload.expect("should return a recording payload");
        assert_eq!(
            payload["supports_streams"], false,
            "external URL should not support streams"
        );
        assert_eq!(
            payload["url"], "https://cdn.example.com/recording.wav",
            "should use URL directly"
        );
    }

    #[tokio::test]
    async fn recording_payload_supports_streams_with_inline_url() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;

        let record = call_record::ActiveModel {
            call_id: Set("inline-url-rec".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(10),
            recording_url: Set(None),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let inline_url = state.url_for(&format!("/call-records/{}/recording", record.id));
        let payload = build_recording_payload(&state, &record, Some(inline_url.as_str())).await;
        let payload = payload.expect("should return a recording payload");
        assert_eq!(
            payload["supports_streams"], true,
            "inline recording URL should support streams"
        );
    }

    #[tokio::test]
    async fn recording_payload_returns_none_when_no_recording() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;

        let record = call_record::ActiveModel {
            call_id: Set("no-recording".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(10),
            recording_url: Set(None),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let payload = build_recording_payload(&state, &record, None).await;
        assert!(
            payload.is_none(),
            "should return None when no recording and no sipflow"
        );
    }

    /// Local artifacts are archived under `{root}/YYYYMMDD[/HH]` after the
    /// call; rows written before that rename store the pre-archive path and
    /// must resolve through the dated fallback.
    #[test]
    fn resolve_archived_artifact_path_falls_back_to_dated_layout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("20260821")).expect("mkdir daily");
        std::fs::write(root.join("20260821").join("sess.jsonl"), b"{}\n").unwrap();

        let at = Utc.with_ymd_and_hms(2026, 8, 21, 9, 30, 0).unwrap();
        let stale = root.join("sess.jsonl").to_string_lossy().into_owned();
        assert_eq!(
            resolve_archived_artifact_path(&stale, at),
            root.join("20260821")
                .join("sess.jsonl")
                .to_string_lossy()
                .into_owned()
        );

        // A path that already exists resolves to itself.
        let existing = root.join("20260821").join("sess.jsonl");
        assert_eq!(
            resolve_archived_artifact_path(existing.to_str().unwrap(), at),
            existing.to_string_lossy().into_owned()
        );

        // Missing everywhere: return the original untouched.
        let missing = root.join("nope.jsonl").to_string_lossy().into_owned();
        assert_eq!(resolve_archived_artifact_path(&missing, at), missing);
    }

    #[test]
    fn resolve_archived_artifact_path_falls_back_to_hourly_layout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("20260821").join("15")).expect("mkdir hourly");
        std::fs::write(root.join("20260821").join("15").join("sess.wav"), b"wav").unwrap();

        let at = Utc.with_ymd_and_hms(2026, 8, 21, 15, 5, 0).unwrap();
        let stale = root.join("sess.wav").to_string_lossy().into_owned();
        assert_eq!(
            resolve_archived_artifact_path(&stale, at),
            root.join("20260821")
                .join("15")
                .join("sess.wav")
                .to_string_lossy()
                .into_owned()
        );
    }

    /// A CDR row whose `recording_url` still points at the pre-archive path
    /// must resolve to the archived WAV for playback/download.
    #[tokio::test]
    async fn select_recording_path_resolves_archived_wav_from_stale_url() {
        let db = setup_db().await;

        let started = Utc.with_ymd_and_hms(2026, 8, 21, 9, 25, 21).unwrap();
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("20260821")).expect("mkdir daily");
        let archived = dir.path().join("20260821").join("sess.wav");
        std::fs::write(&archived, b"wav").unwrap();

        let record = call_record::ActiveModel {
            call_id: Set("stale-rec-path".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(started),
            duration_secs: Set(10),
            recording_url: Set(Some(
                dir.path().join("sess.wav").to_string_lossy().into_owned(),
            )),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(started),
            updated_at: Set(started),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let resolved = select_recording_path(&record, None);
        assert_eq!(
            resolved.as_deref(),
            Some(archived.to_string_lossy().as_ref()),
            "stale pre-archive recording_url must resolve into the daily subdir"
        );
    }

    /// `?segment=` playback: the selector must pin playback to the matching
    /// recorder entry (`unique_id` first, `track_id` fallback) instead of the
    /// first existing file; unknown selectors resolve to `None` so the
    /// handler returns 404 rather than silently playing another segment.
    #[tokio::test]
    async fn select_recording_segment_path_matches_unique_id_then_track_id() {
        let db = setup_db().await;
        let started = Utc.with_ymd_and_hms(2026, 8, 21, 9, 25, 21).unwrap();
        let dir = tempfile::tempdir().expect("tempdir");
        let first = dir.path().join("call_01_ivr.wav");
        let second = dir.path().join("call_02_agent.wav");
        std::fs::write(&first, b"one").unwrap();
        std::fs::write(&second, b"two").unwrap();

        let record = call_record::ActiveModel {
            call_id: Set("segment-playback".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(started),
            duration_secs: Set(30),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(started),
            updated_at: Set(started),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let media = |track_id: &str, unique_id: &str, path: &std::path::Path| {
            crate::callrecord::CallRecordMedia {
                track_id: track_id.into(),
                path: path.to_string_lossy().into_owned(),
                size: 3,
                unique_id: Some(unique_id.into()),
                extra: None,
            }
        };
        let cdr = CdrData {
            record: CallRecord {
                call_id: "segment-playback".into(),
                recorder: vec![
                    media(
                        "segment:ivr:1",
                        "11111111-1111-1111-1111-111111111111",
                        &first,
                    ),
                    media(
                        "segment:agent:ab12",
                        "22222222-2222-2222-2222-222222222222",
                        &second,
                    ),
                ],
                ..Default::default()
            },
            raw_content: String::new(),
            cdr_path: String::new(),
            storage: None,
        };

        // unique_id selector (the id `recording_metadata_available` carries)
        let resolved = select_recording_segment_path(
            &record,
            Some(&cdr),
            Some("22222222-2222-2222-2222-222222222222"),
        );
        assert_eq!(
            resolved.as_deref(),
            Some(second.to_string_lossy().as_ref()),
            "unique_id selector must pick the matching segment"
        );

        // track_id fallback
        let resolved = select_recording_segment_path(&record, Some(&cdr), Some("segment:ivr:1"));
        assert_eq!(
            resolved.as_deref(),
            Some(first.to_string_lossy().as_ref()),
            "track_id selector must pick the matching segment"
        );

        // Unknown / empty / absent selectors
        assert_eq!(
            select_recording_segment_path(&record, Some(&cdr), Some("missing")),
            None,
            "unknown selector must not fall back to another segment"
        );
        assert_eq!(
            select_recording_segment_path(&record, Some(&cdr), Some("  ")),
            None
        );
        assert_eq!(
            select_recording_segment_path(&record, Some(&cdr), None),
            None
        );
    }

    /// Segmented calls expose a per-segment playback list on the detail
    /// payload (local files → `/recording?segment=` URLs); calls with fewer
    /// than two segments keep the legacy payload shape (`None`).
    #[tokio::test]
    async fn recording_segments_payload_lists_segment_playback_urls() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;
        let started = Utc.with_ymd_and_hms(2026, 8, 21, 9, 25, 21).unwrap();
        let dir = tempfile::tempdir().expect("tempdir");
        let first = dir.path().join("call_01_ivr.wav");
        let second = dir.path().join("call_02_agent.wav");
        std::fs::write(&first, b"one").unwrap();
        std::fs::write(&second, b"two").unwrap();

        let record = call_record::ActiveModel {
            call_id: Set("segments-payload".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(started),
            duration_secs: Set(30),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(started),
            updated_at: Set(started),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert call record");

        let media = |track_id: &str, unique_id: &str, path: &std::path::Path| {
            crate::callrecord::CallRecordMedia {
                track_id: track_id.into(),
                path: path.to_string_lossy().into_owned(),
                size: 3,
                unique_id: Some(unique_id.into()),
                extra: Some(HashMap::from([
                    (
                        "segment_type".to_string(),
                        json!(track_id.split(':').nth(1)),
                    ),
                    ("seq".to_string(), json!(1)),
                ])),
            }
        };
        let cdr = CdrData {
            record: CallRecord {
                call_id: "segments-payload".into(),
                recorder: vec![
                    media(
                        "segment:ivr:1",
                        "11111111-1111-1111-1111-111111111111",
                        &first,
                    ),
                    media(
                        "segment:agent:ab12",
                        "22222222-2222-2222-2222-222222222222",
                        &second,
                    ),
                ],
                ..Default::default()
            },
            raw_content: String::new(),
            cdr_path: String::new(),
            storage: None,
        };

        let payload = build_recording_segments_payload(&state, &record, Some(&cdr))
            .await
            .expect("segments payload");
        let segments = payload.as_array().expect("segments array");
        assert_eq!(segments.len(), 2);
        assert_eq!(
            segments[0]["unique_id"].as_str(),
            Some("11111111-1111-1111-1111-111111111111")
        );
        assert_eq!(
            segments[1]["unique_id"].as_str(),
            Some("22222222-2222-2222-2222-222222222222")
        );
        assert_eq!(segments[1]["supports_streams"], json!(true));
        let url = segments[1]["playback_url"].as_str().expect("playback url");
        assert!(
            url.contains(&format!("/call-records/{}/recording", record.id)),
            "segment playback_url must target the console endpoint: {url}"
        );
        assert!(
            url.contains("segment=22222222-2222-2222-2222-222222222222"),
            "segment playback_url must carry the segment selector: {url}"
        );

        // Single-segment calls keep the legacy payload (no `segments` key).
        let single = CdrData {
            record: CallRecord {
                call_id: "segments-payload".into(),
                recorder: vec![media(
                    "segment:ivr:1",
                    "11111111-1111-1111-1111-111111111111",
                    &first,
                )],
                ..Default::default()
            },
            raw_content: String::new(),
            cdr_path: String::new(),
            storage: None,
        };
        assert_eq!(
            build_recording_segments_payload(&state, &record, Some(&single)).await,
            None,
            "calls with fewer than two segments must not grow a segments list"
        );
    }

    // ── session_id primary/child predicates ─────────────────────────────────────

    fn render_condition_sql(filters: Option<QueryCallRecordFilters>) -> String {
        use sea_orm::sea_query::SqliteQueryBuilder;
        let condition = build_condition(
            &filters,
            &QueryCandidates::default(),
            sea_orm::DbBackend::Sqlite,
            None,
        );
        let mut stmt = sea_orm::sea_query::SelectStatement::new();
        stmt.from(CallRecordEntity).cond_where(condition);
        stmt.to_string(SqliteQueryBuilder)
    }

    #[test]
    fn build_condition_defaults_to_primary_legs_only() {
        let sql = render_condition_sql(Some(QueryCallRecordFilters::default()));
        assert!(
            sql.contains(r#""session_id" IS NULL"#),
            "default condition must exclude child legs: {sql}"
        );
        assert!(
            sql.contains(r#""session_id" = "rustpbx_call_records"."call_id""#),
            "default condition must keep legacy root rows via session_id = call_id: {sql}"
        );
    }

    #[test]
    fn build_condition_all_legs_includes_child_legs() {
        let sql = render_condition_sql(Some(QueryCallRecordFilters {
            all_legs: Some(true),
            ..Default::default()
        }));
        assert!(
            !sql.contains("session_id"),
            "all_legs must not filter by session_id: {sql}"
        );
    }

    /// Logical-call list view: default filters collapse a 3-leg call (root +
    /// agent leg + transfer leg) to a single primary row; `allLegs` reveals
    /// every leg.
    #[tokio::test]
    async fn query_call_records_defaults_to_one_row_per_logical_call() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;

        let now = Utc::now();
        for (call_id, session_id) in [
            ("root-s1", Some("root-s1".to_string())),
            ("agent-leg-s2", Some("root-s1".to_string())),
            ("transfer-leg-s3", Some("root-s1".to_string())),
        ] {
            call_record::ActiveModel {
                call_id: Set(call_id.into()),
                session_id: Set(session_id),
                direction: Set("inbound".into()),
                status: Set("completed".into()),
                started_at: Set(now),
                duration_secs: Set(30),
                has_transcript: Set(false),
                transcript_status: Set("none".into()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&db)
            .await
            .expect("insert leg");
        }

        // Default: one row per logical call — the primary only.
        let response = query_call_records(
            State(state.clone()),
            AuthRequired(superuser()),
            Json(forms::ListQuery::<QueryCallRecordFilters> {
                filters: Some(QueryCallRecordFilters::default()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            payload["total_items"].as_i64(),
            Some(1),
            "default list must show only the primary CDR: {payload}"
        );
        assert_eq!(payload["items"][0]["call_id"], "root-s1");
        assert_eq!(payload["items"][0]["leg_role"], "primary");
        assert_eq!(payload["items"][0]["session_id"], "root-s1");
        assert_eq!(
            payload["items"][0]["leg_count"].as_i64(),
            Some(3),
            "primary row must carry the logical call's leg count for the list badge: {payload}"
        );

        // allLegs: every leg of the logical call.
        let response = query_call_records(
            State(state),
            AuthRequired(superuser()),
            Json(forms::ListQuery::<QueryCallRecordFilters> {
                filters: Some(QueryCallRecordFilters {
                    all_legs: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            payload["total_items"].as_i64(),
            Some(3),
            "all_legs must reveal every CDR leg: {payload}"
        );
    }

    /// by-session artifacts must return the root row plus every child leg of the
    /// logical call (legacy behavior only ever matched the root row itself).
    #[tokio::test]
    async fn list_session_artifacts_returns_all_legs() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;

        let now = Utc::now();
        for (call_id, session_id) in [
            ("root-art", Some("root-art".to_string())),
            ("agent-art", Some("root-art".to_string())),
            ("transfer-art", Some("root-art".to_string())),
        ] {
            call_record::ActiveModel {
                call_id: Set(call_id.into()),
                session_id: Set(session_id),
                direction: Set("inbound".into()),
                status: Set("completed".into()),
                started_at: Set(now),
                duration_secs: Set(5),
                has_transcript: Set(false),
                transcript_status: Set("none".into()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&db)
            .await
            .expect("insert leg");
        }

        let response = list_session_artifacts(
            AxumPath("root-art".to_string()),
            State(state),
            AuthRequired(superuser()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        let legs = payload["legs"].as_array().expect("legs array");
        assert_eq!(legs.len(), 3, "artifacts must list every leg: {payload}");
        let roles: Vec<&str> = legs
            .iter()
            .filter_map(|leg| leg["leg_role"].as_str())
            .collect();
        assert_eq!(
            roles,
            vec!["primary", "child", "child"],
            "legs must carry primary/child roles ordered by start time"
        );
    }

    #[tokio::test]
    async fn media_quality_api_reads_real_session_packets_and_validates_window() {
        use crate::sipflow::{SipFlowBackend, SipFlowItem, SipFlowMsgType};
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(
            crate::sipflow::backend::local::LocalBackend::new(
                dir.path().to_str().unwrap().to_string(),
                crate::config::SipFlowSubdirs::None,
                1000,
                3600,
                128,
                None,
                1,
                false,
                16000,
                false,
            )
            .unwrap(),
        );
        let (server, _) =
            crate::proxy::tests::common::create_test_server_with_config_and_sipflow_backend(
                crate::config::ProxyConfig::default(),
                Some(backend.clone()),
            )
            .await;
        state.set_sip_server(Some(server));
        let now = Utc::now();
        for (call_id, ssrc) in [("quality-root", 1u32), ("quality-child", 2)] {
            call_record::ActiveModel {
                call_id: Set(call_id.into()),
                session_id: Set(Some("quality-root".into())),
                direction: Set("inbound".into()),
                status: Set("completed".into()),
                started_at: Set(now),
                duration_secs: Set(3),
                has_transcript: Set(false),
                transcript_status: Set("none".into()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
            for (offset, sequence) in [(10_000, 10u16), (1_010_000, 11), (1_020_000, 12)] {
                let mut payload = vec![0x80, 0];
                payload.extend_from_slice(&sequence.to_be_bytes());
                payload.extend_from_slice(&(u32::from(sequence) * 160).to_be_bytes());
                payload.extend_from_slice(&ssrc.to_be_bytes());
                backend
                    .record(
                        std::borrow::Cow::Borrowed(call_id),
                        SipFlowItem {
                            timestamp: now.timestamp_micros() as u64 + offset,
                            seq: 0,
                            leg: Some(0),
                            msg_type: SipFlowMsgType::Rtp,
                            src_addr: "127.0.0.1:4000".into(),
                            dst_addr: "127.0.0.1:5000".into(),
                            payload: bytes::Bytes::from(payload),
                        },
                    )
                    .unwrap();
            }
        }
        backend.flush().await.unwrap();
        let start = now.with_timezone(&chrono::Local);
        let end = start + chrono::Duration::seconds(3);
        let response = query_call_record_media_quality(
            AxumPath("quality-root".into()),
            Query(MediaQualityQuery {
                start,
                end,
                bucket_ms: 1000,
                scope: Some("session".into()),
            }),
            State(state.clone()),
            AuthRequired(superuser()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["status"], "success");
        assert_eq!(payload["partial"], false);
        assert_eq!(payload["points"].as_array().unwrap().len(), 4);
        for call_id in ["quality-root", "quality-child"] {
            let points: Vec<_> = payload["points"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|point| point["call_id"] == call_id)
                .collect();
            assert_eq!(points.len(), 2);
            assert_eq!(points[1]["packet_count"], 2);
            assert!(points[1]["jitter_ms"].is_number());
        }
        assert_eq!(payload["availability"]["rtt"], "not_captured");
        assert!(payload["gaps"].as_array().unwrap().is_empty());
        let invalid = query_call_record_media_quality(
            AxumPath("quality-root".into()),
            Query(MediaQualityQuery {
                start: end,
                end: start,
                bucket_ms: 1000,
                scope: None,
            }),
            State(state.clone()),
            AuthRequired(superuser()),
        )
        .await;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        state.set_sip_server(None);
        let unavailable = query_call_record_media_quality(
            AxumPath("quality-root".into()),
            Query(MediaQualityQuery {
                start,
                end,
                bucket_ms: 1000,
                scope: None,
            }),
            State(state),
            AuthRequired(superuser()),
        )
        .await;
        assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn sip_flow_request_query_parses_session_scope() {
        let query: SipFlowRequestQuery =
            serde_qs_config_deserialize("detail=true&scope=session");
        assert!(query.session_scope());

        let query: SipFlowRequestQuery = serde_qs_config_deserialize("detail=true&scope=SESSION");
        assert!(query.session_scope(), "scope match must be case-insensitive");

        let query: SipFlowRequestQuery = serde_qs_config_deserialize("detail=true&scope=leg");
        assert!(!query.session_scope());

        let query: SipFlowRequestQuery = serde_qs_config_deserialize("detail=true");
        assert!(!query.session_scope(), "absent scope defaults to leg");
    }

    fn serde_qs_config_deserialize(query: &str) -> SipFlowRequestQuery {
        serde_urlencoded::from_str(query).expect("parse sip flow query")
    }

    /// Session-scope leg loading must return the root row plus every child
    /// leg of the logical call — this is the set whose `sip_leg_roles` merge
    /// into the merged flow query.
    #[tokio::test]
    async fn load_session_leg_records_returns_all_legs() {
        let db = setup_db().await;
        let now = Utc::now();
        for (call_id, session_id) in [
            ("root-ss", Some("root-ss".to_string())),
            ("agent-ss", Some("root-ss".to_string())),
            ("transfer-ss", Some("root-ss".to_string())),
            ("unrelated", Some("other-session".to_string())),
        ] {
            call_record::ActiveModel {
                call_id: Set(call_id.into()),
                session_id: Set(session_id),
                direction: Set("inbound".into()),
                status: Set("completed".into()),
                started_at: Set(now),
                duration_secs: Set(5),
                has_transcript: Set(false),
                transcript_status: Set("none".into()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&db)
            .await
            .expect("insert leg");
        }

        let root = CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq("root-ss"))
            .one(&db)
            .await
            .unwrap()
            .expect("root record");
        let legs = load_session_leg_records(&db, &root).await;
        let mut call_ids: Vec<&str> = legs.iter().map(|leg| leg.call_id.as_str()).collect();
        call_ids.sort();
        assert_eq!(
            call_ids,
            vec!["agent-ss", "root-ss", "transfer-ss"],
            "session legs must include the root and both child legs, excluding other sessions"
        );
    }

    /// The detail payload's `child_legs` entries must expose per-leg
    /// diagnostics affordances (recording playback URL, merged session flow
    /// link, CDR JSON link, RTCP quality) so the primary's page can triage
    /// every leg without navigating away.
    #[tokio::test]
    async fn build_detail_payload_enriches_child_legs() {
        let db = setup_db().await;
        let state = create_console_state(db.clone()).await;
        let now = Utc::now();

        call_record::ActiveModel {
            call_id: Set("root-enrich".into()),
            session_id: Set(Some("root-enrich".into())),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(now),
            duration_secs: Set(30),
            has_transcript: Set(false),
            transcript_status: Set("none".into()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert root");

        call_record::ActiveModel {
            call_id: Set("transfer-enrich".into()),
            session_id: Set(Some("root-enrich".into())),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(now),
            duration_secs: Set(12),
            has_transcript: Set(false),
            transcript_status: Set("none".into()),
            created_at: Set(now),
            updated_at: Set(now),
            recording_url: Set(Some("recordings/transfer-enrich.wav".into())),
            metadata: Set(Some(json!({
                "media_quality": [
                    {"side": "A", "codec": "PCMU", "ingressPackets": 500,
                     "egressPackets": 500, "jitterUs": 1200, "rttUs": 0,
                     "lossPct": 0.4},
                    {"side": "B", "codec": "PCMU", "ingressPackets": 480,
                     "egressPackets": 490, "jitterUs": 800, "rttUs": 0,
                     "lossPct": 2.5}
                ],
            }))),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert transfer leg");

        let root = CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq("root-enrich"))
            .one(&db)
            .await
            .unwrap()
            .expect("root record");
        let related = load_related_context(&db, std::slice::from_ref(&root))
            .await
            .unwrap();
        let session_key = root.session_id.clone().unwrap_or_else(|| root.call_id.clone());
        let child_legs = CallRecordEntity::find()
            .filter(CallRecordColumn::SessionId.eq(session_key))
            .filter(CallRecordColumn::CallId.ne(root.call_id.clone()))
            .all(&db)
            .await
            .unwrap();

        let payload = build_detail_payload(&root, &related, &state, None, &child_legs).await;
        let legs = payload["child_legs"].as_array().expect("child_legs array");
        assert_eq!(legs.len(), 1);
        let leg = &legs[0];
        assert_eq!(leg["call_id"], "transfer-enrich");
        assert_eq!(leg["leg_role"], "child");
        assert_eq!(
            leg["recording"]["url"].as_str(),
            Some(state.url_for("/call-records/2/recording").as_str()),
            "child leg recording must play through its own endpoint: {leg}"
        );
        assert!(
            leg["sip_flow_url"]
                .as_str()
                .unwrap_or_default()
                .contains("scope=session"),
            "child leg flow link must request the merged session scope: {leg}"
        );
        assert!(
            leg["cdr_json_url"].as_str().is_some(),
            "child leg must expose its CDR JSON: {leg}"
        );
        let quality = leg["media_quality"].as_array().expect("media_quality");
        assert_eq!(quality.len(), 2);
        assert_eq!(quality[0]["lossPct"].as_f64(), Some(0.4));
        assert_eq!(quality[1]["lossPct"].as_f64(), Some(2.5));
    }


#[cfg(test)]
mod cipher_view_tests {
    use super::super::*;
    use super::*;
    use crate::app::AppStateBuilder;
    use crate::config::Config;

    /// Deterministic CDR-scope envelope fake: `e1.cdr.<value>`.
    struct FixtureCipher;

    #[async_trait::async_trait]
    impl rustpbx_crypto::FieldCipher for FixtureCipher {
        fn is_encoded(&self, value: &str) -> bool {
            value.starts_with("e1.cdr.")
        }

        async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values
                .iter()
                .map(|v| {
                    if v.is_empty() {
                        String::new()
                    } else {
                        format!("e1.cdr.{v}")
                    }
                })
                .collect())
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

    fn fixture_handles() -> rustpbx_crypto::CipherHandles {
        rustpbx_crypto::CipherHandles {
            cdr: Arc::new(FixtureCipher),
            config: Arc::new(rustpbx_crypto::IdentityCipher),
            credential: Arc::new(rustpbx_crypto::IdentityCipher),
        }
    }

    /// Console state wired to a real app (so `state.app_state()` resolves,
    /// which is what the decipher helpers need) with the fixture cipher
    /// injected through `AppStateBuilder::with_cipher` — no global state.
    struct CipheredViewFixture {
        state: Arc<ConsoleState>,
        _dir: tempfile::TempDir,
    }

    impl CipheredViewFixture {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut config = Config::default();
            // Isolated sqlite file per fixture: the default URL is a repo-root
            // file that parallel tests and stale runs would share.
            config.database_url =
                format!("sqlite://{}/console.db?mode=rwc", dir.path().to_string_lossy());
            // Isolated generated-config directory: see `tests::cipher_app`.
            config.proxy.generated_dir =
                dir.path().join("config").to_string_lossy().into_owned();
            config.callrecord = Some(crate::config::CallRecordConfig {
                channel_capacity: 16,
                batch_size: 8,
                track_queue_latency: false,
                fallback_replay_interval_secs: 0,
                fallback_replay_batch: 1,
                fallback_dir: None,
                storage: crate::config::CallRecordStorageConfig::Local {
                    root: dir.path().to_string_lossy().into_owned(),
                },
            });
            let app = AppStateBuilder::new()
                .with_config(config)
                .with_skip_sip_bind()
                .with_cipher(fixture_handles())
                .build()
                .await
                .unwrap();
            let db = app.db().clone();
            Migrator::up(&db, None).await.unwrap();
            let state = ConsoleState::initialize(db, ConsoleConfig::default(), None)
                .await
                .unwrap();
            state.set_app_state(Some(Arc::downgrade(&app)));
            Self { state, _dir: dir }
        }
    }

    async fn insert_enveloped_row(db: &DatabaseConnection, call_id: &str, from: &str, to: &str) -> call_record::Model {
        call_record::ActiveModel {
            call_id: Set(call_id.into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(10),
            from_number: Set(Some(format!("e1.cdr.{from}"))),
            to_number: Set(Some(format!("e1.cdr.{to}"))),
            caller_uri: Set(Some(format!("e1.cdr.sip:{from}@pbx"))),
            callee_uri: Set(Some(format!("e1.cdr.sip:{to}@pbx"))),
            rewrite_original_from: Set(Some(format!("e1.cdr.{from}"))),
            rewrite_original_to: Set(Some(format!("e1.cdr.{to}"))),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert enveloped row")
    }

    #[tokio::test]
    async fn record_payload_deciphers_enveloped_fields_and_keeps_mixed_rows() {
        let fixture = CipheredViewFixture::new().await;
        let db = fixture.state.db().clone();
        let enveloped = insert_enveloped_row(&db, "cv-enc-1", "+1234567890", "+0987654321").await;
        // Legacy plaintext row written before the cipher was enabled.
        let mut plain = insert_enveloped_row(&db, "cv-plain-1", "1001", "2002").await;
        let mut plain_active: call_record::ActiveModel = plain.clone().into();
        plain_active.from_number = Set(Some("1001".into()));
        plain_active.to_number = Set(Some("2002".into()));
        plain_active.caller_uri = Set(Some("sip:1001@pbx".into()));
        plain_active.callee_uri = Set(Some("sip:2002@pbx".into()));
        plain_active.rewrite_original_from = Set(Some("1001".into()));
        plain_active.rewrite_original_to = Set(Some("2002".into()));
        plain_active.updated_at = Set(Utc::now());
        plain = plain_active.update(&db).await.unwrap();

        let related = load_related_context(&db, &[enveloped.clone(), plain.clone()])
            .await
            .expect("related context");

        // Enveloped row: view fields must surface plaintext.
        let payload = build_record_payload(&enveloped, &related, &fixture.state, None).await;
        assert_eq!(payload["from"], "+1234567890");
        assert_eq!(payload["to"], "+0987654321");
        assert_eq!(payload["caller_uri"], "sip:+1234567890@pbx");
        assert_eq!(payload["rewrite"]["caller"]["original"], "+1234567890");

        // Mixed legacy row: plaintext passes through untouched.
        let payload_plain = build_record_payload(&plain, &related, &fixture.state, None).await;
        assert_eq!(payload_plain["from"], "1001");
        assert_eq!(payload_plain["to"], "2002");
    }

    #[tokio::test]
    async fn csv_export_deciphers_enveloped_rows() {
        let fixture = CipheredViewFixture::new().await;
        let db = fixture.state.db().clone();
        insert_enveloped_row(&db, "cv-csv-1", "+1234567890", "+0987654321").await;

        let response = export_call_records_csv(
            State(fixture.state.clone()),
            AuthRequired(superuser()),
            Query(QueryCallRecordFilters::default()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let csv = String::from_utf8_lossy(&body).to_string();
        assert!(csv.contains("+1234567890"), "csv must surface plaintext: {csv}");
        assert!(!csv.contains("e1.cdr."), "csv must not leak envelopes: {csv}");
    }

    #[tokio::test]
    async fn load_cdr_data_deciphers_enveloped_files() {
        let fixture = CipheredViewFixture::new().await;
        let db = fixture.state.db().clone();
        let mut record = crate::callrecord::CallRecord {
            call_id: "cv-file-1".into(),
            caller: "sip:+1234567890@pbx".into(),
            callee: "sip:+0987654321@pbx".into(),
            status_code: 200,
            ..Default::default()
        };
        record.details.metadata = Some(HashMap::from([(
            "agent_id".to_string(),
            serde_json::json!("agent-1"),
        )]));

        // Write the file exactly as the ciphered saver would.
        let content = crate::callrecord::format_call_record_ciphered(&record, &FixtureCipher)
            .await
            .unwrap();
        let path = crate::callrecord::format_file_name(
            &fixture._dir.path().to_string_lossy(),
            &record,
        );
        if let Some(parent) = std::path::Path::new(&path).parent() {
            tokio::fs::create_dir_all(parent).await.unwrap();
        }
        tokio::fs::write(&path, content).await.unwrap();

        // The DB row that points at the file (metadata.cdr_path preferred,
        // reconstructed path as fallback).
        call_record::ActiveModel {
            call_id: Set("cv-file-1".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(record.start_time),
            duration_secs: Set(10),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let model = call_record::Entity::find()
            .filter(call_record::Column::CallId.eq("cv-file-1"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();

        let cdr = load_cdr_data(&fixture.state, &model)
            .await
            .expect("cdr file must load");
        assert_eq!(cdr.record.caller, "sip:+1234567890@pbx");
        assert_eq!(
            cdr.record.details.metadata.unwrap().get("agent_id").and_then(|v| v.as_str()),
            Some("agent-1")
        );
        // Legacy plaintext files keep parsing through the same path.
        let plain = crate::callrecord::format_call_record(&record).unwrap();
        let plain_path = crate::callrecord::format_file_name(
            &fixture._dir.path().to_string_lossy(),
            &record,
        );
        tokio::fs::write(&plain_path, plain).await.unwrap();
        let cdr_plain = load_cdr_data(&fixture.state, &model)
            .await
            .expect("legacy file must load");
        assert_eq!(cdr_plain.record.caller, record.caller);
    }

    // ── Reveal-phone narrow exit + masking toggle ─────────────────────────

    /// Masking ENABLED: payload and CSV must surface masked values, while a
    /// legacy plaintext row keeps its short extension readable.
    #[tokio::test]
    async fn masking_enabled_masks_payload_and_csv_values() {
        let fixture = new_masked_fixture_with_limit(30).await;
        let db = fixture.state.db().clone();
        let enveloped = insert_enveloped_row(&db, "msk-enc-1", "+1234567890", "+0987654321").await;
        let mut plain_active: call_record::ActiveModel = insert_enveloped_row(
            &db,
            "msk-plain-1",
            "+1234567890",
            "+0987654321",
        )
        .await
        .into();
        plain_active.from_number = Set(Some("1001".into()));
        plain_active.to_number = Set(Some("2002".into()));
        plain_active.updated_at = Set(Utc::now());
        let plain = plain_active.update(&db).await.unwrap();

        let related = load_related_context(&db, &[enveloped.clone(), plain.clone()])
            .await
            .expect("related context");

        let payload = build_record_payload(&enveloped, &related, &fixture.state, None).await;
        assert_eq!(payload["from"], "123*****90");
        assert_eq!(payload["to"], "098*****21");
        assert_eq!(payload["caller_uri"], "sip:+123*****90@pbx");

        let payload_plain = build_record_payload(&plain, &related, &fixture.state, None).await;
        // Short extension stays readable (≤6 digits pass through).
        assert_eq!(payload_plain["from"], "1001");

        let response = export_call_records_csv(
            State(fixture.state.clone()),
            AuthRequired(superuser()),
            Query(QueryCallRecordFilters::default()),
        )
        .await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let csv = String::from_utf8_lossy(&body).to_string();
        assert!(csv.contains("123*****90"), "csv must be masked: {csv}");
        assert!(!csv.contains("+1234567890"), "csv must not leak: {csv}");
    }

    #[tokio::test]
    async fn reveal_requires_dedicated_permission() {
        let fixture = CipheredViewFixture::new().await;
        let db = fixture.state.db().clone();
        insert_enveloped_row(&db, "rv-perm-1", "+1234567890", "+0987654321").await;
        let response = reveal_call_record_phone(
            AxumPath("rv-perm-1".into()),
            State(fixture.state.clone()),
            AuthRequired(unprivileged_user()),
            HeaderMap::new(),
            Json(RevealPhoneBody { field: RevealField::FromNumber }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn reveal_returns_plaintext_and_never_cache_headers() {
        let fixture = CipheredViewFixture::new().await;
        let db = fixture.state.db().clone();
        insert_enveloped_row(&db, "rv-plain-1", "+1234567890", "+0987654321").await;
        let response = reveal_call_record_phone(
            AxumPath("rv-plain-1".into()),
            State(fixture.state.clone()),
            AuthRequired(superuser()),
            HeaderMap::new(),
            Json(RevealPhoneBody { field: RevealField::FromNumber }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .map(|v| v.to_str().unwrap()),
            Some("no-store, private")
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["field"], "from_number");
        assert_eq!(value["value"], "+1234567890");
    }

    /// Fixture with `[cipher.masking] enabled` and a tiny reveal budget.
    async fn new_masked_fixture_with_limit(limit: u32) -> CipheredViewFixture {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.database_url =
            format!("sqlite://{}/console.db?mode=rwc", dir.path().to_string_lossy());
        config.callrecord = Some(crate::config::CallRecordConfig {
            channel_capacity: 16,
            batch_size: 8,
            track_queue_latency: false,
            fallback_replay_interval_secs: 0,
            fallback_replay_batch: 1,
            fallback_dir: None,
            storage: crate::config::CallRecordStorageConfig::Local {
                root: dir.path().to_string_lossy().into_owned(),
            },
        });
        config.cipher = Some(crate::config::CipherConfig {
            http: None,
            masking: Some(crate::config::MaskingConfig {
                enabled: true,
                reveal_rate_limit_per_min: limit,
            }),
            value_markers: Vec::new(),
            on_encode_error: Default::default(),
        });
        let app = AppStateBuilder::new()
            .with_config(config)
            .with_skip_sip_bind()
            .with_cipher(fixture_handles())
            .build()
            .await
            .unwrap();
        let db = app.db().clone();
        Migrator::up(&db, None).await.unwrap();
        let state = ConsoleState::initialize(db, ConsoleConfig::default(), None)
            .await
            .unwrap();
        state.set_app_state(Some(Arc::downgrade(&app)));
        CipheredViewFixture { state, _dir: dir }
    }

    #[tokio::test]
    async fn reveal_rate_limit_blocks_burst() {
        let fixture = new_masked_fixture_with_limit(2).await;
        let db = fixture.state.db().clone();
        insert_enveloped_row(&db, "rv-rate-1", "+1234567890", "+0987654321").await;
        for _ in 0..2 {
            let response = reveal_call_record_phone(
                AxumPath("rv-rate-1".into()),
                State(fixture.state.clone()),
                AuthRequired(superuser()),
            HeaderMap::new(),
                Json(RevealPhoneBody { field: RevealField::FromNumber }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        let response = reveal_call_record_phone(
            AxumPath("rv-rate-1".into()),
            State(fixture.state.clone()),
            AuthRequired(superuser()),
            HeaderMap::new(),
            Json(RevealPhoneBody { field: RevealField::FromNumber }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    /// The audit line must carry the who/what facts and must never contain
    /// the revealed value itself.
    #[tokio::test]
    async fn reveal_audit_line_omits_the_value() {
        struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for LogWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let output = log.clone();
        // Keep callsite interest dynamic while parallel tests use other
        // dispatches (process-global interest cache) — see the sibling
        // sipflow capture test for the full rationale.
        let _interest = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false).without_time()
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || LogWriter(output.clone())).finish();
        let _log_guard = tracing::subscriber::set_default(subscriber);
        // Defeat the process-global callsite interest cache: a sibling test
        // may have executed the audit callsite without a subscriber first,
        // caching it as Never for every later dispatch.
        tracing::callsite::rebuild_interest_cache();

        let fixture = CipheredViewFixture::new().await;
        let db = fixture.state.db().clone();
        insert_enveloped_row(&db, "rv-audit-1", "+1234567890", "+0987654321").await;
        let response = reveal_call_record_phone(
            AxumPath("rv-audit-1".into()),
            State(fixture.state.clone()),
            AuthRequired(superuser()),
            HeaderMap::new(),
            Json(RevealPhoneBody { field: RevealField::FromNumber }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let captured = String::from_utf8_lossy(&log.lock().unwrap().clone()).to_string();
        assert!(captured.contains("audit::reveal_phone"), "{captured}");
        assert!(captured.contains("operator_username=admin"), "{captured}");
        assert!(captured.contains("field=\"from_number\""), "{captured}");
        assert!(!captured.contains("+1234567890"), "audit must not contain the value: {captured}");
    }

    /// Protocol-level batch rejection: an array body must be rejected by the
    /// deserializer before any handler logic runs.
    #[tokio::test]
    async fn reveal_rejects_batch_body() {
        use crate::console::middleware::ApiTokenAuth;
        use axum::{Extension, body::Body, http::Request};
        use tower::ServiceExt;

        let fixture = CipheredViewFixture::new().await;
        let db = fixture.state.db().clone();
        insert_enveloped_row(&db, "rv-batch-1", "+1234567890", "+0987654321").await;
        let router = urls()
            .with_state(fixture.state.clone())
            .layer(Extension(ApiTokenAuth(superuser())));
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/call-records/rv-batch-1/reveal-phone")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!([
                            {"field": "from_number"},
                            {"field": "to_number"}
                        ])
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            response.status().is_client_error(),
            "batch reveal must be rejected: {}",
            response.status()
        );
    }

    /// The console toggle persists `[cipher.masking].enabled` into the
    /// on-disk raw document and preserves cipher envelopes byte-for-byte.
    #[tokio::test]
    async fn masking_toggle_persists_and_preserves_envelopes() {
        use crate::console::middleware::ApiTokenAuth;
        use axum::{Extension, body::Body, http::Request};
        use tower::ServiceExt;

        let _guard = crate::shutdown::drain_state_lock();
        crate::shutdown::reset_for_tests();
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[proxy]\naddr = \"127.0.0.1\"\n\n[console]\nsession_secret = \"e1.cfg.sk-real\"\n",
        )
        .unwrap();
        let mut config = Config::default();
        config.database_url =
            format!("sqlite://{}/console.db?mode=rwc", dir.path().to_string_lossy());
        let app = AppStateBuilder::new()
            .with_config(config)
            .with_skip_sip_bind()
            .with_config_metadata(
                Some(config_path.to_string_lossy().into_owned()),
                Utc::now(),
            )
            .build()
            .await
            .unwrap();
        let db = app.db().clone();
        Migrator::up(&db, None).await.unwrap();
        let state = ConsoleState::initialize(db, ConsoleConfig::default(), None)
            .await
            .unwrap();
        state.set_app_state(Some(Arc::downgrade(&app)));

        let router = urls()
            .with_state(state.clone())
            .layer(Extension(ApiTokenAuth(superuser())));
        let response = router
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/call-records/masking")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({ "enabled": true }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        assert!(app.reload_requested.load(std::sync::atomic::Ordering::Relaxed));
        tokio::time::timeout(std::time::Duration::from_secs(2), app.token().cancelled())
            .await
            .expect("masking must actually schedule the requested reload");
        let edited = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            edited.contains("enabled = true"),
            "toggle must persist on disk: {edited}"
        );
        assert!(
            edited.contains("e1.cfg.sk-real"),
            "envelope must survive the toggle: {edited}"
        );
    }

    // ── Review fixes: audit client_ip, one batch per page, sip-flow gate,
    //    exact-match query candidates, default write-policy wiring ────────

    /// Capture INFO logs into a shared buffer for the returned guards'
    /// lifetimes. The live `NoSubscriber` dispatch keeps the callsite
    /// interest cache re-evaluated while the capturing subscriber is the
    /// thread default.
    fn audit_log_sink() -> (
        Arc<std::sync::Mutex<Vec<u8>>>,
        tracing::Dispatch,
        tracing::subscriber::DefaultGuard,
    ) {
        struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for LogWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let output = log.clone();
        let interest = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || LogWriter(output.clone()))
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        (log, interest, guard)
    }

    fn captured_log(log: &Arc<std::sync::Mutex<Vec<u8>>>) -> String {
        String::from_utf8_lossy(&log.lock().unwrap()).to_string()
    }

    /// Review BUG-8: the reveal audit line carries the operator's client IP
    /// (forwarded headers first) and still never the revealed value.
    #[tokio::test]
    async fn reveal_audit_records_the_client_ip() {
        let (log, _interest, _log_guard) = audit_log_sink();

        let fixture = CipheredViewFixture::new().await;
        let db = fixture.state.db().clone();
        insert_enveloped_row(&db, "rv-ip-1", "+1234567890", "+0987654321").await;

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.9, 10.0.0.1"),
        );
        let response = reveal_call_record_phone(
            AxumPath("rv-ip-1".into()),
            State(fixture.state.clone()),
            AuthRequired(superuser()),
            headers,
            Json(RevealPhoneBody {
                field: RevealField::FromNumber,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["value"], "+1234567890");

        let captured = captured_log(&log);
        assert!(captured.contains("audit::reveal_phone"), "{captured}");
        assert!(captured.contains("client_ip=203.0.113.9"), "{captured}");
        assert!(
            !captured.contains("+1234567890"),
            "audit must not contain the value: {captured}"
        );
    }

    /// The sip-flow audit line is written when a flow is actually returned
    /// (review 2026-12-14 #11): an unknown record or a record without a
    /// flow source answers 404 — an attempt, not a download — and the line
    /// names the resolved record, not the path argument.
    #[tokio::test]
    async fn sip_flow_download_is_audited_only_when_the_flow_is_returned() {
        let (log, _interest, _log_guard) = audit_log_sink();

        let fixture = CipheredViewFixture::new().await;
        let db = fixture.state.db().clone();
        // A record with no flow source (no archived artifact, no SIP
        // server in this fixture).
        insert_enveloped_row(&db, "sf-noflow", "1001", "2002").await;
        // A record whose flow is an archived JSONL file on disk.
        let flow_path = fixture._dir.path().join("flow.jsonl");
        std::fs::write(
            &flow_path,
            "{\"timestamp\":1,\"payload\":\"INVITE sip:bob@pbx SIP/2.0\\r\\n\"}\n",
        )
        .unwrap();
        let mut with_flow = insert_enveloped_row(&db, "sf-audit-ok", "1001", "2002").await;
        let mut active: call_record::ActiveModel = with_flow.clone().into();
        active.metadata = Set(Some(json!({"sipflow_jsonl": flow_path.to_string_lossy()})));
        active.updated_at = Set(Utc::now());
        with_flow = active.update(&db).await.unwrap();

        async fn status_of(state: &Arc<ConsoleState>, identifier: &str) -> StatusCode {
            download_call_record_sip_flow(
                AxumPath(identifier.to_string()),
                Query(SipFlowRequestQuery::default()),
                State(state.clone()),
                AuthRequired(superuser()),
                HeaderMap::new(),
            )
            .await
            .status()
        }
        assert_eq!(
            status_of(&fixture.state, "sf-missing").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_of(&fixture.state, "sf-noflow").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_of(&fixture.state, "sf-audit-ok").await,
            StatusCode::OK
        );

        let captured = captured_log(&log);
        let downloads: Vec<&str> = captured
            .lines()
            .filter(|line| line.contains("call-record sip flow downloaded"))
            .collect();
        assert_eq!(downloads.len(), 1, "{captured}");
        let line = downloads[0];
        assert!(
            line.contains(&format!("record_id={}", with_flow.id)),
            "the audit names the resolved record: {line}"
        );
        assert!(line.contains("call_id=sf-audit-ok"), "{line}");
        assert!(!line.contains("sf-noflow") && !line.contains("sf-missing"), "{line}");
    }

    /// Review BUG-8: the paginated list deciphers the whole page with ONE
    /// batched cipher call and never emits envelopes.
    #[tokio::test]
    async fn paginated_list_deciphers_the_page_in_one_batch() {
        let cipher = FakeCipher::new("e1.cdr.");
        let (app, _dir) = cipher_app(cdr_handles(cipher.clone())).await;
        let state = ConsoleState::initialize(
            app.db().clone(),
            ConsoleConfig::default(),
            None,
        )
        .await
        .unwrap();
        state.set_app_state(Some(Arc::downgrade(&app)));

        let db = state.db().clone();
        for n in 1..=4 {
            call_record::ActiveModel {
                call_id: Set(format!("page-enc-{n}")),
                direction: Set("inbound".into()),
                status: Set("completed".into()),
                started_at: Set(Utc::now()),
                duration_secs: Set(5),
                from_number: Set(Some(format!("e1.cdr.+123456789{n}"))),
                to_number: Set(Some("e1.cdr.+0987654321".into())),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
        }

        let response = query_call_records(
            State(state.clone()),
            AuthRequired(superuser()),
            Json(forms::ListQuery::<QueryCallRecordFilters> {
                filters: Some(QueryCallRecordFilters {
                    all_legs: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body).to_string();
        assert!(!text.contains("e1.cdr."), "envelopes leaked to the list: {text}");
        assert!(text.contains("+1234567891"));
        assert_eq!(cipher.calls().1, 1, "one decode batch for the whole page");
    }

    /// A list fixture with four CDRs: primary ones started 50 days, 40 days
    /// and an hour ago, and a child leg of another call an hour ago (hidden
    /// unless `all_legs` is set). Returns the state, the 40-day row's start
    /// date and the fixture directory, which must outlive the state: the
    /// pool opens connections by path while the test runs.
    async fn list_window_state() -> (Arc<ConsoleState>, NaiveDate, tempfile::TempDir) {
        let cipher = FakeCipher::new("e1.cdr.");
        let (app, dir) = cipher_app(cdr_handles(cipher)).await;
        let state = ConsoleState::initialize(
            app.db().clone(),
            ConsoleConfig::default(),
            None,
        )
        .await
        .unwrap();
        state.set_app_state(Some(Arc::downgrade(&app)));
        let db = state.db().clone();
        let old_start = Utc::now() - chrono::Duration::days(40);
        let recent = Utc::now() - chrono::Duration::hours(1);
        for (call_id, started_at, session_id) in [
            ("win-old", old_start, None),
            ("win-older", old_start - chrono::Duration::days(10), None),
            ("win-recent", recent, None),
            ("win-child", recent, Some("another-root".into())),
        ] {
            call_record::ActiveModel {
                call_id: Set(call_id.to_string()),
                session_id: Set(session_id),
                direction: Set("inbound".into()),
                status: Set("completed".into()),
                started_at: Set(started_at),
                duration_secs: Set(5),
                from_number: Set(Some("+12345678901".into())),
                to_number: Set(Some("+0987654321".into())),
                created_at: Set(started_at),
                updated_at: Set(started_at),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
        }
        (state, old_start.date_naive(), dir)
    }

    /// Calls the list handler the way the console page does and reduces the
    /// answer to the listed call ids.
    async fn list_window_request(
        state: Arc<ConsoleState>,
        filters: Option<QueryCallRecordFilters>,
        page: u32,
        per_page: u32,
    ) -> (StatusCode, Value) {
        let response = query_call_records(
            State(state),
            AuthRequired(superuser()),
            Json(forms::ListQuery::<QueryCallRecordFilters> {
                filters,
                page,
                per_page,
                // The page never asks for fewer than five rows per page; the
                // page-by-page check below walks one row at a time.
                per_page_min: 1,
                ..Default::default()
            }),
        )
        .await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let ids: Vec<String> = body["items"]
            .as_array()
            .unwrap_or_else(|| panic!("list response without items: {body}"))
            .iter()
            .map(|item| item["call_id"].as_str().unwrap().to_string())
            .collect();
        (status, json!({ "ids": ids, "body": body }))
    }

    async fn list_first_page(
        state: Arc<ConsoleState>,
        filters: Option<QueryCallRecordFilters>,
    ) -> (StatusCode, Value) {
        list_window_request(state, filters, 1, 20).await
    }

        #[tokio::test]
        async fn daily_cdr_list_rejects_cross_file_ranges_and_uses_writer_date() {
            use crate::config::{CallRecordConfig, CallRecordStorageConfig, RotationMode};
            use sea_orm::ConnectionTrait;
            let (state, day, dir) = list_window_state().await;
            let cfg = CallRecordConfig {
                storage: CallRecordStorageConfig::Database {
                    database_url: Some(format!("sqlite://{}/daily.db", dir.path().display())),
                    table_name: "rustpbx_call_records".into(),
                    skip_create_table: true,
                    rotate: RotationMode::Daily,
                },
                ..Default::default()
            };
            let daily =
                ConsoleState::initialize(state.db().clone(), ConsoleConfig::default(), Some(cfg))
                    .await
                    .unwrap();
            let filters = QueryCallRecordFilters {
                date_from: Some("2000-01-01".into()),
                date_to: Some(day.to_string()),
                ..Default::default()
            };
            let response = query_call_records(
                State(daily.clone()),
                AuthRequired(superuser()),
                Json(forms::ListQuery {
                    filters: Some(filters.clone()),
                    ..Default::default()
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let csv = export_call_records_csv(
                State(daily.clone()),
                AuthRequired(superuser()),
                Query(filters),
            )
            .await;
            assert_eq!(csv.status(), StatusCode::BAD_REQUEST);
            assert!(daily.cdr_conn_cache.is_empty());
            let path = dir
                .path()
                .join(format!("daily-{}.db", day.format("%Y%m%d")));
            state
                .db()
                .execute_raw(sea_orm::Statement::from_sql_and_values(
                    sea_orm::DbBackend::Sqlite,
                    "VACUUM INTO ?",
                    [path.to_string_lossy().into_owned().into()],
                ))
                .await
                .unwrap();
            let single = QueryCallRecordFilters {
                date_to: Some(day.to_string()),
                ..Default::default()
            };
            let (status, body) = list_first_page(daily.clone(), Some(single.clone())).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["ids"], json!(["win-old"]));
            let csv =
                export_call_records_csv(State(daily), AuthRequired(superuser()), Query(single))
                    .await;
            assert_eq!(csv.status(), StatusCode::OK);
        }

    /// A list that names no start date used to read the whole table (the
    /// unbounded COUNT and summary of the 2026-12-24 PRD slow log). It reads
    /// the list window instead, with or without a filters object, and says
    /// which start date it applied.
    #[tokio::test]
    async fn list_without_a_start_date_reads_the_default_window() {
        for filters in [
            None,
            Some(QueryCallRecordFilters::default()),
            // A start date that does not parse counts as absent.
            Some(QueryCallRecordFilters {
                date_from: Some("yesterday".into()),
                ..Default::default()
            }),
        ] {
            let (state, _old_day, _dir) = list_window_state().await;
            let (status, listed) = list_first_page(state, filters.clone()).await;
            assert_eq!(status, StatusCode::OK, "{filters:?}");
            assert_eq!(listed["ids"], json!(["win-recent"]), "{filters:?}");
            assert_eq!(listed["body"]["total_items"], 1, "{filters:?}");
            assert_eq!(listed["body"]["summary"]["total"], 1, "{filters:?}");
            let from = listed["body"]["default_date_from"]
                .as_str()
                .unwrap_or_else(|| panic!("the applied window is reported: {filters:?}"));
            // The handler and this line sample `now` apart; a day of slack
            // keeps a midnight between them from failing the test.
            let expected = Utc::now() - chrono::Duration::days(LIST_WINDOW_DAYS);
            let applied = NaiveDate::parse_from_str(from, "%Y-%m-%d").unwrap();
            assert!(
                (applied - expected.date_naive()).num_days().abs() <= 1,
                "applied window start {applied}, expected around {expected}; filters {filters:?}"
            );
        }
    }

    /// The window ends at an `end date` when the request names one, a search
    /// keeps its own wider window, and an explicit start date reads on from
    /// there (the whole history when it is early enough).
    #[tokio::test]
    async fn list_window_follows_the_end_date_and_an_explicit_start_date_wins() {
        // Only an end date, the 40-day row's day: the seven days before it
        // (the 50-day row is outside that window).
        let (state, old_day, _dir) = list_window_state().await;
        let (status, listed) = list_first_page(
            state,
            Some(QueryCallRecordFilters {
                date_to: Some(old_day.to_string()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["ids"], json!(["win-old"]));
        assert_eq!(
            listed["body"]["default_date_from"],
            json!((old_day - chrono::Duration::days(LIST_WINDOW_DAYS)).to_string())
        );

        // A search for the number both rows carry reads the search window.
        let (state, _old_day, _dir) = list_window_state().await;
        let (status, listed) = list_first_page(
            state,
            Some(QueryCallRecordFilters {
                q: Some("+0987654321".into()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["ids"], json!(["win-recent"]));
        let from = listed["body"]["default_date_from"].as_str().unwrap();
        let applied = NaiveDate::parse_from_str(from, "%Y-%m-%d").unwrap();
        let expected = Utc::now() - chrono::Duration::days(SEARCH_WINDOW_DAYS);
        assert!(
            (applied - expected.date_naive()).num_days().abs() <= 1,
            "search window start {applied}, expected around {expected}"
        );

        // An explicit start date: every primary row, and no default to
        // report.
        let (state, _old_day, _dir) = list_window_state().await;
        let dated = Some(QueryCallRecordFilters {
            date_from: Some("2000-01-01".into()),
            ..Default::default()
        });
        let (status, listed) = list_first_page(state.clone(), dated.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["ids"], json!(["win-recent", "win-old", "win-older"]));
        assert_eq!(listed["body"]["default_date_from"], Value::Null);

        // Page by page, one row per page: the same total and page count on
        // every page (both come from the summary's COUNT), newest first, and
        // a page past the end is clamped to the last one.
        let all = ["win-recent", "win-old", "win-older"];
        for (page, expected_id, expected_page) in
            [(1, all[0], 1), (2, all[1], 2), (3, all[2], 3), (5, all[2], 3)]
        {
            let (status, listed) = list_window_request(state.clone(), dated.clone(), page, 1).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(listed["ids"], json!([expected_id]), "page {page}");
            assert_eq!(listed["body"]["page"], expected_page, "page {page}");
            assert_eq!(listed["body"]["total_items"], 3, "page {page}");
            assert_eq!(listed["body"]["total_pages"], 3, "page {page}");
            assert_eq!(listed["body"]["summary"]["total"], 3, "page {page}");
        }
    }

    /// Over the handler: "contains" lists both numbers that carry the
    /// filter, an exact request only the whole number.
    #[tokio::test]
    async fn number_filters_match_exactly_over_the_list() {
        let cipher = FakeCipher::new("e1.cdr.");
        let (app, _dir) = cipher_app(cdr_handles(cipher)).await;
        let state = ConsoleState::initialize(
            app.db().clone(),
            ConsoleConfig::default(),
            None,
        )
        .await
        .unwrap();
        state.set_app_state(Some(Arc::downgrade(&app)));
        for (call_id, to_number) in [("num-short", "+0987654321"), ("num-long", "+09876543210")] {
            call_record::ActiveModel {
                call_id: Set(call_id.to_string()),
                direction: Set("inbound".into()),
                status: Set("completed".into()),
                started_at: Set(Utc::now()),
                duration_secs: Set(5),
                from_number: Set(Some("+12345678901".into())),
                to_number: Set(Some(to_number.into())),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(state.db())
            .await
            .unwrap();
        }

        // Both numbers carry the filter, newest first (the two rows are
        // inserted a moment apart).
        let sorted = |listed: &Value| {
            let mut ids: Vec<String> = serde_json::from_value(listed["ids"].clone()).unwrap();
            ids.sort();
            ids
        };
        let (status, listed) = list_first_page(
            state.clone(),
            Some(QueryCallRecordFilters {
                callee: Some("+0987654321".into()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sorted(&listed), vec!["num-long", "num-short"]);

        let (status, listed) = list_first_page(
            state,
            Some(QueryCallRecordFilters {
                callee: Some("+0987654321".into()),
                callee_exact: Some(true),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sorted(&listed), vec!["num-short"]);
        assert_eq!(listed["body"]["summary"]["total"], 1);
    }

    /// Every request shape against the window rule, including the one caller
    /// that must stay unbounded (the CSV export).
    #[test]
    fn default_started_at_bound_follows_the_request_shape() {
        let empty = QueryCallRecordFilters::default();
        let now = Utc::now();
        let near = |bound: Option<DateTime<Utc>>, days: i64, end: DateTime<Utc>| {
            let bound = bound.expect("a window applies");
            let expected = end - chrono::Duration::days(days);
            assert!(
                (bound - expected).num_seconds().abs() <= 5,
                "{bound} is not {expected}"
            );
        };

        // List: its window. Export: nothing.
        near(
            default_started_at_bound(&empty, Some(LIST_WINDOW_DAYS)),
            LIST_WINDOW_DAYS,
            now,
        );
        assert_eq!(default_started_at_bound(&empty, None), None);

        // A search keeps the search window whatever the caller passes.
        let search = QueryCallRecordFilters {
            q: Some("123".into()),
            ..Default::default()
        };
        near(
            default_started_at_bound(&search, Some(LIST_WINDOW_DAYS)),
            SEARCH_WINDOW_DAYS,
            now,
        );
        near(
            default_started_at_bound(&search, None),
            SEARCH_WINDOW_DAYS,
            now,
        );

        // The window ends at `date_to` (end of that day).
        let end_only = QueryCallRecordFilters {
            date_to: Some("2026-11-20".into()),
            ..Default::default()
        };
        assert_eq!(
            default_started_at_bound(&end_only, Some(LIST_WINDOW_DAYS)),
            Some("2026-11-13T23:59:59Z".parse().unwrap())
        );
        let search_to_end = QueryCallRecordFilters {
            q: Some("123".into()),
            date_to: Some("2026-11-20".into()),
            ..Default::default()
        };
        assert_eq!(
            default_started_at_bound(&search_to_end, Some(LIST_WINDOW_DAYS)),
            Some("2026-10-21T23:59:59Z".parse().unwrap())
        );

        // An explicit start date is the bound; there is no default to add.
        let dated = QueryCallRecordFilters {
            date_from: Some("2026-01-02".into()),
            ..Default::default()
        };
        assert_eq!(default_started_at_bound(&dated, Some(LIST_WINDOW_DAYS)), None);

        // The list condition carries the window, the export condition does not.
        let sql = |default_days| {
            use sea_orm::sea_query::SqliteQueryBuilder;
            let condition = build_condition(
                &Some(empty.clone()),
                &QueryCandidates::default(),
                sea_orm::DbBackend::Sqlite,
                default_days,
            );
            let mut stmt = sea_orm::sea_query::SelectStatement::new();
            stmt.from(CallRecordEntity).cond_where(condition);
            stmt.to_string(SqliteQueryBuilder)
        };
        assert!(
            sql(Some(LIST_WINDOW_DAYS)).contains("started_at"),
            "{}",
            sql(Some(LIST_WINDOW_DAYS))
        );
        assert!(!sql(None).contains("started_at"), "{}", sql(None));
    }

    /// The caller and callee filters match "contains" by default and compare
    /// the whole number when asked to; the encrypted candidates take part
    /// either way.
    #[test]
    fn number_filters_match_exactly_on_request() {
        let sql = |caller_exact, callee_exact, candidates: &QueryCandidates| {
            use sea_orm::sea_query::SqliteQueryBuilder;
            let filters = QueryCallRecordFilters {
                caller: Some("13812348000".into()),
                callee: Some("0987654321".into()),
                caller_exact,
                callee_exact,
                ..Default::default()
            };
            let condition = build_condition(
                &Some(filters),
                candidates,
                sea_orm::DbBackend::Sqlite,
                None,
            );
            let mut stmt = sea_orm::sea_query::SelectStatement::new();
            stmt.from(CallRecordEntity).cond_where(condition);
            stmt.to_string(SqliteQueryBuilder)
        };

        let contains = sql(None, None, &QueryCandidates::default());
        assert!(contains.contains("LIKE '%13812348000%'"), "{contains}");
        assert!(contains.contains("LIKE '%0987654321%'"), "{contains}");
        assert!(!contains.contains("= '13812348000'"), "{contains}");

        let exact = sql(Some(true), Some(true), &QueryCandidates::default());
        assert!(exact.contains("= '13812348000'"), "{exact}");
        assert!(exact.contains("= '0987654321'"), "{exact}");
        assert!(!exact.contains("LIKE"), "{exact}");

        // One side exact, the other still "contains".
        let mixed = sql(Some(true), Some(false), &QueryCandidates::default());
        assert!(mixed.contains("= '13812348000'"), "{mixed}");
        assert!(mixed.contains("LIKE '%0987654321%'"), "{mixed}");

        let candidates = QueryCandidates {
            callee: vec!["e1.cdr.0987654321".into()],
            ..Default::default()
        };
        let exact_with_cipher = sql(None, Some(true), &candidates);
        assert!(exact_with_cipher.contains("= '0987654321'"), "{exact_with_cipher}");
        assert!(
            exact_with_cipher.contains("e1.cdr.0987654321"),
            "the encrypted form of the number still matches: {exact_with_cipher}"
        );
    }

    /// The page total is the summary's COUNT: one aggregate and one page
    /// fetch, no COUNT of its own.
    #[tokio::test]
    async fn list_page_and_summary_share_one_count() {
        let summary_row: std::collections::BTreeMap<String, sea_orm::Value> = [
            ("total", 12i64),
            ("answered", 3),
            ("missed", 1),
            ("failed", 0),
            ("inbound", 12),
            ("outbound", 0),
            ("transcribed", 0),
            ("total_secs", 600),
            ("unique_dids", 4),
        ]
        .into_iter()
        .map(|(column, value)| (column.to_string(), sea_orm::Value::BigInt(Some(value))))
        .chain([("avg_secs".to_string(), sea_orm::Value::Double(Some(50.0)))])
        .collect();
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Sqlite)
            .append_query_results([vec![summary_row]])
            .append_query_results([Vec::<CallRecordModel>::new()])
            .into_connection();
        let log_db = db.clone();
        let query = forms::ListQuery::<QueryCallRecordFilters> {
            per_page: 5,
            ..Default::default()
        };

        let (summary, page) = summary_and_page(&db, CallRecordEntity::find(), Condition::all(), &query)
            .await
            .unwrap();

        let log = log_db.into_transaction_log();
        assert_eq!(log.len(), 2, "the summary aggregate and the page: {log:?}");
        let aggregate = log[0].statements()[0].sql.clone();
        assert!(
            aggregate.contains("COUNT(") && aggregate.contains("SUM("),
            "the summary aggregate runs first: {aggregate}"
        );
        let page_sql = log[1].statements()[0].sql.clone();
        assert!(page_sql.contains("LIMIT"), "then the page fetch: {page_sql}");
        assert_eq!((page.total_items, page.total_pages), (12, 3));
        assert_eq!(summary["total"], 12);
    }

    /// Review BUG-6: the raw SIP flow carries plaintext numbers, so the
    /// download demands the same dedicated permission as reveal-phone.
    #[tokio::test]
    async fn sip_flow_download_requires_the_reveal_permission() {
        use crate::console::middleware::ApiTokenAuth;
        use axum::{Extension, body::Body, http::Request};
        use tower::ServiceExt;

        let fixture = CipheredViewFixture::new().await;
        let router = urls()
            .with_state(fixture.state.clone())
            .layer(Extension(ApiTokenAuth(unprivileged_user())));
        let response = router
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/call-records/any-call/sip-flow")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    /// Deterministic encryption: the list filter asks the cipher for the
    /// ciphertext forms of the number terms and matches them exactly; the
    /// literal term stays for legacy plaintext rows. On MySQL, `BINARY` is
    /// added alongside `IN (...)` so `utf8mb4_unicode_ci` stays index-backed
    /// and case-sensitive. Without candidates the SQL is unchanged.
    #[tokio::test]
    async fn build_condition_matches_query_candidates() {
        let filters = QueryCallRecordFilters {
            q: Some("13812348000".into()),
            caller: Some("13812348000".into()),
            callee: Some("0987654321".into()),
            ..Default::default()
        };

        let without = QueryCandidates::default();
        let sqlite_sql = |candidates: &QueryCandidates| {
            use sea_orm::sea_query::SqliteQueryBuilder;
            let condition =
                build_condition(&Some(filters.clone()), candidates, sea_orm::DbBackend::Sqlite, None);
            let mut stmt = sea_orm::sea_query::SelectStatement::new();
            stmt.from(CallRecordEntity).cond_where(condition);
            stmt.to_string(SqliteQueryBuilder)
        };
        let plain = sqlite_sql(&without);
        assert!(!plain.contains(" IN ("), "{plain}");

        let candidates = QueryCandidates {
            q: vec!["e1.cdr.13812348000".into()],
            caller: vec!["e1.cdr.13812348000".into()],
            callee: vec!["e1.cdr.0987654321".into()],
        };
        let with = sqlite_sql(&candidates);
        assert!(with.contains("IN ("), "{with}");
        assert!(with.contains("e1.cdr.13812348000"), "{with}");
        assert!(with.contains("e1.cdr.0987654321"), "{with}");
        assert!(
            !with.contains("BINARY"),
            "sqlite must not emit MySQL BINARY: {with}"
        );
        // The literal terms are kept for plaintext rows.
        assert!(with.contains("13812348000") && with.contains("0987654321"));

        let mysql_sql = {
            use sea_orm::sea_query::MysqlQueryBuilder;
            let condition = build_condition(&Some(filters), &candidates, sea_orm::DbBackend::MySql, None);
            let mut stmt = sea_orm::sea_query::SelectStatement::new();
            stmt.from(CallRecordEntity).cond_where(condition);
            stmt.to_string(MysqlQueryBuilder)
        };
        assert!(mysql_sql.contains("BINARY `from_number` IN ("), "{mysql_sql}");
        assert!(mysql_sql.contains("BINARY `to_number` IN ("), "{mysql_sql}");
    }

    /// Custom in-process format (no `e1.` prefix): the whole call-record page
    /// works end-to-end without any hardcoded `e1.` prefix check.
    #[tokio::test]
    async fn custom_non_e1_cipher_format_works_end_to_end() {
        let cipher = FakeCipher::new("MYKMS:");
        let (app, _dir) = cipher_app(cdr_handles(cipher.clone())).await;
        let state = ConsoleState::initialize(
            app.db().clone(),
            ConsoleConfig::default(),
            None,
        )
        .await
        .unwrap();
        state.set_app_state(Some(Arc::downgrade(&app)));

        let db = state.db().clone();
        call_record::ActiveModel {
            call_id: Set("custom-fmt-1".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(5),
            from_number: Set(Some("MYKMS:13812348000".into())),
            to_number: Set(Some("MYKMS:0987654321".into())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        let response = query_call_records(
            State(state),
            AuthRequired(superuser()),
            Json(forms::ListQuery::<QueryCallRecordFilters> {
                filters: Some(QueryCallRecordFilters {
                    all_legs: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body).to_string();
        assert!(!text.contains("MYKMS:"), "custom ciphertext leaked: {text}");
        assert!(text.contains("13812348000"), "{text}");
        assert_eq!(cipher.calls().1, 1);
    }

    /// Deterministic cipher with an OPAQUE envelope (the value is reversed
    /// into it): a plaintext `LIKE` must not be able to match the stored
    /// form — that is what tells the candidate match apart from luck. An
    /// envelope that embeds its plaintext would match `LIKE '%N%'` by
    /// itself and hide the defect this fixture exists to expose.
    struct OpaqueCipher;

    impl OpaqueCipher {
        fn envelop(value: &str) -> String {
            if value.is_empty() {
                String::new()
            } else {
                format!("e1.cdr.{}", value.chars().rev().collect::<String>())
            }
        }
    }

    #[async_trait::async_trait]
    impl rustpbx_crypto::FieldCipher for OpaqueCipher {
        fn is_encoded(&self, value: &str) -> bool {
            value.starts_with("e1.cdr.")
        }

        async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values.iter().map(|v| Self::envelop(v)).collect())
        }

        async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values
                .iter()
                .map(|v| {
                    v.strip_prefix("e1.cdr.")
                        .map(|payload| payload.chars().rev().collect())
                        .unwrap_or_else(|| v.to_string())
                })
                .collect())
        }

        async fn encode_for_query(&self, plaintext: &str) -> anyhow::Result<Vec<String>> {
            Ok(vec![Self::envelop(plaintext)])
        }
    }

    /// The same number in two filters: each filter must keep its own
    /// ciphertext candidates. `q=N&caller=N` used to hand the candidates
    /// to `q` and leave `caller` with the plaintext `LIKE` alone, which
    /// filtered every encrypted row out (review 2026-12-14 #6).
    #[tokio::test]
    async fn same_number_in_two_filters_still_matches_encrypted_rows() {
        let (app, _dir) = cipher_app(cdr_handles(Arc::new(OpaqueCipher))).await;
        let state = ConsoleState::initialize(
            app.db().clone(),
            ConsoleConfig::default(),
            None,
        )
        .await
        .unwrap();
        state.set_app_state(Some(Arc::downgrade(&app)));
        let db = state.db().clone();
        let stored = |plain: &str| Some(OpaqueCipher::envelop(plain));
        call_record::ActiveModel {
            call_id: Set("cv-dup-term".into()),
            direction: Set("inbound".into()),
            status: Set("completed".into()),
            started_at: Set(Utc::now()),
            duration_secs: Set(10),
            from_number: Set(stored("13812348000")),
            to_number: Set(stored("0987654321")),
            caller_uri: Set(stored("13812348000")),
            callee_uri: Set(stored("0987654321")),
            rewrite_original_from: Set(stored("13812348000")),
            rewrite_original_to: Set(stored("0987654321")),
            has_transcript: Set(false),
            transcript_status: Set("pending".into()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert the encrypted row");
        assert!(
            !OpaqueCipher::envelop("13812348000").contains("13812348000"),
            "the fixture envelope must not embed its plaintext"
        );

        let response = query_call_records(
            State(state),
            AuthRequired(superuser()),
            Json(forms::ListQuery::<QueryCallRecordFilters> {
                filters: Some(QueryCallRecordFilters {
                    q: Some("13812348000".into()),
                    caller: Some("13812348000".into()),
                    all_legs: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body).to_string();
        assert!(
            text.contains("cv-dup-term"),
            "the encrypted row must match both filters: {text}"
        );
        assert!(text.contains("13812348000"), "the row is deciphered: {text}");
        assert!(!text.contains("e1.cdr."), "no envelope may leak: {text}");
    }

    /// Review 2026-12-16 P1: the cdr-json download carries decrypted nested
    /// bags, so it demands the same dedicated permission as reveal-phone /
    /// sip-flow and leaves an audit line (field = "cdr_json") — the gate
    /// and the audit must never drift from the sip-flow pair.
    #[tokio::test]
    async fn cdr_json_download_requires_the_reveal_permission() {
        use crate::console::middleware::ApiTokenAuth;
        use axum::{Extension, body::Body, http::Request};
        use tower::ServiceExt;

        let fixture = CipheredViewFixture::new().await;
        let router = urls()
            .with_state(fixture.state.clone())
            .layer(Extension(ApiTokenAuth(unprivileged_user())));
        let response = router
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/call-records/any-call/cdr-json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    /// AppStateBuilder wires the default `Plaintext` write policy onto the
    /// enabled CDR cipher so an outage still keeps the CDR row instead of
    /// failing closed.
    #[tokio::test]
    async fn app_state_default_write_policy_keeps_cdr_on_outage() {
        let cipher = FakeCipher::failing("e1.cdr.");
        let (app, _dir) = cipher_app(cdr_handles(cipher)).await;
        let out = app
            .core
            .cipher
            .cdr
            .encode_many(&["13812348000"])
            .await
            .expect("default plaintext policy must absorb encode failure");
        assert_eq!(out, vec!["13812348000".to_string()]);
    }
}

}

// ── Reveal-phone narrow exit + masking toggle ─────────────────────────────
// Bulk reads never surface plaintext numbers (see
// `decipher_and_mask_record_views`); this section is the single audited
// plaintext exit. 0.5.1 has no DDL: the audit trail is a structured log
// line (target = "audit::reveal_phone"), never a table, and it never
// contains the revealed value.

/// Fields a single reveal request may target. Deserialized strictly: an
/// array body, unknown fields or multiple fields are rejected by serde.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum RevealField {
    FromNumber,
    ToNumber,
    CallerUri,
    CalleeUri,
}

impl RevealField {
    fn as_str(self) -> &'static str {
        match self {
            RevealField::FromNumber => "from_number",
            RevealField::ToNumber => "to_number",
            RevealField::CallerUri => "caller_uri",
            RevealField::CalleeUri => "callee_uri",
        }
    }

    fn column(&self, record: &CallRecordModel) -> Option<String> {
        match self {
            RevealField::FromNumber => record.from_number.clone(),
            RevealField::ToNumber => record.to_number.clone(),
            RevealField::CallerUri => record.caller_uri.clone(),
            RevealField::CalleeUri => record.callee_uri.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevealPhoneBody {
    field: RevealField,
}

/// Client IP for audit lines: forwarded headers first (the console sits
/// behind the same proxies as the reporting endpoints), `global` when
/// nothing usable is present.
fn client_ip_from(headers: &HeaderMap) -> String {
    for header in ["x-client-ip", "x-forwarded-for", "x-real-ip"] {
        if let Some(value) = headers.get(header).and_then(|v| v.to_str().ok()) {
            let first = value.split(',').next().unwrap_or(value).trim();
            if first.parse::<std::net::IpAddr>().is_ok() {
                return first.to_string();
            }
        }
    }
    "global".to_string()
}

/// Per-operator sliding window (requests in the last 60s) against the
/// configured per-minute limit. State lives on the ConsoleState instance —
/// bounded LRU, never a process global.
fn check_reveal_rate_limit(
    state: &ConsoleState,
    operator: &str,
    limit_per_min: u32,
) -> Option<Response> {
    let mut cache = state
        .reveal_rate_limiter
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = std::time::Instant::now();
    let window = cache
        .get_or_insert_mut(operator.to_string(), std::collections::VecDeque::new);
    while let Some(front) = window.front() {
        if now.duration_since(*front) > std::time::Duration::from_secs(60) {
            window.pop_front();
        } else {
            break;
        }
    }
    if window.len() as u32 >= limit_per_min.max(1) {
        return Some(
            (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "message": format!(
                        "reveal-phone rate limit exceeded ({} per minute)",
                        limit_per_min
                    )
                })),
            )
                .into_response(),
        );
    }
    window.push_back(now);
    None
}

/// The single audited plaintext exit: returns ONE field of ONE record to an
/// operator holding the dedicated `call_records/reveal_phone` permission,
/// rate-limited per operator, never cached.
async fn reveal_call_record_phone(
    AxumPath(identifier): AxumPath<String>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    headers: HeaderMap,
    Json(body): Json<RevealPhoneBody>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "call_records", "reveal_phone").await {
        return resp;
    }
    let Some(app) = state.app_state() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "message": "Application state is unavailable." })),
        )
            .into_response();
    };
    let limit = app
        .config()
        .cipher
        .as_ref()
        .and_then(|c| c.masking.as_ref())
        .map(|m| m.reveal_rate_limit_per_min)
        .unwrap_or(30);
    if let Some(resp) = check_reveal_rate_limit(&state, &user.username, limit) {
        return resp;
    }
    let record = match resolve_call_record_by_id_or_call_id(state.db(), &identifier).await {
        Ok(record) => record,
        Err(response) => return response,
    };
    let Some(stored) = body.field.column(&record).filter(|v| !v.is_empty()) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": format!("no value stored for {}", body.field.as_str()) })),
        )
            .into_response();
    };
    // Cipher on: decrypt this single envelope (one round-trip). Cipher off /
    // legacy plaintext: decode passes through unchanged.
    let plain = app
        .core
        .cipher
        .cdr
        .decode(&stored)
        .await
        .unwrap_or_else(|_| stored.clone());
    // Audit: the revealed value must never appear here.
    let client_ip = client_ip_from(&headers);
    tracing::info!(
        target: "audit::reveal_phone",
        operator_id = user.id,
        operator_username = %user.username,
        record_id = record.id,
        call_id = %record.call_id,
        field = body.field.as_str(),
        client_ip = %client_ip,
        "call-record phone revealed"
    );
    let mut response = (
        Json(json!({ "field": body.field.as_str(), "value": plain })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store, private"),
        );
    response
}

/// Current masking state (from the running config).
async fn get_call_record_masking(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "read").await {
        return resp;
    }
    let (enabled, limit) = state
        .config()
        .cipher
        .as_ref()
        .and_then(|c| c.masking.as_ref())
        .map(|m| (m.enabled, m.reveal_rate_limit_per_min))
        .unwrap_or((false, 30));
    (
        [(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store, private"),
        )],
        Json(json!({ "enabled": enabled, "reveal_rate_limit_per_min": limit })),
    )
        .into_response()
}

/// Toggle display masking. Persists `[cipher.masking].enabled` into the
/// on-disk raw document (cipher envelopes preserved — see the
/// `envelope_preservation_tests`) and triggers the reload that rebuilds the
/// app with the new masker.
async fn update_call_record_masking(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let enabled = match body.get("enabled").and_then(Value::as_bool) {
        Some(v) => v,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "message": "expected {\"enabled\": bool}" })),
            )
                .into_response();
        }
    };
    let path = match crate::console::config_helpers::get_config_path(&state) {
        Ok(path) => path,
        Err(response) => return response,
    };
    let mut doc = match crate::console::config_helpers::load_document(&path) {
        Ok(doc) => doc,
        Err(response) => return response,
    };
    doc["cipher"]["masking"]["enabled"] = toml_edit::value(enabled);
    let Some(app) = state.app_state() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if let Err(response) = crate::shutdown::request_reload(app, || {
        crate::console::config_helpers::persist_document(&path, doc.to_string())
    }) {
        return response;
    }
    (
        [(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store, private"),
        )],
        Json(json!({ "enabled": enabled, "reloading": true })),
    )
        .into_response()
}
