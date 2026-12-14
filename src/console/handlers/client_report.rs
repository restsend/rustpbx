//! Client telemetry ingestion + statistics ("客户端上报").
//!
//! Ingestion contract — `restsend-call/crates/pc/src/telemetry.rs` is the
//! authoritative client implementation:
//!
//! - `POST {api_prefix}/report` is the ONE public collector (unauthenticated;
//!   exempted from `api_auth_middleware` and `csrf_guard` in their modules).
//! - Body: `application/gzip` of plain text (client caps full-day logs at
//!   8 MiB; this side accepts up to [`MAX_BODY_BYTES`] and caps decompression
//!   at [`MAX_DECOMPRESSED_BYTES`] as a zip-bomb guard). Non-gzip bodies are
//!   accepted as plain text.
//! - Metadata rides in query params, mirrored in `X-Restsend-*` headers.
//!   Params win; headers are the fallback.
//!   - `kind`: `task` | `crash_day` | `diag`
//!   - `event`: 15 known values (see [`KNOWN_EVENTS`]); unknown values are
//!     sanitized and kept so forward-compatible clients still count.
//!   - env: `version` / `build` / `build_time` / `git_commit` / `os` / `arch`
//!     / `hostname` / `mac` / `cpu_cores` / `mem_total_mb` / `mem_avail_mb`
//!   - account: `agent_id` / `account_name` / `auth` / `media` / `transport`
//!     / `sip_user` / `registrar`
//!   - context: `ts` (unix secs), optional `call_id` / `remote_uri`, plus
//!     `in_call` / `safe_mode` (headers `X-Restsend-In-Call` / `-Safe-Mode`)
//!     and `note` (`X-Restsend-Note`).
//! - Response: `{"ok": true, "stored_body": true, "stored_meta": true}` only
//!   when both writes succeed; clients retry failures. Optional `report_id`
//!   query/header metadata is echoed for correlation, without deduplication.
//!
//! Storage layout (zero migrations — reuses `rustpbx_runtime_snapshots`):
//!
//! - Log bodies live on local disk under `[release].telemetry_dir`
//!   (default `storage/telemetry`), as `YYYY-MM-DD/<unix>_<seq>_<kind>_<event>.gz`
//!   (original gzip bytes kept; plain bodies re-gzipped). Local disk on
//!   purpose: ingestion must not depend on S3 or any other subsystem.
//! - One snapshot row per report:
//!   - `kind` = `cr:{event}` (≤ 3 + 20 chars, fits the 32-char column)
//!   - `instance_id` = client `version` → version distribution is a plain
//!     `GROUP BY instance_id`
//!   - `num1..3` = body bytes / in_call / safe_mode
//!   - `data` JSON = remaining dims (os/arch/agent_id/... see [`ingest_row`])
//! - `GET {api_prefix}/release` update checks record a `cr:update_check` row
//!   (the previously debug-logged client identity becomes data).
//!
//! Rows age out with the table's shared 30-day pruning; bodies keep their own
//! directory-based retention (`prune_telemetry_files`, invoked from the same
//! hourly sweep as the snapshot prune).
//!
//! Stats API (RBAC: `reports:read` OR `cdr:read`, same as the reports page):
//! `GET /console/api/client-reports/{summary,trend,list,body,export}`.

use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;
use serde_json::json;
use std::{
    collections::HashMap,
    io::Read,
    net::IpAddr,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
use std::sync::OnceLock;

use crate::console::{ConsoleState, middleware::AuthRequired};
use crate::models::runtime_snapshot::{Column as SnapCol, Entity as SnapshotEntity};
use crate::report::{bucket_index_expr, bucket_start_utc, json_text_expr, pct};
use crate::utils::count_when;

/// Client log kinds (`X-Restsend-Log-Kind`).
pub const KNOWN_KINDS: [&str; 3] = ["task", "crash_day", "diag"];

/// Events emitted by restsend-call. Abnormal ones drive the "异常" counters.
pub const KNOWN_EVENTS: [&str; 15] = [
    "login_fail",
    "dial_fail",
    "answer_fail",
    "panic",
    "crash_marker",
    "engine_exit",
    "manual_upload",
    "diag_run",
    "link_lost",
    "call_abnormal",
    "update_success",
    "update_fail",
    "update_download_fail",
    "update_progress",
    "update_manual_report",
];

/// Events counted as "异常" in KPIs and trend lines.
pub const ABNORMAL_EVENTS: [&str; 10] = [
    "login_fail",
    "dial_fail",
    "answer_fail",
    "panic",
    "crash_marker",
    "engine_exit",
    "link_lost",
    "call_abnormal",
    "update_fail",
    "update_download_fail",
];

const CR_UPDATE_CHECK: &str = "cr:update_check";
const EVENT_KIND_PREFIX: &str = "cr:";

/// Compressed upload cap (client side caps full-day logs at 8 MiB; leave headroom).
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Decompression cap — a zip-bomb guard, not a policy.
const MAX_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
/// How much of the decoded body is kept inline in the snapshot row.
const BODY_PREVIEW_BYTES: usize = 4 * 1024;
/// Maximum decoded UTF-8 bytes per detail page (full download is separate).
const BODY_VIEW_BYTES: usize = 256 * 1024;
/// Per-key ingest rate limit (key = client IP when known, else "global").
const RATE_LIMIT_PER_MIN: u32 = 240;
const MAX_META_LEN: usize = 200;

/// Snapshot kind prefix reserved for client reports. Kept disjoint from the
/// sampling kinds (`locator` / `system_capacity`) whose dashboards filter by
/// exact kind.
pub fn is_client_report_kind(kind: &str) -> bool {
    kind.starts_with(EVENT_KIND_PREFIX)
}

// ── Routes ──────────────────────────────────────────────────────────────

/// API routes (nested under api_prefix). `POST /report` is public — the
/// method+path exact-match exemption lives in `api/mod.rs` (auth) and
/// `middleware.rs` (csrf).
pub fn api_urls() -> axum::Router<Arc<ConsoleState>> {
    let ingest = post(report_handler).layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES));
    axum::Router::new()
        .route("/report", ingest)
        .route("/client-reports/summary", get(summary_handler))
        .route("/client-reports/trend", get(trend_handler))
        .route("/client-reports/list", get(list_handler))
        .route("/client-reports/body", get(body_handler))
        .route("/client-reports/export", get(export_handler))
}

use std::sync::Arc;

use axum::extract::Query as AxumQuery;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use sea_orm::sea_query::ExprTrait;

// ── Metadata extraction ─────────────────────────────────────────────────

/// Control-character-safe trim+truncate, shared with the release rollout
/// handlers (device ids ride the same sanitization rules).
pub(crate) fn sanitize(raw: &str, max: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.trim().chars().take(max).collect()
}

/// Query param first, `X-Restsend-*` header as the fallback mirror.
fn meta(
    params: &HashMap<String, String>,
    headers: &HeaderMap,
    param: &str,
    header: &str,
    max: usize,
) -> Option<String> {
    params
        .get(param)
        .map(String::as_str)
        .or_else(|| headers.get(header).and_then(|v| v.to_str().ok()))
        .map(|v| sanitize(v, max))
        .filter(|v| !v.is_empty())
}

fn flag(params: &HashMap<String, String>, headers: &HeaderMap, param: &str, header: &str) -> bool {
    matches!(
        meta(params, headers, param, header, 8).as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

/// Keep `[a-z0-9_-]`, lowercase, capped so `cr:{event}` fits the 32-char
/// kind column. Unknown-but-plausible events are preserved (forward compat);
/// garbage collapses to `unknown`.
fn sanitize_event(raw: &str) -> String {
    let cleaned: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .take(20)
        .collect();
    if cleaned.is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

fn is_abnormal_event(event: &str) -> bool {
    ABNORMAL_EVENTS.contains(&event)
}

// ── Rate limiting ───────────────────────────────────────────────────────

fn limiter() -> &'static parking_lot::Mutex<HashMap<String, (std::time::Instant, u32)>> {
    static LIMITER: OnceLock<parking_lot::Mutex<HashMap<String, (std::time::Instant, u32)>>> =
        OnceLock::new();
    LIMITER.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

/// Sliding-minute budget per key. Best-effort abuse guard, not accounting.
fn rate_limit_ok(key: &str) -> bool {
    let mut map = limiter().lock();
    if map.len() > 4096 {
        map.retain(|_, (since, _)| since.elapsed().as_secs() < 60);
    }
    let now = std::time::Instant::now();
    let entry = map.entry(key.to_string()).or_insert((now, 0));
    if entry.0.elapsed().as_secs() >= 60 {
        *entry = (now, 0);
    }
    entry.1 += 1;
    entry.1 <= RATE_LIMIT_PER_MIN
}

fn client_ip(headers: &HeaderMap, addr: Option<IpAddr>) -> String {
    if let Some(ip) = addr {
        if !ip.is_unspecified() {
            return ip.to_string();
        }
    }
    for header in ["x-client-ip", "x-forwarded-for", "x-real-ip"] {
        if let Some(v) = headers.get(header).and_then(|v| v.to_str().ok()) {
            let first = v.split(',').next().unwrap_or(v).trim();
            if let Ok(ip) = first.parse::<IpAddr>() {
                return ip.to_string();
            }
        }
    }
    "global".to_string()
}

// ── Body decoding + telemetry file storage ──────────────────────────────

struct DecodedBody {
    text: String,
    truncated: bool,
    invalid_gzip: bool,
}

/// Gunzip when the payload carries the gzip magic, else treat as plain text.
/// Decompression is capped at [`MAX_DECOMPRESSED_BYTES`].
fn decode_body(raw: &[u8]) -> DecodedBody {
    if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        let mut decoder = flate2::read::MultiGzDecoder::new(raw);
        let mut buf = Vec::with_capacity(raw.len().min(MAX_DECOMPRESSED_BYTES));
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match decoder.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() + n > MAX_DECOMPRESSED_BYTES {
                        let take = MAX_DECOMPRESSED_BYTES - buf.len();
                        buf.extend_from_slice(&chunk[..take]);
                        return finish_decode(buf, true);
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(_) => {
                    let mut decoded = finish_decode(buf, false);
                    decoded.invalid_gzip = true;
                    return decoded;
                }
            }
        }
        finish_decode(buf, false)
    } else {
        let capped = &raw[..raw.len().min(MAX_DECOMPRESSED_BYTES)];
        finish_decode(capped.to_vec(), raw.len() > MAX_DECOMPRESSED_BYTES)
    }
}

fn finish_decode(bytes: Vec<u8>, truncated: bool) -> DecodedBody {
    DecodedBody {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        truncated,
        invalid_gzip: false,
    }
}

fn gzip_bytes(plain: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let _ = std::io::Write::write_all(&mut enc, plain);
    enc.finish().unwrap_or_default()
}

/// Telemetry body root: `[release].telemetry_dir` or `storage/telemetry`.
fn telemetry_root(state: &ConsoleState) -> PathBuf {
    state
        .config()
        .release
        .as_ref()
        .and_then(|r| r.telemetry_dir.as_deref())
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("storage/telemetry"))
}

static TELEMETRY_SEQ: AtomicU64 = AtomicU64::new(0);

/// Persist a report body. Returns the storage key relative to the root.
fn store_telemetry_body(
    state: &ConsoleState,
    kind: &str,
    event: &str,
    raw: &[u8],
    is_gzip: bool,
) -> Option<String> {
    let payload: Vec<u8> = if is_gzip {
        raw.to_vec()
    } else {
        gzip_bytes(raw)
    };
    let day = Utc::now().format("%Y-%m-%d");
    let seq = TELEMETRY_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!(
        "{}_{seq:06}_{kind}_{event}.gz",
        Utc::now().timestamp()
    );
    let key = format!("{day}/{name}");
    let dir = telemetry_root(state).join(day.to_string());
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(error = %e, dir = %dir.display(), "telemetry dir create failed");
        return None;
    }
    if let Err(e) = std::fs::write(dir.join(&name), &payload) {
        tracing::warn!(error = %e, "telemetry body write failed");
        return None;
    }
    Some(key)
}

/// Read a stored telemetry body (path-traversal safe) and decode it.
fn read_telemetry_body(state: &ConsoleState, key: &str) -> Option<String> {
    if key.contains("..") || key.starts_with('/') || key.starts_with('\\') {
        return None;
    }
    let root = telemetry_root(state);
    let path = root.join(key);
    let canonical_root = root.canonicalize().ok()?;
    let canonical = path.canonicalize().ok()?;
    if !canonical.starts_with(&canonical_root) {
        return None;
    }
    let raw = std::fs::read(&canonical).ok()?;
    let decoded = decode_body(&raw);
    if decoded.invalid_gzip || decoded.truncated {
        return None;
    }
    Some(decoded.text)
}

/// Delete telemetry files older than `days` (called from the hourly sweep in
/// `app.rs`, next to the snapshot prune).
pub fn prune_telemetry_files(state: &ConsoleState, days: i64) {
    let root = telemetry_root(state);
    let cutoff = Utc::now() - chrono::Duration::days(days);
    let cutoff_day = cutoff.format("%Y-%m-%d").to_string();
    let Ok(dirs) = std::fs::read_dir(&root) else {
        return;
    };
    for dir in dirs.flatten() {
        let name = dir.file_name();
        let Some(name) = name.to_str() else { continue };
        // Day directories sort chronologically; string compare is exact.
        if name.as_bytes() < cutoff_day.as_bytes() && dir.path().is_dir() {
            if let Err(e) = std::fs::remove_dir_all(dir.path()) {
                tracing::warn!(error = %e, dir = %name, "telemetry prune failed");
            }
        }
    }
}

// ── Ingestion ───────────────────────────────────────────────────────────

/// Build + insert the snapshot row for one report. Returns the row kind.
async fn ingest_row(
    state: &ConsoleState,
    event: &str,
    version: &str,
    num1: i64,
    num2: bool,
    num3: bool,
    data: serde_json::Value,
) -> std::result::Result<(), sea_orm::DbErr> {
    let model = crate::models::runtime_snapshot::ActiveModel {
        id: sea_orm::NotSet,
        kind: sea_orm::Set(format!("{EVENT_KIND_PREFIX}{event}")),
        created_at: sea_orm::Set(Utc::now()),
        num1: sea_orm::Set(num1),
        num2: sea_orm::Set(i64::from(num2)),
        num3: sea_orm::Set(i64::from(num3)),
        num4: sea_orm::Set(0.0),
        data: sea_orm::Set(Some(data)),
        instance_id: sea_orm::Set(Some(version.to_string())),
    };
    let db = state.db();
    // Write-only insert (see `runtime_snapshot::append_row`): no read-back.
    crate::models::runtime_snapshot::append_row(db, model)
        .await
        .map(|_| ())
}

/// Peer IP from the `ConnectInfo` extension when present (real server) —
/// `None` in bare test routers. Same approach as `handler::middleware::clientaddr`.
pub struct PeerIp(Option<IpAddr>);

impl axum::extract::FromRequestParts<Arc<ConsoleState>> for PeerIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &Arc<ConsoleState>,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                .map(|info| info.0.ip()),
        ))
    }
}

/// POST {api_prefix}/report — the public collector.
pub async fn report_handler(
    State(state): State<Arc<ConsoleState>>,
    PeerIp(peer): PeerIp,
    AxumQuery(params): AxumQuery<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ip = client_ip(&headers, peer);
    if !rate_limit_ok(&ip) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"ok": false, "error": "rate limited"})),
        )
            .into_response();
    }
    if body.len() > MAX_BODY_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"ok": false, "error": "body too large"})),
        )
            .into_response();
    }

    let Some(kind) = meta(&params, &headers, "kind", "x-restsend-log-kind", 16) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "missing kind"})),
        )
            .into_response();
    };
    if !KNOWN_KINDS.contains(&kind.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": format!("unknown kind `{kind}`")})),
        )
            .into_response();
    }
    let raw_event = meta(&params, &headers, "event", "x-restsend-log-event", 64)
        .unwrap_or_else(|| "unknown".to_string());
    let event = sanitize_event(&raw_event);
    let version = meta(&params, &headers, "version", "x-restsend-version", 32)
        .unwrap_or_else(|| "unknown".to_string());
    let agent_id =
        meta(&params, &headers, "agent_id", "x-restsend-agent-id", 64).unwrap_or_default();

    let is_gzip = body.len() >= 2 && body[0] == 0x1f && body[1] == 0x8b;
    let decoded = decode_body(&body);
    if decoded.invalid_gzip || decoded.truncated {
        return (
            if decoded.invalid_gzip { StatusCode::BAD_REQUEST } else { StatusCode::PAYLOAD_TOO_LARGE },
            Json(json!({"ok": false, "stored_body": false, "stored_meta": false,
                "error": if decoded.invalid_gzip { "invalid gzip body" } else { "decoded body too large" }})),
        ).into_response();
    }
    let report_id = meta(&params, &headers, "report_id", "x-restsend-report-id", 128);
    let preview = &decoded.text[..utf8_end(&decoded.text, BODY_PREVIEW_BYTES)];
    let storage_key = store_telemetry_body(&state, &kind, &event, &body, is_gzip);
    // Desktop uploaders use the HTTP status, not stored_body, as their receipt.
    if storage_key.is_none() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "stored_body": false, "stored_meta": false, "report_id": report_id, "error": "report body could not be stored"})),
        )
            .into_response();
    }

    let in_call = flag(&params, &headers, "in_call", "x-restsend-in-call");
    let safe_mode = flag(&params, &headers, "safe_mode", "x-restsend-safe-mode");

    let data = json!({
        "report_id": report_id,
        "kind": kind,
        "env": meta(&params, &headers, "env", "x-restsend-env", 16),
        "os": meta(&params, &headers, "os", "x-restsend-os", 32),
        "arch": meta(&params, &headers, "arch", "x-restsend-arch", 32),
        "agent_id": agent_id,
        "sip_user": meta(&params, &headers, "sip_user", "x-restsend-sip-user", 64),
        "account_name": meta(&params, &headers, "account_name", "x-restsend-account-name", MAX_META_LEN),
        "registrar": meta(&params, &headers, "registrar", "x-restsend-registrar", 120),
        "media": meta(&params, &headers, "media", "x-restsend-media", 32),
        "transport": meta(&params, &headers, "transport", "x-restsend-transport", 32),
        "auth": meta(&params, &headers, "auth", "x-restsend-auth", 32),
        "call_id": meta(&params, &headers, "call_id", "x-restsend-call-id", 128),
        "remote_uri": meta(&params, &headers, "remote_uri", "x-restsend-remote-uri", MAX_META_LEN),
        "note": meta(&params, &headers, "note", "x-restsend-note", MAX_META_LEN),
        "build": meta(&params, &headers, "build", "x-restsend-build", 32),
        "build_time": meta(&params, &headers, "build_time", "x-restsend-build-time", 32),
        "git_commit": meta(&params, &headers, "git_commit", "x-restsend-git-commit", 64),
        "hostname": meta(&params, &headers, "hostname", "x-restsend-hostname", 120),
        "mac": meta(&params, &headers, "mac", "x-restsend-mac", 32),
        "cpu_cores": meta(&params, &headers, "cpu_cores", "x-restsend-cpu-cores", 8),
        "mem_total_mb": meta(&params, &headers, "mem_total_mb", "x-restsend-mem-total-mb", 12),
        "mem_avail_mb": meta(&params, &headers, "mem_avail_mb", "x-restsend-mem-avail-mb", 12),
        "ts": meta(&params, &headers, "ts", "", 16),
        "ip": ip,
        "storage_key": storage_key,
        "body_preview": preview,
        "body_truncated": decoded.truncated,
        "body_is_gzip": is_gzip,
        "received_by": crate::utils::instance_id(),
    });

    let db_err = if let Err(e) = ingest_row(
        &state,
        &event,
        &version,
        body.len() as i64,
        in_call,
        safe_mode,
        data,
    )
    .await
    {
        // A body without its searchable metadata is not an accepted report.
        // Keep the client retryable even though the body write succeeded.
        crate::db_report::report_db_write_failure(
            "runtime_snapshot",
            "insert",
            None,
            format!("client report ingest: {e}"),
        );
        Some(e)
    } else {
        None
    };

    (
        if db_err.is_none() {
            StatusCode::OK
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        },
        Json(json!({
            "ok": db_err.is_none(),
            "stored_body": storage_key.is_some(),
            "stored_meta": db_err.is_none(),
            "report_id": report_id,
        })),
    )
        .into_response()
}

/// Record an update check (`GET {api_prefix}/release?version=…`) as a
/// `cr:update_check` snapshot row. Best-effort: never fails the check.
pub async fn record_update_check(
    state: &ConsoleState,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
) {
    let Some(version) = params
        .get("version")
        .map(|v| sanitize(v, 32))
        .filter(|v| !v.is_empty())
    else {
        return;
    };
    let data = json!({
        "env": params.get("env").map(|v| sanitize(v, 16)),
        "build_time": params.get("build_time").map(|v| sanitize(v, 32)),
        "git_commit": params.get("git_commit").map(|v| sanitize(v, 64)),
        // Device id (REGISTER Contact `;did=` source value, sent by the
        // client since it gates the value). Written for per-row drill-down
        // only — rollout queries never parse JSON; they read the scalar
        // `rollout:{version}` ledger rows instead.
        "did": params.get("did").map(|v| sanitize(v, 64)),
        "user_agent": headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(|v| sanitize(v, MAX_META_LEN)),
        "received_by": std::env::var("RUSTPBX_INSTANCE_ID").ok().filter(|s| !s.is_empty()),
    });
    if let Err(e) = ingest_row(state, "update_check", &version, 0, false, false, data).await {
        tracing::debug!(error = %e, "update check record failed");
    }
}

// ── Stats queries ───────────────────────────────────────────────────────

/// Shared window params (from/to/bucket/tz) — same parsing as the domain
/// reports so the telemetry tab behaves identically, plus the optional env
/// channel filter (`testing` / `stable` / `preview`, from client
/// `Bootstrap::environment()`; arrives on update checks today, report rows
/// once clients ship the field).
pub(crate) use super::reports::DomainReportParams;

#[derive(Debug, Default, Clone, serde::Deserialize)]
struct EnvReportParams {
    #[serde(flatten)]
    inner: DomainReportParams,
    env: Option<String>,
}

impl EnvReportParams {
    fn env(&self) -> Option<String> {
        env_of(&self.env)
    }
}

/// Normalized `env` filter value (`None` = all environments).
fn env_of(raw: &Option<String>) -> Option<String> {
    raw.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|e| sanitize(e, 16))
}

/// Optional `data.env` equality filter (JSON extraction — the column is not
/// a real field until clients populate it).
fn env_cond(backend: sea_orm::DatabaseBackend, env: &str) -> sea_orm::sea_query::SimpleExpr {
    json_text_expr(backend, "data", "env").eq(env)
}

fn cr_window(q: &crate::report::domain_report::DomainQuery) -> sea_orm::sea_query::Condition {
    sea_orm::sea_query::Condition::all()
        .add(SnapCol::CreatedAt.gte(q.from))
        .add(SnapCol::CreatedAt.lt(q.to))
}

fn kind_like_cr() -> sea_orm::sea_query::SimpleExpr {
    SnapCol::Kind.like(format!("{EVENT_KIND_PREFIX}%"))
}

fn abnormal_kinds() -> Vec<String> {
    ABNORMAL_EVENTS
        .iter()
        .map(|e| format!("{EVENT_KIND_PREFIX}{e}"))
        .collect()
}

#[derive(Debug, sea_orm::FromQueryResult)]
struct EventRow {
    kind: String,
    count: i64,
    last_seen: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, sea_orm::FromQueryResult)]
struct VersionRow {
    version: Option<String>,
    count: i64,
    update_checks: i64,
}

/// One (version, env) cell of the update-check breakdown — folds into
/// `VersionRow` env badges on the releases page.
#[derive(Debug, sea_orm::FromQueryResult)]
struct VersionEnvRow {
    version: Option<String>,
    env: Option<String>,
    count: i64,
}

#[derive(Debug, sea_orm::FromQueryResult)]
struct OsRow {
    os: Option<String>,
    count: i64,
}

#[derive(Debug, sea_orm::FromQueryResult)]
struct SummaryTotals {
    total: i64,
    abnormal: i64,
    update_checks: i64,
    versions: i64,
    agents: i64,
}

#[derive(Debug, sea_orm::FromQueryResult)]
struct TrendPoint {
    bucket: i64,
    total: i64,
    abnormal: i64,
    update_checks: i64,
}

async fn summary_access_denied(state: &ConsoleState, user: &crate::models::user::Model) -> bool {
    !super::reports::has_reports_access(state, user, false).await
}

/// GET /console/api/client-reports/summary?from=&to=&tz=&env=
async fn summary_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumQuery(params): AxumQuery<EnvReportParams>,
) -> Response {
    if summary_access_denied(&state, &user).await {
        return crate::console::config_helpers::permission_denied();
    }
    let env = params.env();
    let q = params.inner.resolve();
    let db = state.db();
    let backend = db.get_database_backend();
    let mut window = cr_window(&q).add(kind_like_cr());
    if let Some(ref env) = env {
        window = window.add(env_cond(backend, env));
    }

    let totals = SnapshotEntity::find()
        .select_only()
        .column_as(SnapCol::Id.count(), "total")
        .column_as(
            count_when(SnapCol::Kind.is_in(abnormal_kinds())),
            "abnormal",
        )
        .column_as(
            count_when(SnapCol::Kind.eq(CR_UPDATE_CHECK)),
            "update_checks",
        )
        .column_as(
            sea_orm::sea_query::Expr::col(SnapCol::InstanceId).count_distinct(),
            "versions",
        )
        .column_as(
            sea_orm::sea_query::Expr::expr(json_text_expr(backend, "data", "agent_id"))
                .count_distinct(),
            "agents",
        )
        .filter(window.clone())
        .into_model::<SummaryTotals>()
        .one(db)
        .await;

    let by_event: Vec<EventRow> = SnapshotEntity::find()
        .select_only()
        .column_as(SnapCol::Kind, "kind")
        .column_as(SnapCol::Id.count(), "count")
        .column_as(SnapCol::CreatedAt.max(), "last_seen")
        .filter(window.clone())
        .group_by(SnapCol::Kind)
        .order_by_desc(SnapCol::Id.count())
        .into_model()
        .all(db)
        .await
        .unwrap_or_default();

    let by_version: Vec<VersionRow> = SnapshotEntity::find()
        .select_only()
        .column_as(SnapCol::InstanceId, "version")
        .column_as(SnapCol::Id.count(), "count")
        .column_as(
            count_when(SnapCol::Kind.eq(CR_UPDATE_CHECK)),
            "update_checks",
        )
        .filter(window.clone())
        .group_by(SnapCol::InstanceId)
        .order_by_desc(SnapCol::Id.count())
        .into_model()
        .all(db)
        .await
        .unwrap_or_default();

    let by_os: Vec<OsRow> = SnapshotEntity::find()
        .select_only()
        .column_as(json_text_expr(backend, "data", "os"), "os")
        .column_as(SnapCol::Id.count(), "count")
        .filter(window.clone())
        .group_by(json_text_expr(backend, "data", "os"))
        .order_by_desc(SnapCol::Id.count())
        .into_model()
        .all(db)
        .await
        .unwrap_or_default();

    // Env channel breakdown per version (update-check rows carry `env`;
    // report rows will too once clients ship the field).
    let version_envs: Vec<VersionEnvRow> = SnapshotEntity::find()
        .select_only()
        .column_as(SnapCol::InstanceId, "version")
        .column_as(json_text_expr(backend, "data", "env"), "env")
        .column_as(SnapCol::Id.count(), "count")
        .filter(window.clone().add(SnapCol::Kind.eq(CR_UPDATE_CHECK)))
        .group_by(SnapCol::InstanceId)
        .group_by(json_text_expr(backend, "data", "env"))
        .into_model()
        .all(db)
        .await
        .unwrap_or_default();

    let totals = totals.ok().flatten().unwrap_or(SummaryTotals {
        total: 0,
        abnormal: 0,
        update_checks: 0,
        versions: 0,
        agents: 0,
    });

    let by_event: Vec<serde_json::Value> = by_event
        .into_iter()
        .map(|r| {
            let event = r
                .kind
                .strip_prefix(EVENT_KIND_PREFIX)
                .unwrap_or(&r.kind)
                .to_string();
            json!({
                "event": event,
                "abnormal": is_abnormal_event(&event),
                "count": r.count,
                "last_seen": r.last_seen.map(|t| t.to_rfc3339()),
            })
        })
        .collect();
    let by_os: Vec<serde_json::Value> = by_os
        .into_iter()
        .map(|r| json!({"os": r.os.unwrap_or_else(|| "unknown".into()), "count": r.count}))
        .collect();
    // Fold (version, env) cells into the version rows as an envs map.
    let by_version: Vec<serde_json::Value> = by_version
        .into_iter()
        .map(|r| {
            let version = r.version.unwrap_or_else(|| "unknown".into());
            let mut envs = std::collections::BTreeMap::new();
            for cell in &version_envs {
                if cell.version.as_deref() == Some(version.as_str()) {
                    let env = cell.env.clone().unwrap_or_else(|| "unknown".into());
                    *envs.entry(env).or_insert(0i64) += cell.count;
                }
            }
            json!({
                "version": version,
                "count": r.count,
                "update_checks": r.update_checks,
                "envs": envs,
            })
        })
        .collect();

    Json(json!({
        "data": {
            "total": totals.total,
            "abnormal": totals.abnormal,
            "abnormal_pct": pct(totals.abnormal as f64, totals.total as f64),
            "update_checks": totals.update_checks,
            "versions": totals.versions,
            "agents": totals.agents,
            "by_event": by_event,
            "by_version": by_version,
            "by_os": by_os,
        },
        "meta": {"from": q.from.to_rfc3339(), "to": q.to.to_rfc3339()},
    }))
    .into_response()
}

/// GET /console/api/client-reports/trend?from=&to=&bucket=&tz=&env=
async fn trend_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumQuery(params): AxumQuery<EnvReportParams>,
) -> Response {
    if summary_access_denied(&state, &user).await {
        return crate::console::config_helpers::permission_denied();
    }
    let env = params.env();
    let q = params.inner.resolve();
    let db = state.db();
    let backend = db.get_database_backend();
    let bucket_expr = bucket_index_expr(backend, "created_at", q.bucket.secs(), q.tz_offset_secs);
    let mut window = cr_window(&q).add(kind_like_cr());
    if let Some(ref env) = env {
        window = window.add(env_cond(backend, env));
    }

    let rows: Vec<TrendPoint> = SnapshotEntity::find()
        .select_only()
        .column_as(bucket_expr, "bucket")
        .column_as(SnapCol::Id.count(), "total")
        .column_as(
            count_when(SnapCol::Kind.is_in(abnormal_kinds())),
            "abnormal",
        )
        .column_as(
            count_when(SnapCol::Kind.eq(CR_UPDATE_CHECK)),
            "update_checks",
        )
        .filter(window)
        .group_by(sea_orm::sea_query::Expr::cust("bucket"))
        .order_by_asc(sea_orm::sea_query::Expr::cust("bucket"))
        .into_model()
        .all(db)
        .await
        .unwrap_or_default();

    let series: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "bucket_start": bucket_start_utc(r.bucket, q.bucket.secs(), q.tz_offset_secs).to_rfc3339(),
                "total": r.total,
                "abnormal": r.abnormal,
                "update_checks": r.update_checks,
            })
        })
        .collect();
    Json(json!({
        "data": series,
        "meta": {
            "from": q.from.to_rfc3339(),
            "to": q.to.to_rfc3339(),
            "bucket": format!("{:?}", q.bucket).to_lowercase(),
        },
    }))
    .into_response()
}

#[derive(serde::Serialize)]
struct ListRow {
    id: i64,
    created_at: chrono::DateTime<chrono::Utc>,
    event: String,
    abnormal: bool,
    version: String,
    num1: i64,
    num2: i64,
    num3: i64,
    data: Option<serde_json::Value>,
}

/// GET /console/api/client-reports/list?from=&to=&event=&version=&agent_id=&limit=&before_id=
async fn list_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumQuery(params): AxumQuery<ListParams>,
) -> Response {
    if summary_access_denied(&state, &user).await {
        return crate::console::config_helpers::permission_denied();
    }
    let env = params.env();
    let q = params.inner.resolve();
    let event = params
        .event
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let version = params
        .version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = params.limit.unwrap_or(50).clamp(1, 200) as u64;

    let mut cond = cr_window(&q).add(kind_like_cr());
    if let Some(event) = event {
        cond = cond.add(SnapCol::Kind.eq(format!("{EVENT_KIND_PREFIX}{}", sanitize_event(event))));
    }
    if let Some(version) = version {
        cond = cond.add(SnapCol::InstanceId.eq(sanitize(version, 32)));
    }
    if let Some(env) = env {
        let backend = state.db().get_database_backend();
        cond = cond.add(env_cond(backend, &env));
    }

    if let Some(before_id) = params.before_id {
        cond = cond.add(SnapCol::Id.lt(before_id));
    }
    if let Some(agent_id) = params
        .agent_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cond = cond.add(
            json_text_expr(state.db().get_database_backend(), "data", "agent_id").eq(agent_id),
        );
    }
    let mut rows = match SnapshotEntity::find()
        .filter(cond)
        .order_by_desc(SnapCol::Id)
        .limit(limit + 1)
        .all(state.db())
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "client report list query failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "report query failed"})),
            )
                .into_response();
        }
    };
    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let next_before_id = has_more.then(|| rows.last().map(|row| row.id)).flatten();

    let items: Vec<ListRow> = rows
        .into_iter()
        .map(|r| {
            let event = r
                .kind
                .strip_prefix(EVENT_KIND_PREFIX)
                .unwrap_or(&r.kind)
                .to_string();
            ListRow {
                id: r.id,
                created_at: r.created_at,
                abnormal: is_abnormal_event(&event),
                event,
                version: r.instance_id.unwrap_or_else(|| "unknown".into()),
                num1: r.num1,
                num2: r.num2,
                num3: r.num3,
                data: r.data,
            }
        })
        .collect();

    Json(json!({"data": items, "next_before_id": next_before_id})).into_response()
}

impl ListParams {
    fn env(&self) -> Option<String> {
        env_of(&self.env)
    }
}

#[derive(Debug, Default, Clone, serde::Deserialize)]
struct ListParams {
    #[serde(flatten)]
    inner: DomainReportParams,
    event: Option<String>,
    version: Option<String>,
    env: Option<String>,
    limit: Option<u32>,
    before_id: Option<i64>,
    agent_id: Option<String>,
}

/// GET /console/api/client-reports/body?id=123&offset=0&limit=262144.
/// Offsets count decoded UTF-8 bytes; pages end at character boundaries.
/// `download=true` returns the complete decoded body as an authenticated attachment.
async fn body_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumQuery(params): AxumQuery<BodyParams>,
) -> Response {
    if summary_access_denied(&state, &user).await {
        return crate::console::config_helpers::permission_denied();
    }
    let response = fetch_body(&state, &params).await;
    if !params.download || !response.status().is_success() {
        return response;
    }
    let Ok(bytes) =
        axum::body::to_bytes(response.into_body(), MAX_DECOMPRESSED_BYTES * 6 + 4096).await
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let Some(text) = body.get("text").and_then(|text| text.as_str()) else {
        return StatusCode::GONE.into_response();
    };
    // A legacy peer may ignore `download` and return only a preview. Require
    // explicit complete-body metadata before presenting its text as a download.
    if body.get("offset").and_then(|value| value.as_u64()) != Some(0)
        || body.get("total_bytes").and_then(|value| value.as_u64()) != Some(text.len() as u64)
        || body.get("next_offset") != Some(&serde_json::Value::Null)
        || body.get("truncated") != Some(&serde_json::Value::Bool(false))
    {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": "report body node did not prove a complete download"})),
        )
            .into_response();
    }
    (
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8".to_string(),
            ),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"client-report-{}.txt\"", params.id),
            ),
        ],
        text.to_string(),
    )
        .into_response()
}

async fn fetch_body(state: &ConsoleState, params: &BodyParams) -> Response {
    let local = body_response_local(state, params, false).await;
    if !matches!(local.status(), StatusCode::NOT_FOUND | StatusCode::GONE) {
        return local;
    }
    let config = state.config();
    let Some(cluster) = config.cluster.as_ref() else {
        return local;
    };
    let ami_path = config
        .proxy
        .ami_path
        .as_deref()
        .unwrap_or(crate::config::DEFAULT_AMI_PATH);
    let client = state.http_client();
    // Only configured peers may serve a body. Their terminal handler never
    // forwards again, and verifies the persisted owner before opening a file.
    let responses = futures::future::join_all(cluster.peers.iter().map(|peer| {
        let url = format!(
            "{}/cluster/client-reports/body?id={}&offset={}&limit={}&download={}",
            crate::proxy::cluster_forward::peer_ami_base(peer, ami_path),
            params.id,
            params.offset,
            params.limit.unwrap_or(BODY_VIEW_BYTES),
            params.download,
        );
        async move {
            // The generic forwarding helper rejects non-2xx before exposing
            // their status. Body reads must preserve owner validation errors
            // and distinguish absent files from unavailable peers.
            let response = client
                .get(&url)
                .timeout(std::time::Duration::from_secs(5))
                .send()
                .await
                .ok()?;
            let status = response.status();
            let body = response.json::<serde_json::Value>().await.ok()?;
            Some((status, body))
        }
    }))
    .await;
    let mut unavailable = false;
    for response in responses {
        match response {
            Some((status, body)) if status.is_success() || status == StatusCode::BAD_REQUEST => {
                return (status, Json(body)).into_response();
            }
            Some((StatusCode::NOT_FOUND | StatusCode::GONE, _)) => {}
            _ => unavailable = true,
        }
    }
    if unavailable {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": "report body node is unavailable"})),
        )
            .into_response();
    }
    local
}

/// AMI-authenticated terminal read: never consult or forward to other nodes.
pub(crate) async fn cluster_body_handler(
    State(app): State<crate::app::AppState>,
    AxumQuery(params): AxumQuery<BodyParams>,
) -> Response {
    let Some(state) = app.console.as_ref() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    body_response_local(state, &params, true).await
}

async fn body_response_local(
    state: &ConsoleState,
    params: &BodyParams,
    require_owner: bool,
) -> Response {
    let id = params.id;
    let Some(row) = SnapshotEntity::find()
        .filter(SnapCol::Id.eq(id))
        .one(state.db())
        .await
        .ok()
        .flatten()
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "report not found"})),
        )
            .into_response();
    };
    if !is_client_report_kind(&row.kind) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "not a client report"})),
        )
            .into_response();
    }
    let owner = row
        .data
        .as_ref()
        .and_then(|data| data.get("received_by"))
        .and_then(|owner| owner.as_str());
    // Legacy keys are not globally unique. Only local console reads may
    // accept unowned rows; a peer must never claim a same-named local file.
    if owner.is_some_and(|owner| owner != crate::utils::instance_id())
        || (require_owner && owner.is_none())
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "report body belongs to another node"})),
        )
            .into_response();
    }
    let Some(key) = row
        .data
        .as_ref()
        .and_then(|d| d.get("storage_key"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
    else {
        return Json(json!({"id": row.id, "text": null, "reason": "body not stored"}))
            .into_response();
    };
    match read_telemetry_body(state, &key) {
        Some(text) => {
            let total_bytes = text.len();
            if params.offset > total_bytes || !text.is_char_boundary(params.offset) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "offset must be a UTF-8 byte boundary within the body"})),
                )
                    .into_response();
            }
            let offset = if params.download { 0 } else { params.offset };
            let end = if params.download {
                total_bytes
            } else {
                // A minimum of four bytes ensures every UTF-8 character can fit.
                utf8_end(
                    &text,
                    offset.saturating_add(
                        params
                            .limit
                            .unwrap_or(BODY_VIEW_BYTES)
                            .clamp(4, BODY_VIEW_BYTES),
                    ),
                )
            };
            let next_offset = (end < total_bytes).then_some(end);
            Json(
                json!({"id": row.id, "storage_key": key, "text": &text[offset..end],
                "offset": offset, "total_bytes": total_bytes, "next_offset": next_offset,
                "truncated": next_offset.is_some()}),
            )
            .into_response()
        }
        None => (
            StatusCode::GONE,
            Json(json!({"error": "body file missing or expired", "storage_key": key})),
        )
            .into_response(),
    }
}

fn utf8_end(text: &str, max: usize) -> usize {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct BodyParams {
    id: i64,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
    #[serde(default)]
    download: bool,
}

use serde::Deserialize;

/// GET /console/api/client-reports/export — trend CSV.
async fn export_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumQuery(params): AxumQuery<EnvReportParams>,
) -> Response {
    if summary_access_denied(&state, &user).await {
        return crate::console::config_helpers::permission_denied();
    }
    let env = params.env();
    let q = params.inner.resolve();
    let db = state.db();
    let backend = db.get_database_backend();
    let bucket_expr = bucket_index_expr(backend, "created_at", q.bucket.secs(), q.tz_offset_secs);
    let mut window = cr_window(&q).add(kind_like_cr());
    if let Some(ref env) = env {
        window = window.add(env_cond(backend, env));
    }

    let rows: Vec<TrendPoint> = SnapshotEntity::find()
        .select_only()
        .column_as(bucket_expr, "bucket")
        .column_as(SnapCol::Id.count(), "total")
        .column_as(
            count_when(SnapCol::Kind.is_in(abnormal_kinds())),
            "abnormal",
        )
        .column_as(
            count_when(SnapCol::Kind.eq(CR_UPDATE_CHECK)),
            "update_checks",
        )
        .filter(window)
        .group_by(sea_orm::sea_query::Expr::cust("bucket"))
        .order_by_asc(sea_orm::sea_query::Expr::cust("bucket"))
        .into_model()
        .all(db)
        .await
        .unwrap_or_default();

    let mut csv = String::from("bucket_start,total,abnormal,update_checks\n");
    for r in rows {
        csv.push_str(&format!(
            "{},{},{},{}\n",
            bucket_start_utc(r.bucket, q.bucket.secs(), q.tz_offset_secs).to_rfc3339(),
            r.total,
            r.abnormal,
            r.update_checks
        ));
    }
    super::reports::csv_response(csv, "client_reports.csv")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn report_state(
        root: &std::path::Path,
        db: Option<sea_orm::DatabaseConnection>,
        peers: Vec<crate::config::ClusterPeer>,
    ) -> (Arc<ConsoleState>, crate::app::AppState) {
        let config = crate::config::Config {
            database_url: "sqlite::memory:".into(),
            proxy: crate::config::ProxyConfig {
                generated_db: true,
                ..Default::default()
            },
            console: Some(Default::default()),
            release: Some(crate::config::ReleaseConfig {
                telemetry_dir: Some(root.to_string_lossy().into_owned()),
                ..Default::default()
            }),
            cluster: (!peers.is_empty()).then_some(crate::config::ClusterConfig {
                peers,
                session_registry_backend: "memory".into(),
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
        let state = match db {
            Some(db) => ConsoleState::initialize(db, Default::default(), None)
                .await
                .unwrap(),
            None => app.console.as_ref().unwrap().clone(),
        };
        state.set_app_state(Some(Arc::downgrade(&app)));
        (state, app)
    }

    async fn upload_report(state: Arc<ConsoleState>) -> Response {
        use tower::ServiceExt;
        crate::api::router(state)
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/report?kind=diag&event=diag_run&version=0.1.13&report_id=fixture-report")
                    .header("content-type", "application/gzip")
                    .body(axum::body::Body::from(gzip_bytes(
                        b"complete diagnostic report",
                    )))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn console_get(state: Arc<ConsoleState>, uri: &str) -> Response {
        use tower::ServiceExt;
        api_urls()
            .with_state(state)
            .oneshot(
                axum::http::Request::builder()
                    .uri(uri)
                    .extension(crate::console::middleware::ApiTokenAuth(
                        crate::console::handlers::test_helpers::superuser(),
                    ))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn response_json(response: Response) -> serde_json::Value {
        serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn upload_rejects_corrupt_gzip_without_receipt() {
        use tower::ServiceExt;
        let tmp = tempfile::tempdir().unwrap();
        let (state, _app) = report_state(tmp.path(), None, vec![]).await;
        let mut truncated = gzip_bytes(b"not a complete gzip");
        truncated.truncate(truncated.len() - 5);
        for body in [
            truncated,
            [gzip_bytes(b"first"), b"garbage".to_vec()].concat(),
            [gzip_bytes(b"first"), vec![0x1f, 0x8b, 0xff, 0xff]].concat(),
        ] {
            let response = crate::api::router(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/report?kind=diag&event=diag_run")
                        .body(axum::body::Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        assert!(
            SnapshotEntity::find()
                .filter(kind_like_cr())
                .all(state.db())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn upload_rejects_cumulative_gzip_member_limit() {
        use tower::ServiceExt;
        let tmp = tempfile::tempdir().unwrap();
        let (state, _app) = report_state(tmp.path(), None, vec![]).await;
        let body = [
            gzip_bytes(&vec![b'a'; MAX_DECOMPRESSED_BYTES]),
            gzip_bytes(b"b"),
        ]
        .concat();
        let response = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/report?kind=diag&event=diag_run")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            SnapshotEntity::find()
                .filter(kind_like_cr())
                .all(state.db())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn upload_metadata_failure_is_retryable_and_not_success() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _app) = report_state(tmp.path(), None, vec![]).await;
        use sea_orm::ConnectionTrait;
        state
            .db()
            .execute_unprepared("DROP TABLE rustpbx_runtime_snapshots")
            .await
            .unwrap();
        let response = upload_report(state.clone()).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let receipt = response_json(response).await;
        assert_eq!(receipt["ok"], false);
        assert_eq!(receipt["stored_body"], true);
        assert_eq!(receipt["stored_meta"], false);
        let response = console_get(state, "/client-reports/list").await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn body_byte_pages_and_download_recover_entire_unicode_upload() {
        use tower::ServiceExt;
        let tmp = tempfile::tempdir().unwrap();
        let (state, _app) = report_state(tmp.path(), None, vec![]).await;
        let text = "中".repeat(200_000);
        let response = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/report?kind=diag&event=diag_run")
                    .body(axum::body::Body::from(
                        [
                            gzip_bytes(text[..300_000].as_bytes()),
                            gzip_bytes(text[300_000..].as_bytes()),
                        ]
                        .concat(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let receipt = response_json(response).await;
        assert_eq!(receipt["stored_body"], true);
        assert_eq!(receipt["stored_meta"], true);
        let row = SnapshotEntity::find()
            .filter(kind_like_cr())
            .one(state.db())
            .await
            .unwrap()
            .unwrap();
        assert!(
            row.data.as_ref().unwrap()["body_preview"]
                .as_str()
                .unwrap()
                .len()
                <= 4096
        );
        let mut offset = 0;
        let mut recovered = String::new();
        loop {
            let page = response_json(
                console_get(
                    state.clone(),
                    &format!(
                        "/client-reports/body?id={}&offset={offset}&limit=262144",
                        row.id
                    ),
                )
                .await,
            )
            .await;
            assert_eq!(page["total_bytes"], 600000);
            let part = page["text"].as_str().unwrap();
            assert!(part.len() <= 262144);
            recovered.push_str(part);
            match page["next_offset"].as_u64() {
                Some(next) => {
                    assert!(next > offset);
                    offset = next;
                }
                None => break,
            }
        }
        assert_eq!(recovered, text);
        for offset in [1, 600001] {
            let invalid = console_get(
                state.clone(),
                &format!("/client-reports/body?id={}&offset={offset}", row.id),
            )
            .await;
            assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        }
        let removed = console_get(
            state.clone(),
            &format!("/client-reports/download?id={}", row.id),
        )
        .await;
        assert_eq!(removed.status(), StatusCode::NOT_FOUND);

        let unauthenticated = api_urls()
            .with_state(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/client-reports/body?id={}&download=true", row.id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(unauthenticated.status().is_redirection());
        let unprivileged = api_urls()
            .with_state(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/client-reports/body?id={}&download=true", row.id))
                    .extension(crate::console::middleware::ApiTokenAuth(
                        crate::console::handlers::test_helpers::unprivileged_user(),
                    ))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unprivileged.status(), StatusCode::FORBIDDEN);

        let response = console_get(
            state,
            &format!("/client-reports/body?id={}&download=true", row.id),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("content-disposition"));
        assert_eq!(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .as_ref(),
            text.as_bytes()
        );
    }

    #[tokio::test]
    async fn list_cursor_filters_agent_and_keeps_stable_pages() {
        use tower::ServiceExt;
        let tmp = tempfile::tempdir().unwrap();
        let (state, _app) = report_state(tmp.path(), None, vec![]).await;
        let mut expected = Vec::new();
        // Repeated report IDs must not collapse distinct uploads from one agent.
        for (index, agent) in ["alice", "bob", "alice", "alice", "alice"]
            .iter()
            .enumerate()
        {
            let text = format!("报告{index}\n").repeat(40_000);
            let response = crate::api::router(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/api/report?kind=task&event=call_abnormal&agent_id={agent}&report_id=repeated"
                        ))
                        .body(axum::body::Body::from(gzip_bytes(text.as_bytes())))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let row = SnapshotEntity::find()
                .filter(kind_like_cr())
                .order_by_desc(SnapCol::Id)
                .one(state.db())
                .await
                .unwrap()
                .unwrap();
            if index == 4 {
                // The same agent also has an upload outside the requested dates.
                use sea_orm::ActiveModelTrait;
                let mut old: crate::models::runtime_snapshot::ActiveModel = row.into();
                old.created_at = sea_orm::Set(
                    chrono::DateTime::parse_from_rfc3339("1999-12-31T12:00:00Z")
                        .unwrap()
                        .with_timezone(&Utc),
                );
                old.update(state.db()).await.unwrap();
            } else if *agent == "alice" {
                expected.push((row.id, text));
            }
        }
        let query = "/client-reports/list?agent_id=alice&from=2000-01-01&to=2100-01-01&limit=2";
        let page = response_json(console_get(state.clone(), query).await).await;
        let items = page["data"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert!(
            items
                .iter()
                .all(|r| r["data"]["agent_id"] == "alice" && r["event"] == "call_abnormal")
        );
        let cursor = page["next_before_id"].as_i64().expect("next page cursor");
        ingest_row(
            &state,
            "call_abnormal",
            "1",
            1,
            false,
            false,
            json!({"agent_id": "alice"}),
        )
        .await
        .unwrap();
        let next =
            response_json(console_get(state.clone(), &format!("{query}&before_id={cursor}")).await)
                .await;
        assert_eq!(next["data"].as_array().unwrap().len(), 1);
        assert!(next["data"][0]["id"].as_i64().unwrap() < cursor);
        assert_eq!(next["next_before_id"], serde_json::Value::Null);
        let ids: Vec<i64> = items
            .iter()
            .chain(next["data"].as_array().unwrap())
            .map(|item| item["id"].as_i64().unwrap())
            .collect();
        expected.reverse();
        assert_eq!(ids, expected.iter().map(|(id, _)| *id).collect::<Vec<_>>());
        for (id, text) in expected {
            let mut offset = 0;
            let mut recovered = String::new();
            loop {
                let page = response_json(
                    console_get(
                        state.clone(),
                        &format!("/client-reports/body?id={id}&offset={offset}"),
                    )
                    .await,
                )
                .await;
                assert_eq!(page["total_bytes"], text.len());
                recovered.push_str(page["text"].as_str().unwrap());
                match page["next_offset"].as_u64() {
                    Some(next) => {
                        assert!(next > offset);
                        offset = next;
                    }
                    None => break,
                }
            }
            assert_eq!(recovered, text);
        }
    }

    #[tokio::test]
    async fn upload_reports_storage_failure_to_the_client() {
        let tmp = tempfile::tempdir().unwrap();
        let blocked = tmp.path().join("not-a-directory");
        std::fs::write(&blocked, b"occupied").unwrap();
        let (state, _app) = report_state(&blocked, None, vec![]).await;
        let response = upload_report(state).await;
        // Desktop post_gzip treats every 2xx response as success.
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn snapshot_ingest_issues_a_single_insert_without_readback() {
        // MySQL has no INSERT ... RETURNING: `ActiveModel::insert` re-selects
        // the row by primary key after the write. Behind a read/write-split
        // proxy that SELECT lands on a lagging replica and turns a committed
        // insert into a spurious RecordNotFound, so the client retries and
        // writes the same report twice. The regression contract: ingest_row
        // issues exactly one INSERT statement and nothing else.
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::MySql)
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 7,
                rows_affected: 1,
                ..Default::default()
            }])
            .into_connection();
        let tmp = tempfile::tempdir().unwrap();
        let log_db = db.clone();
        let (state, _app) = report_state(tmp.path(), Some(db), vec![]).await;
        ingest_row(
            &state,
            "media_jitter",
            "9.9.9",
            128,
            true,
            false,
            serde_json::json!({"report_id": "fixture"}),
        )
        .await
        .expect("ingest succeeds on a MySQL-shaped backend");
        let log = log_db.into_transaction_log();
        assert_eq!(log.len(), 1, "one INSERT and nothing else: {log:?}");
        assert!(
            format!("{:?}", log[0]).contains("INSERT INTO"),
            "expected an INSERT statement, got: {log:?}"
        );
    }

    #[tokio::test]
    async fn body_query_reads_the_uploading_peer() {
        let tmp = tempfile::tempdir().unwrap();
        let (owner, owner_app) = report_state(&tmp.path().join("owner"), None, vec![]).await;
        let db = owner.db().clone();
        let receipt = upload_report(owner.clone()).await;
        assert_eq!(receipt.status(), StatusCode::OK);
        assert_eq!(response_json(receipt).await["report_id"], "fixture-report");
        let row = SnapshotEntity::find()
            .filter(kind_like_cr())
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = crate::handler::ami::ami_router(owner_app.clone()).with_state(owner_app);
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let peer = crate::config::ClusterPeer {
            addr: "127.0.0.1".into(),
            sip_port: 15060,
            ami_port: port,
        };
        let (reader, _reader_app) =
            report_state(&tmp.path().join("reader"), Some(db.clone()), vec![peer]).await;
        let response = body_handler(
            State(reader.clone()),
            AuthRequired(crate::console::handlers::test_helpers::superuser()),
            AxumQuery(BodyParams {
                id: row.id,
                ..Default::default()
            }),
        )
        .await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["text"], "complete diagnostic report");
        // Query options and full downloads must reach the body-owning peer.
        let page = response_json(
            console_get(
                reader.clone(),
                &format!("/client-reports/body?id={}&offset=9&limit=4", row.id),
            )
            .await,
        )
        .await;
        assert_eq!(page["text"], "diag");
        assert_eq!(page["total_bytes"], 26);
        assert_eq!(page["next_offset"], 13);
        let invalid = console_get(
            reader.clone(),
            &format!("/client-reports/body?id={}&offset=27", row.id),
        )
        .await;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

        let download = console_get(
            reader.clone(),
            &format!("/client-reports/body?id={}&download=true", row.id),
        )
        .await;
        assert_eq!(download.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(download.into_body(), usize::MAX)
                .await
                .unwrap()
                .as_ref(),
            b"complete diagnostic report"
        );
        assert_eq!(row.data.as_ref().unwrap()["report_id"], "fixture-report");

        let denied = body_handler(
            State(reader.clone()),
            AuthRequired(crate::console::handlers::test_helpers::unprivileged_user()),
            AxumQuery(BodyParams {
                id: row.id,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        // A same-named local file must not be served for another node's row.
        let mut data = row.data.clone().unwrap();
        data["received_by"] = json!("another-node");
        SnapshotEntity::update_many()
            .col_expr(SnapCol::Data, sea_orm::sea_query::Expr::value(data).into())
            .filter(SnapCol::Id.eq(row.id))
            .exec(&db)
            .await
            .unwrap();
        let url = format!(
            "http://127.0.0.1:{port}{}/cluster/client-reports/body?id={}",
            crate::config::DEFAULT_AMI_PATH,
            row.id
        );
        let response = reqwest::get(&url).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        // Old rows have no owner. Local reads remain compatible, but a peer
        // must not claim an unrelated file with the same historical key.
        let mut legacy = row.data.clone().unwrap();
        legacy["received_by"] = serde_json::Value::Null;
        SnapshotEntity::update_many()
            .col_expr(
                SnapCol::Data,
                sea_orm::sea_query::Expr::value(legacy).into(),
            )
            .filter(SnapCol::Id.eq(row.id))
            .exec(&db)
            .await
            .unwrap();
        let response = body_handler(
            State(owner),
            AuthRequired(crate::console::handlers::test_helpers::superuser()),
            AxumQuery(BodyParams {
                id: row.id,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(reqwest::get(&url).await.unwrap().status(), StatusCode::NOT_FOUND);
        SnapshotEntity::update_many()
            .col_expr(
                SnapCol::Data,
                sea_orm::sea_query::Expr::value(row.data).into(),
            )
            .filter(SnapCol::Id.eq(row.id))
            .exec(&db)
            .await
            .unwrap();
        task.abort();
        let _ = task.await;
        let unavailable = body_handler(
            State(reader),
            AuthRequired(crate::console::handlers::test_helpers::superuser()),
            AxumQuery(BodyParams {
                id: row.id,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(unavailable.status(), StatusCode::BAD_GATEWAY);
    }
    #[tokio::test]
    async fn download_rejects_peer_without_complete_body_proof() {
        let tmp = tempfile::tempdir().unwrap();
        let (owner, _owner_app) = report_state(&tmp.path().join("owner"), None, vec![]).await;
        assert_eq!(upload_report(owner.clone()).await.status(), StatusCode::OK);
        let row = SnapshotEntity::find()
            .filter(kind_like_cr())
            .one(owner.db())
            .await
            .unwrap()
            .unwrap();
        let mut data = row.data.clone().unwrap();
        data["received_by"] = json!("legacy-peer");
        SnapshotEntity::update_many()
            .col_expr(SnapCol::Data, sea_orm::sea_query::Expr::value(data).into())
            .filter(SnapCol::Id.eq(row.id))
            .exec(owner.db())
            .await
            .unwrap();
        for payload in [
            json!({"text": "partial", "truncated": true}),
            json!({"text": "partial", "truncated": false}),
            json!({"text": "partial", "offset": 0, "total_bytes": 99, "next_offset": null, "truncated": false}),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let router = axum::Router::new().route(
                &format!(
                    "{}/cluster/client-reports/body",
                    crate::config::DEFAULT_AMI_PATH
                ),
                get(move || {
                    let payload = payload.clone();
                    async move { Json(payload) }
                }),
            );
            let task = tokio::spawn(async move {
                axum::serve(listener, router).await.unwrap();
            });
            let peer = crate::config::ClusterPeer {
                addr: "127.0.0.1".into(),
                sip_port: 15060,
                ami_port: port,
            };
            let (reader, _reader_app) = report_state(
                &tmp.path().join("reader"),
                Some(owner.db().clone()),
                vec![peer],
            )
            .await;
            let page =
                console_get(reader.clone(), &format!("/client-reports/body?id={}", row.id)).await;
            assert_eq!(page.status(), StatusCode::OK);
            assert_eq!(response_json(page).await["text"], "partial");
            let response = console_get(
                reader,
                &format!("/client-reports/body?id={}&download=true", row.id),
            )
            .await;
            task.abort();
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            assert!(!response.headers().contains_key("content-disposition"));
        }
    }
    #[test]
    fn sanitize_event_keeps_known_shapes_and_caps_length() {
        assert_eq!(sanitize_event("panic"), "panic");
        assert_eq!(sanitize_event("Update_Download-Fail"), "update_download-fail");
        assert_eq!(sanitize_event(""), "unknown");
        assert_eq!(sanitize_event("bad event!"), "bad_event_");
        // 20-char cap keeps `cr:{event}` inside the 32-char kind column.
        let long = sanitize_event("aaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(long.len(), 20);
        assert!(format!("{EVENT_KIND_PREFIX}{long}").len() <= 32);
        for e in KNOWN_EVENTS {
            assert!(format!("{EVENT_KIND_PREFIX}{e}").len() <= 32, "event {e} overflows kind column");
        }
    }

    #[test]
    fn metadata_params_win_over_headers() {
        let mut params = HashMap::new();
        params.insert("version".to_string(), "0.1.13".to_string());
        let mut headers = HeaderMap::new();
        headers.insert("x-restsend-version", "9.9.9".parse().unwrap());
        assert_eq!(
            meta(&params, &headers, "version", "x-restsend-version", 32),
            Some("0.1.13".to_string())
        );
        // Header fallback when the param is absent.
        assert_eq!(
            meta(&HashMap::new(), &headers, "version", "x-restsend-version", 32),
            Some("9.9.9".to_string())
        );
        // Neither present → None.
        assert_eq!(
            meta(&HashMap::new(), &HeaderMap::new(), "os", "x-restsend-os", 32),
            None
        );
    }

    #[test]
    fn sanitize_strips_controls_and_caps() {
        assert_eq!(sanitize("  hello\u{0}world  ", 64), "hello world");
        let long = sanitize(&"x".repeat(500), 32);
        assert_eq!(long.len(), 32);
    }

    #[test]
    fn body_decode_gzip_and_plain() {
        let gz = gzip_bytes(b"hello telemetry");
        assert_eq!(gz[0], 0x1f);
        assert_eq!(gz[1], 0x8b);
        let decoded = decode_body(&gz);
        assert_eq!(decoded.text, "hello telemetry");
        assert!(!decoded.truncated);

        let decoded = decode_body(b"plain text body");
        assert_eq!(decoded.text, "plain text body");
        assert!(!decoded.truncated);

        // Corrupt gzip: the decoder errors before any output, so the lossy
        // fallback is EMPTY text (not the raw bytes), a decode error is not a
        // truncation, and the body is rejected as invalid gzip.
        let decoded = decode_body(&[0x1f, 0x8b, 0xff, 0xff]);
        assert!(decoded.invalid_gzip);
        assert_eq!(
            decoded.text, "",
            "corrupt gzip decodes to the empty lossy fallback"
        );
        assert!(!decoded.truncated, "a decode error is not a truncation");
    }

    #[test]
    fn gzip_bomb_is_capped() {
        let bomb = gzip_bytes(&vec![b'a'; MAX_DECOMPRESSED_BYTES + 1024]);
        let decoded = decode_body(&bomb);
        assert!(decoded.truncated);
        assert_eq!(decoded.text.len(), MAX_DECOMPRESSED_BYTES);
    }

    #[test]
    fn flag_parsing() {
        let mut params = HashMap::new();
        params.insert("in_call".to_string(), "1".to_string());
        let headers = HeaderMap::new();
        assert!(flag(&params, &headers, "in_call", "x-restsend-in-call"));
        params.insert("in_call".to_string(), "0".to_string());
        assert!(!flag(&params, &headers, "in_call", "x-restsend-in-call"));
    }

    #[test]
    fn rate_limiter_buckets_per_key() {
        let key = format!("test-{:#x}", std::ptr::from_ref(&KEY_WITNESS) as u64);
        // Fresh key: first request passes; the guard is a budget, so just
        // verify accounting counts up and resets are keyed independently.
        assert!(rate_limit_ok(&key));
        let map = limiter().lock();
        assert_eq!(map.get(&key).map(|(_, c)| *c), Some(1));
        drop(map);

        // Exhaust the budget: calls 2..=RATE_LIMIT_PER_MIN pass, the next one
        // must be REJECTED — the guard must actually limit, not just count.
        for _ in 1..RATE_LIMIT_PER_MIN {
            assert!(rate_limit_ok(&key), "calls within the budget must pass");
        }
        assert!(
            !rate_limit_ok(&key),
            "the call after RATE_LIMIT_PER_MIN must be rejected"
        );
        // A different key keeps an independent budget.
        let other = format!("{key}-other");
        assert!(rate_limit_ok(&other), "budgets must be keyed independently");
    }
    static KEY_WITNESS: u8 = 0;

    #[test]
    fn abnormal_classification() {
        assert!(is_abnormal_event("panic"));
        assert!(is_abnormal_event("link_lost"));
        assert!(!is_abnormal_event("update_success"));
        assert!(!is_abnormal_event("diag_run"));
    }

    #[test]
    fn client_report_kind_predicate() {
        assert!(is_client_report_kind("cr:panic"));
        assert!(is_client_report_kind(CR_UPDATE_CHECK));
        assert!(!is_client_report_kind("locator"));
        assert!(!is_client_report_kind("system_capacity"));
    }
}

