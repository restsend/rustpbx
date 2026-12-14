//! Release / version management.
//!
//! Metadata lives in a single `release.toml` document managed through the
//! generated-config store ([`GeneratedConfigStore`], category `release`):
//! a plain file under the config directory, or a row in the `config_entry`
//! table when `proxy.use_db_config()` is enabled — no dedicated DB table.
//!
//! Artifacts are stored through a local directory or an S3-compatible
//! bucket — the release pipeline has its **own** storage configuration,
//! independent from call-recording storage, while sharing the same
//! [`crate::storage`] engine underneath. The backend comes from (highest
//! priority first):
//!
//! 1. the storage saved on the console releases page — persisted as
//!    `release/storage.toml` in the generated-config store (auth-required
//!    `GET/PUT/DELETE {api_prefix}/release/storage`);
//! 2. `[release].storage` in `config.toml`;
//! 3. the default local `storage/releases` directory.
//!
//! Each upload may pick `local` or `s3` explicitly (multipart field
//! `storage`); without the field the effective default above applies.
//! S3 objects are recorded as `s3://{bucket}/{key}`; download endpoints
//! rewrite them into presigned URLs on demand (default 24h, see
//! `[release].signed_url_expiry_secs`).
//!
//! Public (unauthenticated) endpoints, consumed by desktop update clients
//! (e.g. restsend-pc `update.rs`):
//! - `GET {api_prefix}/release`                      — bare `UpdateMeta` JSON of the latest published release
//! - `GET {api_prefix}/release/list`                 — published releases
//! - `GET {api_prefix}/release/{version}/download`   — stream local file / 302 to presigned URL
//!
//! Releases may be tagged with one or more environments
//! ([`RELEASE_ENVIRONMENTS`]: `testing` / `stable` / `preview`). Update
//! clients pass their environment as the `env` query param; only releases
//! tagged with that environment (or untagged ones — visible everywhere, the
//! legacy default) are considered for the "latest" pick.
//!
//! Mutations require authentication (session cookie or Bearer token).

use crate::config::ReleaseConfig;
use crate::config_store::GeneratedConfigStore;
use crate::console::ConsoleState;
use crate::console::config_helpers::{json_error, ok_json};
use crate::console::middleware::AuthRequired;
use crate::models::runtime_snapshot::{
    ActiveModel as SnapshotActiveModel, Column as SnapshotColumn, Entity as SnapshotEntity,
};
use crate::storage::{Storage, StorageConfig as ArtifactStorage};
use axum::{
    Json, Router,
    body::Body,
    extract::{Multipart, Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

/// Config-store category holding `release.toml`.
pub const RELEASE_CATEGORY: &str = "release";
/// Config-store entry name for the release manifest.
pub const RELEASE_ENTRY: &str = "release.toml";
/// Config-store entry holding the storage backend saved on the releases
/// page (`[storage]` table with a [`ArtifactStorage`] payload). Overrides
/// `[release].storage` from `config.toml` when present.
pub const RELEASE_STORAGE_ENTRY: &str = "storage.toml";

/// Closed set of release environments. A release tagged with one or more
/// environments is only served to update clients whose `env` query param
/// matches one of the tags; untagged releases (empty `environments`) stay
/// visible to every environment — the legacy default, so manifests written
/// before this field existed keep working unchanged.
pub const RELEASE_ENVIRONMENTS: [&str; 3] = ["testing", "stable", "preview"];

/// Closed set of canary rollout modes ([`Rollout::mode`]). `canary` gates
/// the release to a device allowlist plus a first-come-first-served device
/// cap; `paused` withholds it from everyone (rollback step one); `full` is
/// functionally identical to no rollout block at all (promoted).
pub const ROLLOUT_MODES: [&str; 3] = ["canary", "paused", "full"];

/// Device verdict codes stored in `num1` of `rollout:{version}` snapshot
/// rows (`instance_id` = device did). Deliberately plain integers: every
/// rollout query stays on the `(kind, created_at)` index plus scalar column
/// compares — never `json_extract`.
pub mod rollout_verdict {
    pub const ALLOWLISTED: i64 = 1;
    pub const ADMITTED: i64 = 2;
    pub const TRACK: i64 = 3;
    pub const FALLBACK: i64 = 4;
}

/// The admission critical section: cap counting and the admitted-row insert
/// must be atomic per node so a morning burst of first checks cannot exceed
/// `max_devices`. Cross-node admissions may still overshoot by (nodes - 1);
/// accepted for canary distribution.
static ROLLOUT_ADMISSION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `kind` value for the per-release rollout ledger. The kind column is 32
/// chars and `rollout:` takes 8, so versions are capped at 24 chars when a
/// rollout is attached (validated on write paths).
fn rollout_kind(version: &str) -> Option<String> {
    let version = version.trim();
    (version.len() <= 24 && !version.is_empty())
        .then(|| format!("rollout:{version}"))
}

/// Canary policy for one release. `devices` is a did allowlist (exact match
/// after trim, always admitted); `max_devices` caps additional devices
/// first-come-first-served. The identity is the client's `did` query param
/// (14-hex, REGISTER Contact `;did=` source value) — update checks without
/// one are never canary-eligible.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Rollout {
    pub mode: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_devices: Option<u32>,
    /// When this rollout (re)entered canary, RFC3339. Set automatically on
    /// upload/PUT; policy edits and pause/resume keep the clock, so the
    /// badge answers "已灰度多久" across the whole campaign. Re-gating after
    /// `full` (or from no block) starts a new campaign.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

/// Upload body limit for release artifacts (2 GiB). Axum's default 2 MiB
/// limit is far too small for application packages.
const MAX_UPLOAD_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// Serializes read-modify-write cycles on `release.toml`.
static RELEASE_FILE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// One `[[releases]]` entry of `release.toml`. The optional policy fields are
/// passed through verbatim to update clients (restsend-pc `UpdateMeta`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ReleaseDoc {
    pub version: String,
    pub file_name: String,
    /// Local key relative to the artifact storage root, `s3://{bucket}/{key}`
    /// for S3 objects, or an external `http(s)://` URL.
    pub storage_path: String,
    #[serde(default)]
    pub file_size: u64,
    #[serde(default)]
    pub sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    #[serde(default)]
    pub published: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_supported: Option<String>,
    /// Non-forced download window `HH:MM-HH:MM`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit_kbps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force_rate_limit_kbps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
    /// Quick-rollback marker: this package is tagged `version` = X but is
    /// actually the same build as the version recorded here. Update clients
    /// already running that version treat the release as up-to-date and
    /// skip download/apply entirely (restsend-pc `UpdateMeta.equivalent_to`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equivalent_to: Option<String>,
    /// Environments this release targets ([`RELEASE_ENVIRONMENTS`]). Empty
    /// (or missing — `#[serde(default)]`) means "visible to every
    /// environment", which is what legacy manifests deserialize to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub environments: Vec<String>,
    /// Canary policy. `None` (or missing — every manifest written before
    /// this field existed) means the release is served to everyone. Old
    /// nodes reading a manifest that carries this block silently ignore it
    /// and serve the release to everyone: upgrade every console node before
    /// enabling any rollout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<Rollout>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

/// Root document of `release.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ReleaseFile {
    releases: Vec<ReleaseDoc>,
}

/// Root document of `release/storage.toml` — the storage backend saved from
/// the console releases page. Wrapped in a table so the TOML file reads
/// `[storage] type = "s3" …`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ReleaseStorageFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    storage: Option<ArtifactStorage>,
}

/// Which backend an upload targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageKind {
    Local,
    S3,
}

impl StorageKind {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "local" => Some(Self::Local),
            "s3" => Some(Self::S3),
            _ => None,
        }
    }
}

fn storage_kind_of(cfg: &ArtifactStorage) -> StorageKind {
    match cfg {
        ArtifactStorage::Local { .. } => StorageKind::Local,
        ArtifactStorage::S3 { .. } => StorageKind::S3,
    }
}

fn default_local_storage() -> ArtifactStorage {
    ArtifactStorage::Local {
        path: "storage/releases".to_string(),
    }
}

// ── Routes ──────────────────────────────────────────────────────────────

/// Console page routes (nested under base_path).
pub fn urls() -> Router<Arc<ConsoleState>> {
    Router::new().route("/releases", get(releases_page))
}

/// API routes (nested under api_prefix). GETs under `/release` are exempt
/// from `api_auth_middleware` (see `src/api/mod.rs`) so update clients can
/// check/download without credentials; mutations stay authenticated. The
/// rollout view is a GET but deliberately outside the public exemption list,
/// so the device lists require console credentials.
pub fn api_urls() -> Router<Arc<ConsoleState>> {
    Router::new()
        .route("/release", get(check_update_handler).post(upload_handler))
        .route("/release/list", get(list_releases_handler))
        .route("/release/{version}/download", get(download_handler))
        .route(
            "/release/{version}",
            axum::routing::put(update_release_handler).delete(delete_release_handler),
        )
        .route("/release/{version}/rollback", post(rollback_handler))
        .route("/release/{version}/promote", post(promote_handler))
        .route("/release/{version}/rollout", get(rollout_view_handler))
        .route(
            "/release/storage",
            get(get_storage_handler)
                .put(put_storage_handler)
                .delete(delete_storage_handler),
        )
        .layer(axum::extract::DefaultBodyLimit::max(MAX_UPLOAD_BYTES))
}

// ── Public handlers ─────────────────────────────────────────────────────

/// GET {api_prefix}/release — bare `UpdateMeta`-shaped JSON for the latest
/// published release the caller is eligible for. 404 when nothing qualifies
/// (clients treat that as "no update service" and stay silent). Query params
/// carried by clients (`version`, `build_time`, `git_commit`, `env`, `did`)
/// are logged for observability; `env` selects the release environment and
/// `did` is the canary identity: releases carrying a canary rollout are only
/// served to allowlisted devices, devices already past the baseline, or
/// devices admitted under the `max_devices` first-come-first-served cap.
/// Checks without a did always resolve to the newest ungated release.
pub async fn check_update_handler(
    State(state): State<Arc<ConsoleState>>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let requested_env = params.get("env").map(String::as_str);
    let did = params
        .get("did")
        .map(|v| crate::console::handlers::client_report::sanitize(v, 64))
        .filter(|v| !v.is_empty());
    let current = params
        .get("version")
        .map(|v| crate::console::handlers::client_report::sanitize(v, 64))
        .filter(|v| !v.is_empty());
    if let Some(current) = &current {
        tracing::debug!(
            current = %current,
            env = requested_env.unwrap_or(""),
            build_time = params.get("build_time").map(String::as_str).unwrap_or(""),
            git_commit = params.get("git_commit").map(String::as_str).unwrap_or(""),
            "release check request"
        );
        // The previously debug-logged client identity doubles as the
        // active-version telemetry (`cr:update_check` snapshot row).
        crate::console::handlers::client_report::record_update_check(&state, &params, &headers)
            .await;
    }
    let docs = match load_docs(&config_store(&state)).await {
        Ok(docs) => docs,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let resolution =
        resolve_for_check(&state, &docs, requested_env, did.as_deref(), current.as_deref()).await;
    let Some(resolution) = resolution else {
        return json_error(StatusCode::NOT_FOUND, "no release available");
    };
    // Ledger rows are the whole rollout audit trail. Admitted rows are
    // already written inside the cap critical section; the other verdicts
    // are appended here. Ungated serves carry no row.
    if let Some(did) = &did {
        let (version, code) = match resolution.verdict {
            RolloutVerdict::Allowlisted => (resolution.doc.version.as_str(), rollout_verdict::ALLOWLISTED),
            RolloutVerdict::Track => (resolution.doc.version.as_str(), rollout_verdict::TRACK),
            RolloutVerdict::Fallback => match resolution.withheld {
                Some(withheld) => (withheld.version.as_str(), rollout_verdict::FALLBACK),
                None => (resolution.doc.version.as_str(), rollout_verdict::FALLBACK),
            },
            _ => ("", 0),
        };
        if code != 0 {
            write_rollout_row(&state, version, did, code).await;
        }
    }
    match build_update_meta(&state, resolution.doc, &headers).await {
        Ok(meta) => Json(meta).into_response(),
        Err(e) => {
            tracing::warn!(version = %resolution.doc.version, error = %e, "release check failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, e)
        }
    }
}

/// GET {api_prefix}/release/list — published releases, newest version first.
/// Public endpoint: the rollout policy (and its device allowlist) is stripped
/// so the manifest stays opaque to unauthenticated callers.
pub async fn list_releases_handler(State(state): State<Arc<ConsoleState>>) -> Response {
    let mut docs = match load_docs(&config_store(&state)).await {
        Ok(docs) => docs,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    docs.retain(|d| d.published);
    for d in &mut docs {
        d.rollout = None;
    }
    sort_by_version_desc(&mut docs);
    Json(json!({ "releases": docs })).into_response()
}

/// GET {api_prefix}/release/{version}/download — stream a local artifact or
/// 302-redirect to a presigned/external URL. A paused (withdrawn) release
/// answers 404 so in-flight or window-deferred downloads started before the
/// pause fail fast and the device converges to the baseline on its next
/// check. Downloads never carry the device identity, so canary-mode
/// releases must stay downloadable — the pause is the only gate here.
pub async fn download_handler(
    State(state): State<Arc<ConsoleState>>,
    AxumPath(version): AxumPath<String>,
) -> Response {
    let docs = match load_docs(&config_store(&state)).await {
        Ok(docs) => docs,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let Some(doc) = docs
        .iter()
        .find(|d| d.published && d.version == version)
        .cloned()
    else {
        return json_error(StatusCode::NOT_FOUND, "release not found");
    };
    if doc.rollout.as_ref().is_some_and(|r| r.mode == "paused") {
        return json_error(StatusCode::NOT_FOUND, "release not found");
    }
    match serve_artifact(&state, &doc).await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(version = %version, error = %e, "release download failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, e)
        }
    }
}

// ── Authenticated handlers ──────────────────────────────────────────────

/// POST {api_prefix}/release — multipart upload (`file` + `version` +
/// optional `release_notes` / `published` / policy fields).
pub async fn upload_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    mut multipart: Multipart,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let mut version: Option<String> = None;
    let mut file_name: Option<String> = None;
    let mut data: Option<bytes::Bytes> = None;
    let mut notes: Option<String> = None;
    let mut published = true;
    let mut doc = ReleaseDoc::default();
    let mut envs: Vec<String> = Vec::new();
    let mut storage_choice: Option<StorageKind> = None;
    let mut rollout: Option<Rollout> = None;
    let mut rollout_devices: Vec<String> = Vec::new();
    let mut rollout_max_devices: Option<u32> = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        match field.name().unwrap_or_default() {
            "version" => {
                version = field.text().await.ok().map(|v| v.trim().to_string());
            }
            "storage" => {
                let raw = field.text().await.unwrap_or_default();
                match StorageKind::parse(&raw) {
                    Some(kind) => storage_choice = Some(kind),
                    None if raw.trim().is_empty() => {}
                    None => {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            format!(
                                "unknown storage `{raw}` (allowed: local, s3)"
                            ),
                        )
                    }
                }
            }
            "release_notes" => {
                notes = field.text().await.ok().map(|v| v.trim().to_string());
            }
            "published" => {
                published = !matches!(field.text().await.as_deref(), Ok("false" | "0" | ""));
            }
            // Checkbox group: the field may repeat and each value may carry
            // comma-separated extras.
            "environments" => {
                if let Ok(text) = field.text().await {
                    for part in text.split(',') {
                        let v = part.trim().to_ascii_lowercase();
                        if !v.is_empty() {
                            envs.push(v);
                        }
                    }
                }
            }
            "build_time" => doc.build_time = field.text().await.ok().and_then(trim_non_empty),
            "git_commit" => doc.git_commit = field.text().await.ok().and_then(trim_non_empty),
            "min_supported" => doc.min_supported = field.text().await.ok().and_then(trim_non_empty),
            "window" => doc.window = field.text().await.ok().and_then(trim_non_empty),
            "deadline" => doc.deadline = field.text().await.ok().and_then(trim_non_empty),
            "force" => doc.force = field.text().await.ok().map(|v| v == "true" || v == "1"),
            "rate_limit_kbps" => doc.rate_limit_kbps = field.text().await.ok().and_then(parse_u32),
            "force_rate_limit_kbps" => {
                doc.force_rate_limit_kbps = field.text().await.ok().and_then(parse_u32)
            }
            "max_attempts" => doc.max_attempts = field.text().await.ok().and_then(parse_u32),
            "equivalent_to" => doc.equivalent_to = field.text().await.ok().and_then(trim_non_empty),
            "rollout_mode" => {
                let raw = field.text().await.unwrap_or_default();
                let trimmed = raw.trim().to_ascii_lowercase();
                if !trimmed.is_empty() {
                    if !ROLLOUT_MODES.contains(&trimmed.as_str()) {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            format!("unknown rollout mode `{trimmed}` (allowed: {})", ROLLOUT_MODES.join(", ")),
                        );
                    }
                    rollout = Some(Rollout { mode: trimmed, ..Default::default() });
                }
            }
            // Textarea / repeated field: devices may be comma or newline
            // separated and may repeat.
            "rollout_devices" => {
                if let Ok(text) = field.text().await {
                    for part in text.split([',', '\n']) {
                        let v = part.trim().to_string();
                        if !v.is_empty() {
                            rollout_devices.push(v);
                        }
                    }
                }
            }
            "rollout_max_devices" => rollout_max_devices = field.text().await.ok().and_then(parse_u32),
            "file" => {
                file_name = field.file_name().map(str::to_string);
                match field.bytes().await {
                    Ok(b) if !b.is_empty() => data = Some(b),
                    _ => {
                        return json_error(StatusCode::BAD_REQUEST, "empty upload");
                    }
                }
            }
            _ => {}
        }
    }

    let Some(data) = data else {
        return json_error(StatusCode::BAD_REQUEST, "missing `file` field");
    };
    let Some(version) = version.filter(|v| !v.is_empty()) else {
        return json_error(StatusCode::BAD_REQUEST, "`version` is required");
    };
    let Some(file_name) = file_name.filter(|n| !n.trim().is_empty()) else {
        return json_error(StatusCode::BAD_REQUEST, "upload is missing a file name");
    };
    match normalize_environments(std::mem::take(&mut envs)) {
        Ok(list) => doc.environments = list,
        Err(bad) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!(
                    "unknown environment `{bad}` (allowed: {})",
                    RELEASE_ENVIRONMENTS.join(", ")
                ),
            )
        }
    }
    if let Some(w) = &doc.window
        && let Err(e) = validate_window(w)
    {
        return json_error(StatusCode::BAD_REQUEST, e);
    }
    if let Some(mut r) = rollout.take() {
        if !rollout_devices.is_empty() {
            r.devices = rollout_devices;
        }
        if rollout_max_devices.is_some() {
            r.max_devices = rollout_max_devices;
        }
        let r = match validate_rollout(&sanitize_version(&version), &r) {
            Ok(r) => r,
            Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
        };
        if r.mode == "canary" && doc.equivalent_to.as_deref().is_some_and(|v| !v.trim().is_empty()) {
            return json_error(
                StatusCode::BAD_REQUEST,
                "a rollback package (equivalent_to set) must stay ungated — gating it would strand devices on the bad build".to_string(),
            );
        }
        let mut r = r;
        seed_rollout_since(doc.rollout.as_ref(), &mut r);
        doc.rollout = Some(r);
    }

    // Fail fast on an unusable backend choice before reading the whole
    // manifest (an unconfigured S3 target is an operator error → 400).
    if let Some(StorageKind::S3) = storage_choice
        && let Err(e) = storage_of_kind(&state, StorageKind::S3).await
    {
        return json_error(StatusCode::BAD_REQUEST, e);
    }

    match create_release(
        &state,
        CreateReleaseParams {
            version,
            file_name,
            data,
            release_notes: notes.filter(|n| !n.is_empty()),
            published,
            extra: doc,
            storage: storage_choice,
        },
    )
    .await
    {
        Ok(saved) => ok_json(json!({ "release": saved })),
        Err(e) => {
            tracing::warn!(error = %e, "release upload failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, e)
        }
    }
}

/// PUT {api_prefix}/release/{version} — patch metadata (notes, published,
/// force / window / limits…).
pub async fn update_release_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumPath(version): AxumPath<String>,
    Json(body): Json<UpdateReleaseBody>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let _guard = RELEASE_FILE_LOCK.lock().await;
    let store = config_store(&state);
    let mut docs = match load_docs(&store).await {
        Ok(docs) => docs,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let Some(doc) = docs.iter_mut().find(|d| d.version == version) else {
        return json_error(StatusCode::NOT_FOUND, "release not found");
    };
    if body.release_notes.is_some() {
        doc.release_notes = body.release_notes.filter(|n| !n.is_empty());
    }
    if let Some(v) = body.published {
        doc.published = v;
    }
    if body.force.is_some() {
        doc.force = body.force;
    }
    if body.min_supported.is_some() {
        doc.min_supported = body.min_supported.filter(|n| !n.is_empty());
    }
    if let Some(v) = body.window {
        let trimmed = v.trim().to_string();
        if !trimmed.is_empty() && let Err(e) = validate_window(&trimmed) {
            return json_error(StatusCode::BAD_REQUEST, e);
        }
        doc.window = Some(trimmed).filter(|n| !n.is_empty());
    }
    if body.deadline.is_some() {
        doc.deadline = body.deadline.filter(|n| !n.is_empty());
    }
    if body.rate_limit_kbps.is_some() {
        doc.rate_limit_kbps = body.rate_limit_kbps;
    }
    if body.force_rate_limit_kbps.is_some() {
        doc.force_rate_limit_kbps = body.force_rate_limit_kbps;
    }
    if body.max_attempts.is_some() {
        doc.max_attempts = body.max_attempts;
    }
    if body.equivalent_to.is_some() {
        doc.equivalent_to = body.equivalent_to.filter(|n| !n.is_empty());
    }
    if let Some(envs) = body.environments.as_ref() {
        match normalize_environments(envs.clone()) {
            Ok(list) => doc.environments = list,
            Err(bad) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "unknown environment `{bad}` (allowed: {})",
                        RELEASE_ENVIRONMENTS.join(", ")
                    ),
                )
            }
        }
    }
    if let Some(rollout) = body.rollout {
        // Validated against the FINAL doc state: equivalent_to may have been
        // re-pointed earlier in this same request.
        let rollout = match validate_rollout(&doc.version, &rollout) {
            Ok(r) => r,
            Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
        };
        if rollout.mode == "canary"
            && doc.equivalent_to.as_deref().is_some_and(|v| !v.trim().is_empty())
        {
            return json_error(
                StatusCode::BAD_REQUEST,
                "a rollback package (equivalent_to set) must stay ungated — gating it would strand devices on the bad build".to_string(),
            );
        }
        let mut rollout = rollout;
        seed_rollout_since(doc.rollout.as_ref(), &mut rollout);
        doc.rollout = Some(rollout);
    }
    let saved = doc.clone();
    if let Err(e) = save_docs(&store, &docs).await {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    ok_json(json!({ "release": saved }))
}

/// DELETE {api_prefix}/release/{version} — removes the artifact and the
/// manifest entry.
pub async fn delete_release_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumPath(version): AxumPath<String>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let _guard = RELEASE_FILE_LOCK.lock().await;
    let store = config_store(&state);
    let mut docs = match load_docs(&store).await {
        Ok(docs) => docs,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let Some(pos) = docs.iter().position(|d| d.version == version) else {
        return json_error(StatusCode::NOT_FOUND, "release not found");
    };
    let doc = docs.remove(pos);
    // A rollback package shares the baseline artifact (its doc references
    // the same storage_path without copying bytes). Only drop the object
    // when no surviving manifest entry still references it.
    let artifact_shared = docs.iter().any(|d| d.storage_path == doc.storage_path);
    if !artifact_shared {
        match release_storage_for(&state, &doc.storage_path).await {
            Ok(storage) => {
                if let Some(key) = artifact_object_key(&storage, &doc.storage_path) {
                    if let Err(e) = storage.delete(&key).await {
                        tracing::warn!(version = %version, error = %e, "failed to delete release artifact");
                    }
                }
            }
            Err(e) => tracing::warn!(version = %version, error = %e, "release storage unavailable"),
        }
    }
    if let Err(e) = save_docs(&store, &docs).await {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    ok_json(json!({ "deleted": version }))
}

/// POST {api_prefix}/release/{version}/rollback — one-click canary
/// withdrawal: publish the baseline build again under a bumped version with
/// `equivalent_to` pointing at the baseline (baseline clients skip it via
/// the client-side marker match; devices on the canary "upgrade" back to the
/// old build) and pause the target so it stops reaching new devices.
///
/// The baseline is picked automatically: the highest published ungated
/// release below the target, computed per environment tag the target is
/// visible in. Inconsistent per-env baselines (or none at all) answer 400
/// unless `to` names the fallback explicitly. Idempotent: an already
/// published rollback package carrying the same effective build answers the
/// existing entry instead of stacking another one.
#[derive(Debug, Default, Deserialize)]
pub struct RollbackBody {
    /// Explicit baseline version; required when per-env baselines disagree.
    pub to: Option<String>,
    /// Override the auto-bumped package version.
    pub version: Option<String>,
    /// Override `force` on the published package (default: inherited from
    /// the target so the rollback travels the same channel).
    pub force: Option<bool>,
    /// Override the auto-generated notes.
    pub notes: Option<String>,
}

pub async fn rollback_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumPath(version): AxumPath<String>,
    body: Option<Json<RollbackBody>>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let _guard = RELEASE_FILE_LOCK.lock().await;
    let store = config_store(&state);
    let mut docs = match load_docs(&store).await {
        Ok(docs) => docs,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let Some(target_idx) = docs.iter().position(|d| d.version == version) else {
        return json_error(StatusCode::NOT_FOUND, "release not found");
    };
    if !docs[target_idx].published {
        return json_error(StatusCode::BAD_REQUEST, "target release is not published");
    }

    // Resolve the baseline (auto or explicit).
    let baseline_doc = match body.to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(explicit) => match docs
            .iter()
            .find(|d| d.version == explicit && d.published && is_ungated(d))
        {
            Some(b) => b.clone(),
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("`to` must name a published ungated release, got `{explicit}`"),
                );
            }
        },
        None => match pick_rollback_baseline(&docs, &docs[target_idx]) {
            Ok(Some(b)) => b.clone(),
            Ok(None) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "no published ungated release below the target to roll back to",
                );
            }
            Err(inconsistent) => return json_error(StatusCode::BAD_REQUEST, inconsistent),
        },
    };

    // Idempotency: an existing higher published package with the same
    // effective build is the rollback already.
    let baseline_build = effective_build(&baseline_doc).to_string();
    if let Some(existing) = docs.iter().find(|d| {
        d.published
            && version_cmp(&d.version, &docs[target_idx].version) == std::cmp::Ordering::Greater
            && effective_build(d) == baseline_build.as_str()
    }) {
        return ok_json(json!({ "rollback": existing, "existing": true }));
    }

    // Bump the target's patch component; skip versions already taken.
    let taken: std::collections::HashSet<&str> =
        docs.iter().map(|d| d.version.as_str()).collect();
    let new_version = body
        .version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(sanitize_version)
        .unwrap_or_else(|| bump_version(&docs[target_idx].version, &taken));
    if docs.iter().any(|d| d.version == new_version) {
        return json_error(StatusCode::BAD_REQUEST, format!("version `{new_version}` already exists"));
    }

    let target = docs[target_idx].clone();
    let rollback = ReleaseDoc {
        version: new_version.clone(),
        // Reference the baseline artifact — no bytes are copied. The
        // deletion guards keep the shared object alive while either entry
        // survives.
        storage_path: baseline_doc.storage_path.clone(),
        file_name: baseline_doc.file_name.clone(),
        file_size: baseline_doc.file_size,
        sha256: baseline_doc.sha256.clone(),
        build_time: baseline_doc.build_time.clone(),
        git_commit: baseline_doc.git_commit.clone(),
        equivalent_to: Some(baseline_build),
        release_notes: body.notes.or_else(|| {
            Some(format!(
                "Rollback of {}: rebuild of the {} baseline",
                target.version, baseline_doc.version
            ))
        }),
        published: true,
        force: body.force.or(target.force),
        window: target.window.clone(),
        environments: target.environments.clone(),
        created_at: Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        ..Default::default()
    };
    // Withdraw the target in the same manifest write: new devices stop
    // seeing it immediately; the rollback package takes over the walk.
    docs[target_idx].rollout = match docs[target_idx].rollout.take() {
        Some(mut r) => {
            r.mode = "paused".to_string();
            Some(r)
        }
        None => None,
    };
    docs.push(rollback.clone());
    if let Err(e) = save_docs(&store, &docs).await {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    ok_json(json!({ "rollback": rollback, "paused": target.version, "existing": false }))
}

/// POST {api_prefix}/release/{version}/promote — flip the canary to the
/// official release: `mode = "full"` (functionally identical to no rollout
/// block, but the saved device list stays for audit and later re-gating).
/// Optional same-call overrides for the environment tags and the force flag
/// (the two things operators usually set at promotion time).
#[derive(Debug, Default, Deserialize)]
pub struct PromoteBody {
    pub environments: Option<Vec<String>>,
    pub force: Option<bool>,
}

pub async fn promote_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumPath(version): AxumPath<String>,
    body: Option<Json<PromoteBody>>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let _guard = RELEASE_FILE_LOCK.lock().await;
    let store = config_store(&state);
    let mut docs = match load_docs(&store).await {
        Ok(docs) => docs,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let Some(doc) = docs.iter_mut().find(|d| d.version == version) else {
        return json_error(StatusCode::NOT_FOUND, "release not found");
    };
    if let Some(envs) = body.environments.as_ref() {
        match normalize_environments(envs.clone()) {
            Ok(list) => doc.environments = list,
            Err(bad) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("unknown environment `{bad}` (allowed: {})", RELEASE_ENVIRONMENTS.join(", ")),
                )
            }
        }
    }
    if let Some(force) = body.force {
        doc.force = Some(force);
    }
    // Idempotent: a release already serving everyone (no block or full) is
    // a no-op — don't fabricate a block where none exists.
    let already_full = effective_mode(doc).is_none();
    if let Some(r) = doc.rollout.as_mut() {
        r.mode = "full".to_string();
    }
    let saved = doc.clone();
    if let Err(e) = save_docs(&store, &docs).await {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    ok_json(json!({ "release": saved, "existing": already_full }))
}

/// GET {api_prefix}/release/{version}/rollout — the canary cohort view:
/// policy plus per-device ledger lists folded from the scalar snapshot rows
/// (`rollout:{version}` kind). Authenticated: the device lists are internal.
#[derive(Debug, sea_orm::FromQueryResult)]
struct RolloutDeviceRow {
    instance_id: Option<String>,
    first: Option<chrono::DateTime<chrono::Utc>>,
    last: Option<chrono::DateTime<chrono::Utc>>,
    checks: i64,
}

/// One grouped list of the rollout ledger (`rollout:{version}` kind) for a
/// verdict code — scalar columns only.
async fn rollout_device_list(
    db: &sea_orm::DatabaseConnection,
    kind: Option<String>,
    code: i64,
) -> serde_json::Value {
    let Some(kind) = kind else { return json!({ "count": 0, "devices": [] }) };
    let rows: Vec<RolloutDeviceRow> = SnapshotEntity::find()
        .select_only()
        .column(SnapshotColumn::InstanceId)
        .column_as(SnapshotColumn::CreatedAt.min(), "first")
        .column_as(SnapshotColumn::CreatedAt.max(), "last")
        .column_as(SnapshotColumn::Id.count(), "checks")
        .filter(SnapshotColumn::Kind.eq(kind))
        .filter(SnapshotColumn::Num1.eq(code))
        .group_by(SnapshotColumn::InstanceId)
        .order_by_asc(SnapshotColumn::CreatedAt.min())
        .into_model::<RolloutDeviceRow>()
        .all(db)
        .await
        .unwrap_or_default();
    let count = rows.len();
    json!({
        "count": count,
        "devices": rows.into_iter().map(|r| json!({
            "did": r.instance_id.unwrap_or_default(),
            "first": r.first,
            "last": r.last,
            "checks": r.checks,
        })).collect::<Vec<_>>(),
    })
}

pub async fn rollout_view_handler(
    State(state): State<Arc<ConsoleState>>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
    AxumPath(version): AxumPath<String>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "read").await {
        return resp;
    }
    let docs = match load_docs(&config_store(&state)).await {
        Ok(docs) => docs,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let Some(doc) = docs.iter().find(|d| d.version == version) else {
        return json_error(StatusCode::NOT_FOUND, "release not found");
    };
    let kind = rollout_kind(&doc.version);
    let admitted = rollout_device_list(state.db(), kind.clone(), rollout_verdict::ADMITTED).await;
    let track = rollout_device_list(state.db(), kind.clone(), rollout_verdict::TRACK).await;
    let fallback = rollout_device_list(state.db(), kind, rollout_verdict::FALLBACK).await;
    let locale = crate::console::i18n::detect_locale(
        &headers,
        state.i18n.available_locales(),
        state.i18n.default_locale(),
    );
    Json(json!({
        "version": doc.version,
        "policy": doc.rollout,
        "duration": humanize_canary_duration(
            &locale,
            doc.rollout.as_ref().and_then(|r| r.since.as_ref()),
        ),
        "admitted": admitted,
        "track": track,
        "fallback": fallback,
    }))
    .into_response()
}

/// GET {base_path}/releases — console management page.
pub async fn releases_page(
    State(state): State<Arc<ConsoleState>>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "read").await {
        return resp;
    }
    let mut docs = match load_docs(&config_store(&state)).await {
        Ok(docs) => docs,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    sort_by_version_desc(&mut docs);
    let current_user = state.build_current_user_ctx(&user).await;
    // Tera lacks a `starting_with` test — precompute the storage badge.
    let mut releases: Vec<serde_json::Value> = Vec::with_capacity(docs.len());
    for d in docs.iter() {
        let mut v = serde_json::to_value(d).unwrap_or(json!({}));
        v["storage_is_s3"] = json!(d.storage_path.trim().starts_with("s3://"));
        // One-click actions: promote is offered for any live gating; rollback
        // plans are precomputed so the confirm dialog needs no extra
        // roundtrip (a None plan means the server will reject with the
        // reason — usually an inconsistent per-env baseline).
        v["can_promote"] = json!(d.rollout.as_ref().is_some_and(|r| r.mode != "full"));
        v["rollback_plan"] = match rollback_plan(&docs, d) {
            Ok(Some(plan)) => plan,
            _ => serde_json::Value::Null,
        };
        // Canary rows carry live cohort stats: served device count (against
        // the FCFS cap) and the campaign duration in the request locale.
        if effective_mode(d) == Some("canary") {
            let served = rollout_served_devices(&state, &d.version).await;
            v["canary_served"] = json!(served);
            v["canary_cap"] = json!(d.rollout.as_ref().and_then(|r| r.max_devices));
            let locale = crate::console::i18n::detect_locale(
                &headers,
                state.i18n.available_locales(),
                state.i18n.default_locale(),
            );
            v["canary_duration"] = json!(humanize_canary_duration(
                &locale,
                d.rollout.as_ref().and_then(|r| r.since.as_ref()),
            ));
        }
        releases.push(v);
    }
    state.render_with_headers(
        "console/releases.html",
        json!({
            "nav_active": "releases",
            "releases": releases,
            "current_user": current_user,
        }),
        &headers,
    )
}

// ── Storage settings (releases page) ────────────────────────────────────

/// GET {api_prefix}/release/storage — the storage backend currently in
/// effect for release artifacts, with a `source` marker (`stored` = saved on
/// this page, `config` = `config.toml [release].storage`, `default` = built-in
/// local directory). Credentials are never returned; only `has_credentials`.
pub async fn get_storage_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "read").await {
        return resp;
    }
    let store = config_store(&state);
    let stored = stored_storage(&store).await;
    let from_toml = state
        .config()
        .release
        .as_ref()
        .and_then(|r| r.storage.clone());
    let (cfg, source) = match (stored, from_toml) {
        (Some(cfg), _) => (cfg, "stored"),
        (None, Some(cfg)) => (cfg, "config"),
        (None, None) => (default_local_storage(), "default"),
    };
    Json(storage_json(&cfg, source)).into_response()
}

/// PUT {api_prefix}/release/storage — save the storage backend on this page
/// (overrides `config.toml [release].storage`). `type` selects `local`
/// (`path`) or `s3` (`vendor`/`bucket`/`region`/`endpoint`/`prefix` +
/// credentials). Blank credential fields keep the credentials already saved
/// here; `clear_credentials: true` removes them (anonymous bucket access).
pub async fn put_storage_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(body): Json<UpdateStorageBody>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let store = config_store(&state);
    let existing = effective_release_storage(&state).await;
    let cfg = match storage_from_update_body(&body, Some(&existing)) {
        Ok(cfg) => cfg,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let content = match toml::to_string_pretty(&ReleaseStorageFile {
        storage: Some(cfg.clone()),
    }) {
        Ok(c) => c,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to encode storage.toml: {e}"),
            )
        }
    };
    if let Err(e) = store
        .write(RELEASE_CATEGORY, RELEASE_STORAGE_ENTRY, &content)
        .await
    {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to persist storage.toml: {e}"),
        );
    }
    Json(storage_json(&cfg, "stored")).into_response()
}

/// DELETE {api_prefix}/release/storage — drop the page-saved storage config
/// and fall back to `config.toml [release].storage` (or the default local
/// directory).
pub async fn delete_storage_handler(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let store = config_store(&state);
    if let Err(e) = store
        .delete(RELEASE_CATEGORY, RELEASE_STORAGE_ENTRY)
        .await
    {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to remove storage.toml: {e}"),
        );
    }
    Json(json!({ "deleted": true })).into_response()
}

// ── Request bodies ──────────────────────────────────────────────────────

#[derive(Debug, Default, Deserialize)]
pub struct UpdateStorageBody {
    /// `local` or `s3`.
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    /// Local artifact directory (`type = "local"`).
    pub path: Option<String>,
    pub vendor: Option<String>,
    pub bucket: Option<String>,
    pub region: Option<String>,
    pub endpoint: Option<String>,
    /// Optional key prefix inside the bucket.
    pub prefix: Option<String>,
    /// Non-empty values (re)set the credential; blank keeps what is already
    /// saved on this page.
    pub access_key: Option<String>,
    pub secret_key: Option<String>,
    /// Drop both credentials → anonymous/public bucket access.
    #[serde(default)]
    pub clear_credentials: bool,
}

/// Parameters for [`create_release`] (kept non-multipart so tests and future
/// callers can upload without building multipart bodies).
pub struct CreateReleaseParams {
    pub version: String,
    pub file_name: String,
    pub data: bytes::Bytes,
    pub release_notes: Option<String>,
    pub published: bool,
    /// Policy passthrough fields collected from the upload form.
    pub extra: ReleaseDoc,
    /// Explicit backend for this artifact (`local` / `s3` from the upload
    /// form). `None` = the effective default backend.
    pub storage: Option<StorageKind>,
}

// ── Storage resolution ──────────────────────────────────────────────────

/// The storage backend saved on the releases page, if any.
async fn stored_storage(store: &GeneratedConfigStore) -> Option<ArtifactStorage> {
    match store.read(RELEASE_CATEGORY, RELEASE_STORAGE_ENTRY).await {
        Ok(Some(content)) => match toml::from_str::<ReleaseStorageFile>(&content) {
            Ok(file) => file.storage,
            Err(e) => {
                tracing::warn!(error = %e, "failed to parse release storage.toml, ignoring");
                None
            }
        },
        _ => None,
    }
}

/// Effective default backend: page-saved config → `config.toml
/// [release].storage` → built-in local `storage/releases`.
async fn effective_release_storage(state: &ConsoleState) -> ArtifactStorage {
    if let Some(cfg) = stored_storage(&config_store(state)).await {
        return cfg;
    }
    state
        .config()
        .release
        .as_ref()
        .and_then(|r| r.storage.clone())
        .unwrap_or_else(default_local_storage)
}

/// Backend of a specific kind. Resolution walks the page-saved config then
/// `config.toml`; `local` falls back to the built-in directory, `s3` fails
/// with an actionable message when neither source configures a bucket.
async fn storage_of_kind(state: &ConsoleState, kind: StorageKind) -> Result<ArtifactStorage, String> {
    let stored = stored_storage(&config_store(state)).await;
    let from_toml = state
        .config()
        .release
        .as_ref()
        .and_then(|r| r.storage.clone());
    for cfg in [stored, from_toml].into_iter().flatten() {
        if storage_kind_of(&cfg) == kind {
            return Ok(cfg);
        }
    }
    match kind {
        StorageKind::Local => Ok(default_local_storage()),
        StorageKind::S3 => Err(
            "S3 storage is not configured — save it on the releases page or set [release].storage in config.toml"
                .into(),
        ),
    }
}

/// Backend owning a stored artifact path: `s3://…` → the configured S3
/// bucket, anything else → the local directory.
async fn storage_for_path(state: &ConsoleState, storage_path: &str) -> Result<ArtifactStorage, String> {
    if let Some(path) = storage_path.trim().strip_prefix("s3://") {
        let bucket = path.split('/').next().unwrap_or_default();
        let stored = stored_storage(&config_store(state)).await;
        let from_toml = state.config().release.as_ref().and_then(|r| r.storage.clone());
        // A new upload default must not redirect artifacts owned by another bucket.
        for cfg in [stored, from_toml].into_iter().flatten() {
            if matches!(&cfg, ArtifactStorage::S3 { bucket: configured, .. } if configured == bucket) {
                return Ok(cfg);
            }
        }
        Err("S3 storage for the artifact bucket is not configured".into())
    } else {
        storage_of_kind(state, StorageKind::Local).await
    }
}

/// Build the effective backend for an upload with an explicit choice.
async fn resolve_upload_storage(
    state: &ConsoleState,
    choice: Option<StorageKind>,
) -> Result<ArtifactStorage, String> {
    match choice {
        Some(kind) => storage_of_kind(state, kind).await,
        None => Ok(effective_release_storage(state).await),
    }
}

/// Console-facing JSON for a storage config. Secrets never leave the server;
/// S3 configs report `has_credentials` instead.
fn storage_json(cfg: &ArtifactStorage, source: &str) -> serde_json::Value {
    match cfg {
        ArtifactStorage::Local { path } => json!({
            "type": "local",
            "path": path,
            "source": source,
        }),
        ArtifactStorage::S3 {
            vendor,
            bucket,
            region,
            access_key,
            secret_key,
            endpoint,
            prefix,
        } => json!({
            "type": "s3",
            "vendor": vendor,
            "bucket": bucket,
            "region": region,
            "endpoint": endpoint,
            "prefix": prefix,
            "has_credentials": access_key.is_some() || secret_key.is_some(),
            "source": source,
        }),
    }
}

/// Materialize the page-saved backend from a PUT body. Blank credential
/// fields inherit the credentials of the currently saved S3 config (so
/// editing e.g. the region does not silently drop the keys);
/// `clear_credentials` removes them.
fn storage_from_update_body(
    body: &UpdateStorageBody,
    existing: Option<&ArtifactStorage>,
) -> Result<ArtifactStorage, String> {
    let kind = body
        .kind
        .as_deref()
        .map(StorageKind::parse)
        .unwrap_or(None);
    match kind {
        Some(StorageKind::Local) => {
            let path = body
                .path
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .unwrap_or("storage/releases");
            Ok(ArtifactStorage::Local {
                path: path.to_string(),
            })
        }
        Some(StorageKind::S3) => {
            let field = |v: &Option<String>| -> Option<String> {
                v.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
            };
            let vendor_raw =
                field(&body.vendor).ok_or("S3 storage requires a vendor")?;
            let vendor: crate::storage::S3Vendor = serde_json::from_value(json!(vendor_raw))
                .map_err(|_| {
                    format!(
                        "unknown S3 vendor `{vendor_raw}` (expected aws/gcp/azure/aliyun/tencent/minio/digitalocean)"
                    )
                })?;
            let bucket = field(&body.bucket).ok_or("S3 storage requires a bucket")?;
            let region = field(&body.region).ok_or("S3 storage requires a region")?;
            let endpoint = field(&body.endpoint).ok_or("S3 storage requires an endpoint")?;
            let (prev_access, prev_secret) = match existing {
                Some(ArtifactStorage::S3 {
                    access_key,
                    secret_key,
                    ..
                }) => (access_key.clone(), secret_key.clone()),
                _ => (None, None),
            };
            let merge = |provided: &Option<String>,
                         previous: Option<String>|
             -> Option<String> {
                if body.clear_credentials {
                    return None;
                }
                match field(provided) {
                    Some(v) => Some(v),
                    None => previous,
                }
            };
            let access_key = merge(&body.access_key, prev_access);
            let secret_key = merge(&body.secret_key, prev_secret);
            if access_key.is_some() != secret_key.is_some() {
                return Err(
                    "access_key and secret_key must be set together (or cleared together)"
                        .into(),
                );
            }
            Ok(ArtifactStorage::S3 {
                vendor,
                bucket: bucket.to_string(),
                region: region.to_string(),
                access_key,
                secret_key,
                endpoint: Some(endpoint.to_string()),
                prefix: body
                    .prefix
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_string),
            })
        }
        None => Err("storage `type` must be `local` or `s3`".into()),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateReleaseBody {
    pub release_notes: Option<String>,
    pub published: Option<bool>,
    pub force: Option<bool>,
    pub min_supported: Option<String>,
    pub window: Option<String>,
    pub rate_limit_kbps: Option<u32>,
    pub force_rate_limit_kbps: Option<u32>,
    pub max_attempts: Option<u32>,
    pub deadline: Option<String>,
    /// Quick-rollback marker (`UpdateMeta.equivalent_to`); empty string clears.
    pub equivalent_to: Option<String>,
    /// Replace the environment tags. An explicit empty array resets the
    /// release to "visible to every environment".
    pub environments: Option<Vec<String>>,
    /// Replace the canary policy block. Absent = leave unchanged;
    /// `{"mode":"full"}` promotes (functionally identical to no block but
    /// keeps the saved device list for audit / later re-gating).
    pub rollout: Option<Rollout>,
}

/// Store the artifact and upsert the manifest entry (same version replaces).
pub async fn create_release(
    state: &Arc<ConsoleState>,
    params: CreateReleaseParams,
) -> Result<ReleaseDoc, String> {
    let version = sanitize_version(&params.version);
    if version.is_empty() {
        return Err("invalid version".into());
    }
    let safe_name = sanitize_file_name(&params.file_name);
    if safe_name.is_empty() {
        return Err("invalid file name".into());
    }
    let key = format!("{}/{}", version, safe_name);

    // Artifact writes and deletion must share the manifest's serialization boundary.
    let _guard = RELEASE_FILE_LOCK.lock().await;
    let store = config_store(state);
    let mut docs = load_docs(&store).await?;

    let storage_cfg = match resolve_upload_storage(state, params.storage).await {
        Ok(cfg) => cfg,
        Err(e) => return Err(e),
    };
    let storage = Storage::new(&storage_cfg).map_err(|e| format!("storage unavailable: {e}"))?;
    storage
        .write(&key, params.data.clone())
        .await
        .map_err(|e| format!("failed to store artifact: {e}"))?;
    let storage_path = artifact_storage_path(&storage_cfg, &key);

    let mut hasher = Sha256::new();
    hasher.update(&params.data);
    let sha256: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    // Re-upload of the same version: drop the previous artifact if it now
    // points somewhere else, then replace the entry. The old artifact may
    // live in the other backend (local ↔ S3), so resolve its storage from
    // the recorded path kind.
    if let Some(pos) = docs.iter().position(|d| d.version == version) {
        let old = docs.remove(pos);
        if old.storage_path != storage_path
            && !docs.iter().any(|d| d.storage_path == old.storage_path)
        {
            // No other manifest entry references the old artifact — safe to
            // drop. A rollback package keeps the baseline object alive by
            // referencing the same storage_path.
            match storage_for_path(state, &old.storage_path).await {
                Ok(old_cfg) => {
                    if let Ok(old_storage) = Storage::new(&old_cfg) {
                        if let Some(old_key) =
                            artifact_object_key(&old_storage, &old.storage_path)
                        {
                            if let Err(e) = old_storage.delete(&old_key).await {
                                tracing::warn!(version = %version, error = %e, "failed to clean previous artifact");
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(version = %version, error = %e, "previous artifact backend unavailable");
                }
            }
        }
    }

    let doc = ReleaseDoc {
        version,
        file_name: safe_name,
        storage_path,
        file_size: params.data.len() as u64,
        sha256,
        release_notes: params.release_notes,
        published: params.published,
        build_time: params.extra.build_time,
        git_commit: params.extra.git_commit,
        force: params.extra.force,
        min_supported: params.extra.min_supported,
        window: params.extra.window,
        rate_limit_kbps: params.extra.rate_limit_kbps,
        force_rate_limit_kbps: params.extra.force_rate_limit_kbps,
        max_attempts: params.extra.max_attempts,
        deadline: params.extra.deadline,
        equivalent_to: params.extra.equivalent_to,
        environments: params.extra.environments,
        rollout: params.extra.rollout,
        created_at: Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
    };
    docs.push(doc.clone());
    save_docs(&store, &docs).await?;
    Ok(doc)
}

// ── Internals ───────────────────────────────────────────────────────────

/// Generated-config store for `release.toml`: file-backed or DB-backed
/// (`config_entry`) following `proxy.use_db_config()`. Falls back to the
/// shared console database when the console runs without an app context
/// (e.g. tests).
fn config_store(state: &ConsoleState) -> GeneratedConfigStore {
    // The release storage entry carries upload credentials: attach the
    // config-scoped cipher when the app is reachable.
    let cipher = state
        .app_state()
        .map(|app| app.core.cipher.config.clone());
    let store = match state.app_state() {
        Some(app) => GeneratedConfigStore::from_config(&app.config(), app.db()),
        None => GeneratedConfigStore::db(state.db().clone()),
    };
    match cipher {
        Some(cipher) => store.with_cipher(cipher),
        None => store,
    }
}

fn release_config(state: &ConsoleState) -> ReleaseConfig {
    state.config().release.clone().unwrap_or_default()
}

async fn load_docs(store: &GeneratedConfigStore) -> Result<Vec<ReleaseDoc>, String> {
    match store.read(RELEASE_CATEGORY, RELEASE_ENTRY).await {
        Ok(Some(content)) => toml::from_str::<ReleaseFile>(&content)
            .map(|f| f.releases)
            .map_err(|e| format!("failed to parse release.toml: {e}")),
        Ok(None) => Ok(Vec::new()),
        Err(e) => Err(format!("failed to read release.toml: {e}")),
    }
}

async fn save_docs(store: &GeneratedConfigStore, docs: &[ReleaseDoc]) -> Result<(), String> {
    let content = toml::to_string_pretty(&ReleaseFile {
        releases: docs.to_vec(),
    })
    .map_err(|e| format!("failed to encode release.toml: {e}"))?;
    store
        .write(RELEASE_CATEGORY, RELEASE_ENTRY, &content)
        .await
        .map_err(|e| format!("failed to persist release.toml: {e}"))
}

/// Object key for a stored `storage_path`, resolvable against `storage`.
/// Returns `None` for external URLs or paths belonging to another bucket.
/// Plain relative keys (local artifacts) are returned as-is.
fn artifact_object_key(storage: &Storage, storage_path: &str) -> Option<String> {
    let raw = storage_path.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("http://") || raw.starts_with("https://") || raw.starts_with("s3://") {
        return storage.object_key_from_url(raw);
    }
    let key = raw.trim_start_matches('/');
    (!key.is_empty()).then(|| key.to_string())
}

/// Canonical `storage_path` for a freshly uploaded key: `s3://{bucket}/{key}`
/// for S3 buckets, plain relative key for local directories.
fn artifact_storage_path(storage_cfg: &ArtifactStorage, key: &str) -> String {
    match storage_cfg {
        ArtifactStorage::S3 { bucket, .. } => {
            format!(
                "s3://{}/{}",
                bucket.trim_matches('/'),
                key.trim_start_matches('/')
            )
        }
        _ => key.trim_start_matches('/').to_string(),
    }
}

/// Published, non-empty-version candidates visible to `env`, newest first.
/// `env` is the update client's environment (`?env=` query param):
/// `None`/empty (legacy clients) sees every published doc; some `env` sees
/// docs tagged with that environment plus untagged ones.
fn rollout_candidates<'a>(docs: &'a [ReleaseDoc], env: Option<&str>) -> Vec<&'a ReleaseDoc> {
    let env = env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let mut candidates: Vec<&ReleaseDoc> = docs
        .iter()
        .filter(|d| d.published && !d.version.trim().is_empty())
        .filter(|d| match &env {
            None => true,
            Some(env) => {
                d.environments.is_empty() || d.environments.iter().any(|e| e.eq_ignore_ascii_case(env))
            }
        })
        .collect();
    candidates.sort_by(|a, b| version_cmp(&b.version, &a.version));
    candidates
}

fn sort_by_version_desc(docs: &mut Vec<ReleaseDoc>) {
    docs.sort_by(|a, b| version_cmp(&b.version, &a.version));
}

// ── Canary rollout ──────────────────────────────────────────────────────

/// Effective read-side mode. `None` = ungated (no block or `full`). Unknown
/// mode strings (hand-edited manifests — the write paths validate) fail
/// closed and behave like `paused`: withheld from everyone rather than
/// leaked to everyone.
fn effective_mode(doc: &ReleaseDoc) -> Option<&str> {
    match doc.rollout.as_ref() {
        None => None,
        Some(r) if r.mode == "full" => None,
        Some(r) if r.mode == "canary" || r.mode == "paused" => Some(r.mode.as_str()),
        Some(_) => Some("paused"),
    }
}

fn is_ungated(doc: &ReleaseDoc) -> bool {
    effective_mode(doc).is_none()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RolloutVerdict {
    /// Newest eligible release is ungated and no canary refused the device.
    Ungated,
    /// Device is on the release's did allowlist.
    Allowlisted,
    /// Device was admitted under `max_devices` (ledger row written inside
    /// the admission critical section).
    Admitted,
    /// Device already runs a build newer than the release's baseline.
    Track,
    /// Device was refused the canary and fell through to the baseline.
    Fallback,
}

struct CheckResolution<'a> {
    doc: &'a ReleaseDoc,
    verdict: RolloutVerdict,
    /// Topmost canary that refused this device; drives the fallback ledger
    /// row and the release-page rollback plan.
    withheld: Option<&'a ReleaseDoc>,
}

/// Resolve which release an update check is served, and under which rollout
/// verdict. Candidates walk newest-first among the published releases
/// visible to `env`:
///
/// 1. ungated (`full` / no block) → served, walk ends;
/// 2. `paused` → skipped, invisible to everyone;
/// 3. `canary` → allowlisted did, or a build newer than the candidate's
///    baseline (already on the canary line), or — topmost canary only — a
///    did admitted under `max_devices`; otherwise the candidate is
///    *withheld* and the walk continues on lower candidates. Lower canaries
///    never admit: one FCFS rollout is active at a time.
///
/// Checks without a did are never canary-eligible. Cap reads fail closed:
/// a database error withholds the canary rather than admitting everyone.
async fn resolve_for_check<'a>(
    state: &ConsoleState,
    docs: &'a [ReleaseDoc],
    env: Option<&str>,
    did: Option<&str>,
    current: Option<&str>,
) -> Option<CheckResolution<'a>> {
    let env = env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let candidates = rollout_candidates(docs, env.as_deref());
    let mut withheld: Option<&ReleaseDoc> = None;
    let mut canary_seen = false;
    for (idx, cand) in candidates.iter().enumerate() {
        match effective_mode(cand) {
            None => {
                let verdict = if withheld.is_some() {
                    RolloutVerdict::Fallback
                } else {
                    RolloutVerdict::Ungated
                };
                return Some(CheckResolution { doc: cand, verdict, withheld });
            }
            Some("paused") => continue,
            Some(_) => {
                let rollout = cand.rollout.as_ref().expect("canary implies a rollout block");
                let Some(did) = did else {
                    if !canary_seen {
                        canary_seen = true;
                        withheld = Some(cand);
                    }
                    continue;
                };
                if rollout.devices.iter().any(|d| d == did) {
                    return Some(CheckResolution {
                        doc: cand,
                        verdict: RolloutVerdict::Allowlisted,
                        withheld,
                    });
                }
                let on_track = baseline_below(&candidates[idx + 1..], cand)
                    .and_then(|baseline| {
                        current
                            .map(|c| version_cmp(c, &baseline) == std::cmp::Ordering::Greater)
                    })
                    .unwrap_or(false);
                if on_track {
                    return Some(CheckResolution {
                        doc: cand,
                        verdict: RolloutVerdict::Track,
                        withheld,
                    });
                }
                if !canary_seen {
                    canary_seen = true;
                    withheld = Some(cand);
                    let admit = match rollout.max_devices {
                        Some(max) => cap_decision(state, &cand.version, did, max).await,
                        None => false,
                    };
                    if admit {
                        return Some(CheckResolution {
                            doc: cand,
                            verdict: RolloutVerdict::Admitted,
                            withheld: None,
                        });
                    }
                }
                continue;
            }
        }
    }
    None
}

/// Does `did` already hold an admitted ledger row for this release? Rechecks
/// keep early admissions stable when the cap later fills.
async fn device_already_admitted(state: &ConsoleState, version: &str, did: &str) -> bool {
    let Some(kind) = rollout_kind(version) else { return false };
    SnapshotEntity::find()
        .filter(SnapshotColumn::Kind.eq(kind))
        .filter(SnapshotColumn::Num1.eq(rollout_verdict::ADMITTED))
        .filter(SnapshotColumn::InstanceId.eq(did))
        .one(state.db())
        .await
        .map(|row| row.is_some())
        .unwrap_or(false)
}

/// Has the first-come-first-served cap filled? Threshold form: stop at
/// `max` distinct other devices instead of counting the whole window — the
/// decision never needs the exact number. Devices hold no self-exclusion
/// here on purpose: "already admitted → serve" is the single guard for
/// early admissions ([`cap_decision`]), and a DB error fails closed.
async fn device_cap_reached(state: &ConsoleState, version: &str, max: u32) -> bool {
    let Some(kind) = rollout_kind(version) else { return true };
    let rows: Vec<Option<String>> = match SnapshotEntity::find()
        .select_only()
        .column(SnapshotColumn::InstanceId)
        .filter(SnapshotColumn::Kind.eq(kind))
        .filter(SnapshotColumn::Num1.eq(rollout_verdict::ADMITTED))
        .distinct()
        .limit(max as u64)
        .into_tuple::<Option<String>>()
        .all(state.db())
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "rollout cap query failed; withholding canary");
            return true;
        }
    };
    rows.len() >= max as usize
}

/// Admission critical section: the cap check and the ledger insert must be
/// atomic per node. The device's own early admission is honored first so a
/// full cap cannot evict devices that were already served.
async fn cap_decision(state: &ConsoleState, version: &str, did: &str, max: u32) -> bool {
    if device_already_admitted(state, version, did).await {
        return true;
    }
    if max == 0 {
        return false;
    }
    let _guard = ROLLOUT_ADMISSION_LOCK.lock().await;
    if device_cap_reached(state, version, max).await {
        return false;
    }
    write_rollout_row(state, version, did, rollout_verdict::ADMITTED).await;
    true
}

/// Append one scalar ledger row (`instance_id` = did, `num1` = verdict).
/// Append-only: nothing is ever updated or read back through JSON.
async fn write_rollout_row(state: &ConsoleState, version: &str, did: &str, code: i64) {
    let Some(kind) = rollout_kind(version) else { return };
    let model = SnapshotActiveModel {
        id: sea_orm::NotSet,
        kind: Set(kind),
        created_at: Set(chrono::Utc::now()),
        num1: Set(code),
        num2: Set(0),
        num3: Set(0),
        num4: Set(0.0),
        data: Set(None),
        instance_id: Set(Some(did.to_string())),
    };
    // Append-only ledger row: write without the post-insert read-back (see
    // `runtime_snapshot::append_row`).
    if let Err(e) = crate::models::runtime_snapshot::append_row(state.db(), model).await {
        tracing::warn!(error = %e, "failed to append rollout ledger row");
    }
}

/// Highest published ungated release strictly below the candidate. The
/// slice is the already env-filtered, version-descending candidates after
/// the current index.
fn baseline_below<'a>(lower: &[&'a ReleaseDoc], candidate: &ReleaseDoc) -> Option<String> {
    lower
        .iter()
        .filter(|d| effective_mode(d).is_none())
        .filter(|d| version_cmp(&d.version, &candidate.version) == std::cmp::Ordering::Less)
        .max_by(|a, b| version_cmp(&a.version, &b.version))
        .map(|d| d.version.clone())
}

/// The build a doc actually ships: a rollback package carries version X but
/// is really build Y (`equivalent_to`), so chained rollbacks inherit the
/// true build and never re-download clients that already run it.
fn effective_build(doc: &ReleaseDoc) -> &str {
    doc.equivalent_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(doc.version.as_str())
}

/// Rollback baseline for a target: per environment scope the target is
/// visible in, the highest published ungated release strictly below it.
/// `Err` = scopes disagree (or one scope has none) and an explicit `to` is
/// required; `Ok(None)` = no baseline anywhere.
fn pick_rollback_baseline<'a>(
    docs: &'a [ReleaseDoc],
    target: &ReleaseDoc,
) -> Result<Option<&'a ReleaseDoc>, String> {
    let scopes: Vec<Option<&str>> = if target.environments.is_empty() {
        vec![None]
    } else {
        target.environments.iter().map(|e| Some(e.as_str())).collect()
    };
    let mut chosen: Option<&'a ReleaseDoc> = None;
    let mut chosen_version: Option<&str> = None;
    for scope in scopes {
        let best = docs
            .iter()
            .filter(|d| d.published && !d.version.trim().is_empty())
            .filter(|d| effective_mode(d).is_none())
            .filter(|d| version_cmp(&d.version, &target.version) == std::cmp::Ordering::Less)
            .filter(|d| match scope {
                None => true,
                Some(scope) => {
                    d.environments.is_empty()
                        || d.environments.iter().any(|e| e.eq_ignore_ascii_case(scope))
                }
            })
            .max_by(|a, b| version_cmp(&a.version, &b.version));
        match best {
            None => {
                return Err(format!(
                    "no ungated baseline visible to environment `{}` — pass `to` explicitly",
                    scope.unwrap_or("(all)")
                ));
            }
            Some(b) => match chosen_version {
                None => {
                    chosen_version = Some(b.version.as_str());
                    chosen = Some(b);
                }
                Some(v) if v == b.version.as_str() => {}
                Some(v) => {
                    return Err(format!(
                        "per-environment baselines disagree (`{v}` vs `{}`) — pass `to` explicitly",
                        b.version
                    ));
                }
            },
        }
    }
    Ok(chosen)
}

/// Precomputed one-click rollback plan for the releases page (no extra
/// roundtrip before the confirm dialog). `Ok(None)` = nothing to roll back.
fn rollback_plan(docs: &[ReleaseDoc], target: &ReleaseDoc) -> Result<Option<serde_json::Value>, String> {
    if !target.published {
        return Ok(None);
    }
    let baseline = pick_rollback_baseline(docs, target)?;
    let Some(baseline) = baseline else { return Ok(None) };
    let baseline_build = effective_build(baseline).to_string();
    let existing = docs.iter().find(|d| {
        d.published
            && version_cmp(&d.version, &target.version) == std::cmp::Ordering::Greater
            && effective_build(d) == baseline_build.as_str()
    });
    if let Some(existing) = existing {
        return Ok(Some(json!({
            "to": baseline_build,
            "new_version": existing.version,
            "existing": true,
        })));
    }
    let taken: std::collections::HashSet<&str> = docs.iter().map(|d| d.version.as_str()).collect();
    Ok(Some(json!({
        "to": baseline.version,
        "new_version": bump_version(&target.version, &taken),
        "existing": false,
    })))
}

/// Next package version after `version`: increment the last numeric
/// component until no existing doc carries it.
fn bump_version(version: &str, taken: &std::collections::HashSet<&str>) -> String {
    let mut components = version_components(version);
    if components.is_empty() {
        components.push(0);
    }
    loop {
        let last = components.len() - 1;
        components[last] += 1;
        let candidate = components
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(".");
        if !taken.contains(candidate.as_str()) {
            return candidate;
        }
    }
}

/// Device allowlist normalization: trim, drop empties, dedupe (first-seen
/// order), bounded entries and ids.
fn normalize_devices(raw: Vec<String>) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for value in raw {
        let value = value.trim().to_string();
        if value.is_empty() {
            continue;
        }
        if value.len() > 64 {
            let preview: String = value.chars().take(16).collect();
            return Err(format!("device id `{preview}…` exceeds 64 chars"));
        }
        if !out.contains(&value) {
            out.push(value);
        }
        if out.len() > 1000 {
            return Err("device allowlist exceeds 1000 entries".to_string());
        }
    }
    Ok(out)
}

/// Write-path validation for a rollout block: mode vocabulary, at least one
/// admission criterion for canary, and a version short enough for the
/// ledger `kind` column. Returns the normalized policy (devices trimmed,
/// deduped, bounded) for the caller to store.
fn validate_rollout(version: &str, rollout: &Rollout) -> Result<Rollout, String> {
    if !ROLLOUT_MODES.contains(&rollout.mode.as_str()) {
        return Err(format!(
            "unknown rollout mode `{}` (allowed: {})",
            rollout.mode,
            ROLLOUT_MODES.join(", ")
        ));
    }
    let devices = normalize_devices(rollout.devices.clone())?;
    if rollout.mode == "canary" && devices.is_empty() && rollout.max_devices.is_none() {
        return Err("a canary rollout needs a device allowlist or a max_devices cap".to_string());
    }
    if rollout.mode == "canary" && rollout_kind(version).is_none() {
        return Err(format!(
            "version `{version}` is too long for rollout tracking (max 24 chars)"
        ));
    }
    Ok(Rollout {
        mode: rollout.mode.clone(),
        devices,
        max_devices: rollout.max_devices,
        since: rollout.since.clone(),
    })
}


/// Lowercase + trim a single environment value; `Err` when it is not in
/// [`RELEASE_ENVIRONMENTS`] (typo protection — an out-of-vocabulary tag
/// would otherwise be permanently invisible to every client).
fn normalize_environment(raw: &str) -> Result<String, String> {
    let v = raw.trim().to_ascii_lowercase();
    if RELEASE_ENVIRONMENTS.contains(&v.as_str()) {
        Ok(v)
    } else {
        Err(raw.trim().to_string())
    }
}

/// Normalize + dedupe environment values, preserving first-seen order.
/// Returns the first offending value on failure.
fn normalize_environments(raw: Vec<String>) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for v in raw {
        let v = normalize_environment(&v)?;
        if !out.contains(&v) {
            out.push(v);
        }
    }
    Ok(out)
}

/// UpdateMeta-compatible JSON (field names match restsend-pc `update::UpdateMeta`).
async fn build_update_meta(
    state: &Arc<ConsoleState>,
    doc: &ReleaseDoc,
    headers: &HeaderMap,
) -> Result<serde_json::Value, String> {
    let url = download_url_for(state, doc, headers).await?;
    Ok(json!({
        "version": doc.version,
        "url": url,
        "sha256": doc.sha256,
        "notes": doc.release_notes,
        "build_time": doc.build_time,
        "git_commit": doc.git_commit,
        "force": doc.force.unwrap_or(false),
        "min_supported": doc.min_supported,
        "window": doc.window,
        "rate_limit_kbps": doc.rate_limit_kbps,
        "force_rate_limit_kbps": doc.force_rate_limit_kbps,
        "max_attempts": doc.max_attempts,
        "deadline": doc.deadline,
        "equivalent_to": doc.equivalent_to,
        "size_bytes": (doc.file_size > 0).then_some(doc.file_size),
    }))
}

/// Absolute download URL for a release: presigned/external URL for S3 and
/// external artifacts, `{proto}://{host}{api_prefix}/release/{v}/download`
/// for local files.
async fn download_url_for(
    state: &Arc<ConsoleState>,
    doc: &ReleaseDoc,
    headers: &HeaderMap,
) -> Result<String, String> {
    let raw = doc.storage_path.trim();
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Ok(raw.to_string());
    }
    if raw.starts_with("s3://") {
        let storage = release_storage_for(state, raw).await?;
        return presign_artifact(&storage, raw, state)
            .await
            .map(|opt| opt.unwrap_or_else(|| local_download_url(state, &doc.version, headers)));
    }
    Ok(local_download_url(state, &doc.version, headers))
}

fn local_download_url(state: &ConsoleState, version: &str, headers: &HeaderMap) -> String {
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    format!(
        "{}://{}{}/release/{}/download",
        proto,
        host,
        state.api_prefix(),
        version
    )
}

/// Presign an `s3://…` path; `Ok(None)` when the bucket is anonymous/public
/// and an endpoint is configured (fall back to the plain path-style URL).
async fn presign_artifact(
    storage: &Storage,
    storage_path: &str,
    state: &Arc<ConsoleState>,
) -> Result<Option<String>, String> {
    let Some(key) = artifact_object_key(storage, storage_path) else {
        return Err("artifact does not belong to the configured bucket".into());
    };
    let expiry =
        std::time::Duration::from_secs(release_config(state).effective_signed_url_expiry_secs());
    if storage.supports_presign() {
        return storage
            .presign_read_url(&key, expiry)
            .await
            .map(Some)
            .map_err(|e| format!("failed to presign artifact: {e}"));
    }
    // Anonymous bucket: build the plain path-style URL when an endpoint is
    // configured; otherwise we cannot produce a fetchable URL.
    if let Ok(ArtifactStorage::S3 {
        bucket,
        endpoint: Some(endpoint),
        prefix,
        ..
    }) = storage_for_path(state, storage_path).await
    {
        let bucket = bucket.trim_matches('/');
        let base = endpoint.trim_end_matches('/');
        if !bucket.is_empty() && !base.is_empty() {
            let prefix = prefix.unwrap_or_default();
            let prefix = prefix.trim_end_matches('/');
            let key = if prefix.is_empty() {
                key
            } else {
                format!("{prefix}/{key}")
            };
            return Ok(Some(format!("{base}/{bucket}/{key}")));
        }
    }
    Ok(None)
}

/// Serve the artifact bytes / redirect for a single release.
async fn serve_artifact(state: &Arc<ConsoleState>, doc: &ReleaseDoc) -> Result<Response, String> {
    let raw = doc.storage_path.trim();
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Ok((StatusCode::FOUND, [(header::LOCATION, raw.to_string())]).into_response());
    }
    let storage = release_storage_for(state, raw).await?;
    if raw.starts_with("s3://") {
        return match presign_artifact(&storage, raw, state).await? {
            Some(url) => Ok((StatusCode::FOUND, [(header::LOCATION, url)]).into_response()),
            None => Err("artifact bucket is not presignable and has no public endpoint".into()),
        };
    }
    // Local artifact: stream from disk when possible.
    if let Some(path) = storage.local_path(raw) {
        let file = tokio::fs::File::open(&path)
            .await
            .map_err(|e| format!("artifact missing: {e}"))?;
        let meta = file
            .metadata()
            .await
            .map_err(|e| format!("artifact metadata unavailable: {e}"))?;
        let stream = tokio_util::io::ReaderStream::with_capacity(file, 64 * 1024);
        let body = Body::from_stream(stream);
        let mut resp = Response::new(body);
        *resp.status_mut() = StatusCode::OK;
        resp.headers_mut().insert(
            header::CONTENT_LENGTH,
            header::HeaderValue::from(meta.len()),
        );
        resp.headers_mut().insert(
            header::CONTENT_DISPOSITION,
            header::HeaderValue::from_str(&format!(
                "attachment; filename=\"{}\"",
                doc.file_name.replace('"', "")
            ))
            .map_err(|_| "invalid file name".to_string())?,
        );
        return Ok(resp);
    }
    // Non-local backend without presign: read through the store.
    let bytes = storage
        .read(raw)
        .await
        .map_err(|e| format!("failed to read artifact: {e}"))?;
    Ok((
        StatusCode::OK,
        [(
            header::CONTENT_DISPOSITION,
            format!(
                "attachment; filename=\"{}\"",
                doc.file_name.replace('"', "")
            ),
        )],
        bytes.to_vec(),
    )
        .into_response())
}

/// Storage backend for a stored artifact path (`s3://…` → S3 bucket, else
/// the local directory).
async fn release_storage_for(state: &Arc<ConsoleState>, storage_path: &str) -> Result<Storage, String> {
    let cfg = storage_for_path(state, storage_path).await?;
    Storage::new(&cfg).map_err(|e| format!("storage unavailable: {e}"))
}

// ── Small helpers ───────────────────────────────────────────────────────

fn trim_non_empty(v: String) -> Option<String> {
    let v = v.trim().to_string();
    (!v.is_empty()).then_some(v)
}

fn parse_u32(v: String) -> Option<u32> {
    v.trim().parse().ok()
}

/// Validate the optional daily download window `HH:MM-HH:MM`. Cross-midnight
/// ranges (`22:00-07:00`) are fine; the value is passed through to update
/// clients verbatim, so reject typos early instead of letting the client
/// fail to parse it later.
fn validate_window(raw: &str) -> Result<(), String> {
    let bad = || format!("invalid window `{raw}` (expected HH:MM-HH:MM)");
    let (start, end) = raw.split_once('-').ok_or_else(bad)?;
    let parse_hhmm = |s: &str| -> Result<(), String> {
        let (h, m) = s.split_once(':').ok_or_else(bad)?;
        let digits =
            |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
        if !digits(h) || !digits(m) {
            return Err(bad());
        }
        if h.parse::<u32>().unwrap() > 23 || m.parse::<u32>().unwrap() > 59 {
            return Err(format!(
                "window time `{s}` out of range (00:00-23:59)"
            ));
        }
        Ok(())
    };
    parse_hhmm(start.trim())?;
    parse_hhmm(end.trim())?;
    Ok(())
}

/// Keep versions filesystem-safe: letters, digits, `.`, `-`, `_`, `+`.
/// Consecutive dots collapse to one so the version can never introduce a
/// `..` traversal segment into the artifact key.
fn sanitize_version(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '+') {
            out.push(ch);
        } else if ch == '.' {
            if !out.ends_with('.') {
                out.push('.');
            }
        } else {
            out.push('-');
        }
    }
    out
}

/// Basename + keep a conservative character set for uploaded file names
/// (path traversal segments are dropped entirely).
fn sanitize_file_name(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .find(|s| !s.trim().is_empty())
        .unwrap_or_default()
        .trim();
    let mut out = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '+' | '@' | '(' | ')') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

/// Seed `since` when a rollout (re)enters canary. A fresh gate (no block or
/// `full`) starts a new campaign; canary→canary policy edits and
/// pause→resume keep the original clock.
fn seed_rollout_since(prev: Option<&Rollout>, rollout: &mut Rollout) {
    let campaign = matches!(
        prev,
        Some(p) if (p.mode == "canary" || p.mode == "paused") && p.since.is_some()
    );
    if campaign && rollout.since.is_none() {
        // Ongoing campaign: policy edits and pause/resume keep the clock.
        rollout.since = prev.and_then(|p| p.since.clone());
    } else if rollout.mode == "canary" && rollout.since.is_none() {
        rollout.since = Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    }
}

/// Humanized "how long has this been in canary" for the request locale.
/// `None` (or a future timestamp) renders nothing.
fn humanize_canary_duration(locale: &str, since: Option<&String>) -> Option<String> {
    let since = since.as_deref()?;
    let started = chrono::DateTime::parse_from_rfc3339(since).ok()?;
    let secs = (chrono::Utc::now() - started.with_timezone(&chrono::Utc)).num_seconds();
    if secs < 60 {
        return None;
    }
    let zh = locale.starts_with("zh");
    let text = if secs >= 86_400 {
        format!("{}{}", secs / 86_400, if zh { " 天" } else { "d" })
    } else if secs >= 3_600 {
        format!("{}{}", secs / 3_600, if zh { " 小时" } else { "h" })
    } else {
        format!("{}{}", secs / 60, if zh { " 分钟" } else { "min" })
    };
    Some(if zh { format!("已灰度 {text}") } else { format!("in canary {text}") })
}

/// Devices that actually hold the canary: distinct dids across the
/// allowlisted / admitted / track verdicts (a device counted once even when
/// it appears in several buckets). Fallback devices are excluded — they were
/// refused. Scalar columns only (kind prefix + group by num1).
async fn rollout_served_devices(state: &ConsoleState, version: &str) -> u64 {
    use sea_orm::sea_query::{Expr, ExprTrait};
    let Some(kind) = rollout_kind(version) else { return 0 };
    #[derive(Debug, sea_orm::FromQueryResult)]
    struct Served {
        devices: i64,
    }
    let rows: Vec<Served> = SnapshotEntity::find()
        .select_only()
        .column_as(Expr::col(SnapshotColumn::InstanceId).count_distinct(), "devices")
        .filter(SnapshotColumn::Kind.eq(kind))
        .filter(SnapshotColumn::Num1.is_in([
            rollout_verdict::ALLOWLISTED,
            rollout_verdict::ADMITTED,
            rollout_verdict::TRACK,
        ]))
        .into_model::<Served>()
        .all(state.db())
        .await
        .unwrap_or_default();
    rows.first().map(|r| Ord::max(r.devices, 0) as u64).unwrap_or(0)
}

/// Numeric version ordering compatible with restsend-pc's `version_is_newer`:
/// split into numeric components (`0.1.9` < `0.1.10` < `0.2.0`), ignoring a
/// leading `v`. Versions whose numeric components match compare Equal.
pub fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (va, vb) = (version_components(a), version_components(b));
    let len = va.len().max(vb.len());
    for i in 0..len {
        let x = va.get(i).copied().unwrap_or(0);
        let y = vb.get(i).copied().unwrap_or(0);
        match x.cmp(&y) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    Ordering::Equal
}

/// Numeric components of a version, ignoring a leading `v` and any
/// non-digit runs (mirrors restsend-pc `version_is_newer` parsing).
fn version_components(ver: &str) -> Vec<u64> {
    ver.trim()
        .trim_start_matches(['v', 'V'])
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<u64>().ok())
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::{ApiTokenConfig, Config, ConsoleConfig};
    use tower::ServiceExt;

    const TEST_TOKEN: &str = "release-test-token";

    // ── pure-function tests ─────────────────────────────────────────────

    #[test]
    fn toml_roundtrip_preserves_fields() {
        let doc = ReleaseDoc {
            version: "0.1.13".into(),
            file_name: "restsend-pc.zip".into(),
            storage_path: "s3://bucket/releases/0.1.13/restsend-pc.zip".into(),
            file_size: 1234,
            sha256: "ab12".into(),
            release_notes: Some("fixes".into()),
            published: true,
            build_time: Some("2026-10-19".into()),
            force: Some(false),
            min_supported: Some("0.1.0".into()),
            window: Some("12:10-13:20".into()),
            rate_limit_kbps: Some(2048),
            equivalent_to: Some("0.1.12".into()),
            ..Default::default()
        };
        let file = ReleaseFile {
            releases: vec![doc],
        };
        let toml_s = toml::to_string_pretty(&file).unwrap();
        assert!(toml_s.contains("[[releases]]"));
        let parsed: ReleaseFile = toml::from_str(&toml_s).unwrap();
        assert_eq!(parsed.releases.len(), 1);
        let back = &parsed.releases[0];
        assert_eq!(back.version, "0.1.13");
        assert_eq!(
            back.storage_path,
            "s3://bucket/releases/0.1.13/restsend-pc.zip"
        );
        assert_eq!(back.sha256, "ab12");
        assert!(back.published);
        assert_eq!(back.window.as_deref(), Some("12:10-13:20"));
        assert_eq!(back.rate_limit_kbps, Some(2048));
        assert_eq!(back.equivalent_to.as_deref(), Some("0.1.12"));
    }

    #[test]
    fn version_cmp_orders_semver() {
        use std::cmp::Ordering::*;
        assert_eq!(version_cmp("0.1.9", "0.1.10"), Less);
        assert_eq!(version_cmp("0.1.10", "0.2.0"), Less);
        assert_eq!(version_cmp("v1.0.0", "1.0.0"), Equal);
        assert_eq!(version_cmp("1.0", "1.0.0"), Equal);
        assert_eq!(version_cmp("2.0.0", "10.0.0"), Less);
    }

    #[test]
    fn window_validation_accepts_daily_and_cross_midnight() {
        assert!(validate_window("00:00-23:59").is_ok());
        // Cross-midnight is the common case for overnight pushes.
        assert!(validate_window("22:00-07:00").is_ok());
        assert!(validate_window("22:00 - 07:00").is_ok());
        assert!(validate_window("9:5-7:0").is_ok());
        assert!(validate_window("24:00-07:00").is_err());
        assert!(validate_window("22:60-07:00").is_err());
        assert!(validate_window("22:00").is_err());
        assert!(validate_window("22:00-").is_err());
        assert!(validate_window("ab-cd").is_err());
        assert!(validate_window("2a:00-07:00").is_err());
        assert!(validate_window("").is_err());
    }

    #[test]
    fn pick_latest_published_ignores_drafts() {
        let docs = vec![
            ReleaseDoc {
                version: "0.1.9".into(),
                published: true,
                ..Default::default()
            },
            ReleaseDoc {
                version: "0.9.0".into(),
                published: false,
                ..Default::default()
            },
            ReleaseDoc {
                version: "0.1.13".into(),
                published: true,
                ..Default::default()
            },
        ];
        assert_eq!(
            rollout_candidates(&docs, None).first().map(|d| d.version.as_str()),
            Some("0.1.13")
        );
        let drafts: Vec<ReleaseDoc> = docs.iter().filter(|d| !d.published).cloned().collect();
        assert!(rollout_candidates(&drafts, None).is_empty());
    }

    fn doc_env(version: &str, published: bool, envs: &[&str]) -> ReleaseDoc {
        ReleaseDoc {
            version: version.into(),
            published,
            environments: envs.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn newest_for_env(docs: &[ReleaseDoc], env: Option<&str>) -> Option<String> {
        rollout_candidates(docs, env).first().map(|d| d.version.clone())
    }

    #[test]
    fn pick_latest_for_env_matches_tags_and_untagged_docs() {
        let docs = vec![
            doc_env("0.1.10", true, &["stable"]),
            doc_env("0.1.11", true, &["testing"]),
            doc_env("0.1.12", true, &["preview"]),
            doc_env("0.1.13", false, &["testing"]), // draft: always invisible
        ];
        // Each env resolves to its own newest tagged release.
        assert_eq!(newest_for_env(&docs, Some("stable")).as_deref(), Some("0.1.10"));
        assert_eq!(newest_for_env(&docs, Some("testing")).as_deref(), Some("0.1.11"));
        assert_eq!(newest_for_env(&docs, Some("preview")).as_deref(), Some("0.1.12"));
        // Legacy clients (no env param) keep the unfiltered behaviour.
        assert_eq!(newest_for_env(&docs, None).as_deref(), Some("0.1.12"));
        // Empty-string env is treated like a missing param.
        assert_eq!(newest_for_env(&docs, Some("")).as_deref(), Some("0.1.12"));

        // Untagged docs are visible to every env: a newer untagged release
        // beats an older tagged one for the other channel.
        let mixed = vec![
            doc_env("0.2.0", true, &["stable"]),
            doc_env("0.1.9", true, &[]),
        ];
        assert_eq!(newest_for_env(&mixed, Some("stable")).as_deref(), Some("0.2.0"));
        assert_eq!(newest_for_env(&mixed, Some("testing")).as_deref(), Some("0.1.9"));
    }

    #[test]
    fn pick_latest_for_env_returns_none_when_no_doc_carries_env() {
        // Every doc pinned to stable only: a testing client gets nothing
        // (handler answers 404 and the client stays silent).
        let docs = vec![doc_env("0.1.10", true, &["stable"]), doc_env("0.1.11", true, &["stable"])];
        assert!(newest_for_env(&docs, Some("testing")).is_none());
        assert!(newest_for_env(&docs, Some("stable")).is_some());
    }

    #[test]
    fn environments_normalize_and_validate_closed_vocabulary() {
        assert_eq!(
            normalize_environments(vec![
                " Stable ".into(),
                "TESTING".into(),
                "stable".into()
            ])
            .unwrap(),
            vec!["stable".to_string(), "testing".to_string()]
        );
        assert!(normalize_environments(vec![]).unwrap().is_empty());
        assert_eq!(
            normalize_environments(vec!["prod".into()]).unwrap_err(),
            "prod"
        );
        assert_eq!(normalize_environment(" preview ").unwrap(), "preview");
        assert!(normalize_environment("").is_err());
    }

    #[test]
    fn toml_omits_empty_environments_and_roundtrips_tags() {
        let untagged: ReleaseDoc = doc_env("0.1.10", true, &[]);
        let s = toml::to_string(&untagged).unwrap();
        assert!(!s.contains("environments"));
        let back: ReleaseDoc = toml::from_str(&s).unwrap();
        assert!(back.environments.is_empty());

        let tagged = doc_env("0.1.11", true, &["testing", "preview"]);
        let s = toml::to_string(&tagged).unwrap();
        let back: ReleaseDoc = toml::from_str(&s).unwrap();
        assert_eq!(back.environments, vec!["testing", "preview"]);
    }

    #[test]
    fn sanitize_rejects_traversal_and_weird_chars() {
        // Traversal input collapses to a harmless single-dot path.
        assert_eq!(sanitize_version("../../etc"), ".-.-etc");
        assert_eq!(sanitize_version("v0.1..13"), "0.1.13");
        assert_eq!(sanitize_version("  0.1.13 "), "0.1.13");
        // File names reduce to their basename with a safe charset.
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("a b\\c.zip"), "c.zip");
        assert_eq!(sanitize_file_name("app-0.1.13.zip"), "app-0.1.13.zip");
    }

    #[test]
    fn artifact_path_roundtrip_between_storage_kinds() {
        let s3_cfg = ArtifactStorage::S3 {
            vendor: crate::storage::S3Vendor::Minio,
            bucket: "rels".into(),
            region: "us-east-1".into(),
            access_key: Some("ak".into()),
            secret_key: Some("sk".into()),
            endpoint: Some("http://127.0.0.1:9000".into()),
            prefix: None,
        };
        let path = artifact_storage_path(&s3_cfg, "0.1.13/app.zip");
        assert_eq!(path, "s3://rels/0.1.13/app.zip");
        let storage = Storage::new(&s3_cfg).unwrap();
        assert_eq!(
            artifact_object_key(&storage, &path).as_deref(),
            Some("0.1.13/app.zip")
        );
        assert!(artifact_object_key(&storage, "s3://other/0.1.13/app.zip").is_none());

        let local_cfg = ArtifactStorage::Local {
            path: "storage/releases".into(),
        };
        assert_eq!(
            artifact_storage_path(&local_cfg, "0.1.13/app.zip"),
            "0.1.13/app.zip"
        );
        let storage = Storage::new(&local_cfg).unwrap();
        assert_eq!(
            artifact_object_key(&storage, "0.1.13/app.zip").as_deref(),
            Some("0.1.13/app.zip")
        );
    }

    // ── handler / client-contract tests ─────────────────────────────────

    pub(crate) async fn setup_release_stack(
    ) -> (Arc<ConsoleState>, tempfile::TempDir, crate::app::AppState) {
        setup_release_stack_with_storage(None).await
    }

    async fn setup_release_stack_with_storage(
        storage: Option<ArtifactStorage>,
    ) -> (Arc<ConsoleState>, tempfile::TempDir, crate::app::AppState) {
        let tmp = tempfile::tempdir().unwrap();
        let mut console_cfg = ConsoleConfig::default();
        console_cfg.api_tokens = vec![ApiTokenConfig {
            token: TEST_TOKEN.into(),
            scopes: vec![],
        }];
        let config = Config {
            database_url: "sqlite::memory:".into(),
            // Keep the release manifest in this app's own in-memory DB
            // (`config_entry`) so tests never share the on-disk config dir.
            proxy: crate::config::ProxyConfig {
                generated_db: true,
                ..Default::default()
            },
            console: Some(console_cfg),
            release: Some(ReleaseConfig {
                storage: Some(storage.unwrap_or_else(|| ArtifactStorage::Local {
                    path: tmp.path().to_string_lossy().to_string(),
                })),
                signed_url_expiry_secs: None,
                telemetry_dir: None,
            }),
            ..Default::default()
        };
        let app = crate::app::AppStateBuilder::new()
            .with_config(config)
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let state = crate::console::handlers::test_helpers::setup_state().await;
        state.set_app_state(Some(Arc::downgrade(&app)));
        (state, tmp, app)
    }

    fn doc(version: &str, published: bool) -> ReleaseDoc {
        ReleaseDoc {
            version: version.into(),
            published,
            ..Default::default()
        }
    }

    async fn seed(state: &Arc<ConsoleState>, docs: Vec<ReleaseDoc>) {
        let store = config_store(state);
        save_docs(&store, &docs).await.unwrap();
    }

    async fn get(state: &Arc<ConsoleState>, uri: &str) -> Response {
        crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .into_response()
    }

    async fn json_body(resp: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    pub(crate) fn multipart_body(
        boundary: &str,
        fields: &[(&str, &str)],
        file: Option<(&str, &str, &[u8])>,
    ) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, value) in fields {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                    .as_bytes(),
            );
        }
        if let Some((name, filename, data)) = file {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(data);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        body
    }

    /// restsend-pc update.rs contract: GET /api/release (no auth) must return
    /// a bare UpdateMeta — `version` / `url` / `sha256` present, no envelope —
    /// for the highest *published* version only.
    #[tokio::test]
    async fn check_update_returns_bare_update_meta_for_latest_published() {
        let (state, _tmp, _app) = setup_release_stack().await;

        // Nothing published yet → 404 (client treats as "not configured").
        let resp = get(&state, "/api/release").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        seed(
            &state,
            vec![
                doc("0.1.9", true),
                doc("0.2.0", false), // draft must be invisible
                ReleaseDoc {
                    version: "0.1.13".into(),
                    published: true,
                    file_name: "app.zip".into(),
                    storage_path: "0.1.13/app.zip".into(),
                    sha256: "cafe".into(),
                    file_size: 42,
                    release_notes: Some("bugfix release".into()),
                    min_supported: Some("0.1.0".into()),
                    // Quick-rollback marker (restsend-pc `UpdateMeta.equivalent_to`).
                    equivalent_to: Some("0.1.12".into()),
                    ..Default::default()
                },
            ],
        )
        .await;

        let resp = get(
            &state,
            "/api/release?version=0.1.9&build_time=x&git_commit=y",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let meta = json_body(resp).await;
        // Bare UpdateMeta: no {status, data} envelope the client can't read.
        assert!(meta.get("status").is_none());
        assert_eq!(meta["version"], "0.1.13");
        assert_eq!(meta["sha256"], "cafe");
        assert_eq!(meta["size_bytes"], 42);
        assert_eq!(meta["notes"], "bugfix release");
        assert_eq!(meta["min_supported"], "0.1.0");
        assert_eq!(meta["equivalent_to"], "0.1.12");
        assert_eq!(meta["force"], false);
        let url = meta["url"].as_str().unwrap();
        assert!(
            url.ends_with("/api/release/0.1.13/download") && url.starts_with("http"),
            "url must be an absolute download link, got {url}"
        );

        // Client's version_is_newer("0.1.13", "0.1.9") must see an update —
        // mirror the comparison server-side to pin ordering.
        assert_eq!(version_cmp("0.1.13", "0.1.9"), std::cmp::Ordering::Greater);

        // list: published only.
        let resp = get(&state, "/api/release/list").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let list = json_body(resp).await;
        let versions: Vec<&str> = list["releases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["version"].as_str().unwrap())
            .collect();
        assert_eq!(versions, vec!["0.1.13", "0.1.9"]);
    }

    /// Environment routing end-to-end: multipart upload with `environments`
    /// checkbox fields (repeated + mixed case), `?env=` routing on the public
    /// check endpoint, unknown tag rejected, PUT retag.
    #[tokio::test]
    async fn env_tagged_release_routes_by_env_query() {
        let (state, _tmp, _app) = setup_release_stack().await;

        // Legacy untagged release: visible to every environment.
        seed(&state, vec![doc("0.1.13", true)]).await;

        // Upload a testing+stable tagged release via checkbox fields.
        let boundary = "relboundary42";
        let body = multipart_body(
            boundary,
            &[
                ("version", "0.2.0"),
                ("published", "true"),
                ("environments", "testing"),
                ("environments", " Stable "),
            ],
            Some(("file", "beta.zip", b"beta payload".as_slice())),
        );
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/release")
                    .header(
                        "content-type",
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "tagged upload must succeed");

        let docs = load_docs(&config_store(&state)).await.unwrap();
        assert_eq!(
            docs.iter().find(|d| d.version == "0.2.0").unwrap().environments,
            vec!["testing", "stable"],
            "tags must be normalized (lowercase, deduped)"
        );

        // env clients resolve their newest eligible release; untagged docs
        // stay visible everywhere.
        for (env, expected) in [
            ("testing", "0.2.0"),
            ("stable", "0.2.0"),
            ("preview", "0.1.13"), // falls back to the untagged release
        ] {
            let resp = get(&state, &format!("/api/release?env={env}&version=0.1.0")).await;
            assert_eq!(resp.status(), StatusCode::OK, "env={env}");
            assert_eq!(
                json_body(resp).await["version"], expected,
                "env={env}"
            );
        }

        // Unknown tag on upload → 400 and the manifest is untouched.
        let body = multipart_body(
            "relboundary42",
            &[
                ("version", "0.2.1"),
                ("published", "true"),
                ("environments", "prod"),
            ],
            Some(("file", "bad.zip", b"bad".as_slice())),
        );
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/release")
                    .header(
                        "content-type",
                        "multipart/form-data; boundary=relboundary42",
                    )
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let docs = load_docs(&config_store(&state)).await.unwrap();
        assert_eq!(docs.len(), 2, "rejected upload must not add an entry");

        // PUT retag: narrow 0.2.0 to testing only.
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/release/0.2.0")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from("{\"environments\":[\"testing\"]}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let docs = load_docs(&config_store(&state)).await.unwrap();
        assert_eq!(
            docs.iter().find(|d| d.version == "0.2.0").unwrap().environments,
            vec!["testing"]
        );
        // stable now falls back to the untagged release; PUT with an unknown
        // tag is rejected.
        let resp = get(&state, "/api/release?env=stable").await;
        assert_eq!(json_body(resp).await["version"], "0.1.13");
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/release/0.2.0")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from("{\"environments\":[\"nightly\"]}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// Quick-rollback contract (restsend-pc `UpdateMeta.equivalent_to`):
    /// upload with the multipart field, served verbatim on the public check
    /// endpoint, PATCH re-points it, and an empty string clears it.
    #[tokio::test]
    async fn equivalent_to_marker_upload_served_and_patchable() {
        let (state, _tmp, _app) = setup_release_stack().await;

        // Upload a "0.2.0" package that is really the 0.1.13 build
        // republished (bad build pulled, old one re-tagged higher).
        let body = multipart_body(
            "relboundary42",
            &[("version", "0.2.0"), ("equivalent_to", " 0.1.13 ")],
            Some(("file", "rollback.zip", b"rollback payload".as_slice())),
        );
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/release")
                    .header(
                        "content-type",
                        "multipart/form-data; boundary=relboundary42",
                    )
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let docs = load_docs(&config_store(&state)).await.unwrap();
        assert_eq!(
            docs.iter()
                .find(|d| d.version == "0.2.0")
                .unwrap()
                .equivalent_to
                .as_deref(),
            Some("0.1.13"),
            "surrounding whitespace must be trimmed"
        );

        // Public check endpoint serves the marker verbatim.
        let resp = get(&state, "/api/release").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["equivalent_to"], "0.1.13");

        // PATCH re-points the marker…
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/release/0.2.0")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(r#"{"equivalent_to":"0.1.12"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // …and an empty string clears it (clients resume the normal
        // upgrade flow instead of matching a stale version).
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/release/0.2.0")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(r#"{"equivalent_to":""}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let docs = load_docs(&config_store(&state)).await.unwrap();
        assert_eq!(
            docs.iter().find(|d| d.version == "0.2.0").unwrap().equivalent_to,
            None,
            "empty string must clear the marker"
        );
        let resp = get(&state, "/api/release").await;
        assert!(json_body(resp).await["equivalent_to"].is_null());
    }

    /// Console page renders with environment checkboxes (stable pre-checked),
    /// per-release env badges and the "all environments" fallback badge.
    #[tokio::test]
    async fn releases_page_renders_environment_checkboxes_and_badges() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(
            &state,
            vec![
                ReleaseDoc {
                    environments: vec!["testing".into()],
                    equivalent_to: Some("0.1.13".into()),
                    ..doc("0.2.0", true)
                },
                doc("0.1.13", true), // untagged → "all environments" badge
                ReleaseDoc {
                    storage_path: "s3://rels/0.1.12/app.zip".into(),
                    ..doc("0.1.12", true) // S3-uploaded → storage badge
                },
            ],
        )
        .await;
        let mut docs = load_docs(&config_store(&state)).await.unwrap();
        sort_by_version_desc(&mut docs);
        // Mirror the page handler: precompute the storage badge flag.
        let releases: Vec<serde_json::Value> = docs
            .iter()
            .map(|d| {
                let mut v = serde_json::to_value(d).unwrap();
                v["storage_is_s3"] = json!(d.storage_path.trim().starts_with("s3://"));
                v
            })
            .collect();

        let resp = state.render_with_locale(
            "console/releases.html",
            json!({ "nav_active": "releases", "releases": releases }),
            "zh",
        );
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let html = String::from_utf8_lossy(&bytes);
        assert!(html.contains("适用环境"), "upload form label missing");
        assert!(
            html.contains(r#"name="environments" value="testing" checked"#),
            "testing checkbox must be pre-checked"
        );
        assert!(
            !html.contains(r#"name="environments" value="stable" checked"#),
            "stable checkbox must not be pre-checked"
        );
        assert!(html.contains("更新策略"), "policy section missing");
        assert!(html.contains(r#"name="window""#), "window input missing");
        assert!(html.contains(r#"name="force""#), "force checkbox missing");
        assert!(
            html.contains(r#"name="equivalent_to""#),
            "rollback marker input missing"
        );
        assert!(html.contains("≡ 0.1.13"), "rollback badge missing");
        assert!(html.contains("不勾选 = 所有环境可见"), "hint missing");
        assert!(html.contains(">testing</span>"), "env badge missing");
        assert!(html.contains("全部"), "all-environments badge missing");
        // Storage badges: S3 vs local, derived from the recorded path.
        assert!(html.contains("存储位置"), "upload storage selector missing");
        assert!(html.contains("存储配置"), "storage settings card missing");
        assert!(html.contains(">S3</span>"), "s3 storage badge missing");
        assert!(html.contains(">本地</span>"), "local storage badge missing");
    }

    #[tokio::test]
    async fn anonymous_s3_download_uses_configured_prefix() {
        let (state, _tmp, _app) = setup_release_stack_with_storage(Some(ArtifactStorage::S3 {
            vendor: crate::storage::S3Vendor::Minio,
            bucket: "releases".into(),
            region: "us-east-1".into(),
            access_key: None,
            secret_key: None,
            endpoint: Some("http://127.0.0.1:9000".into()),
            prefix: Some("desktop".into()),
        }))
        .await;
        seed(
            &state,
            vec![ReleaseDoc {
                storage_path: "s3://releases/0.1.13/app.zip".into(),
                ..doc("0.1.13", true)
            }],
        )
        .await;
        let meta = json_body(get(&state, "/api/release").await).await;
        assert_eq!(
            meta["url"],
            "http://127.0.0.1:9000/releases/desktop/0.1.13/app.zip"
        );
        let download = get(&state, "/api/release/0.1.13/download").await;
        assert_eq!(download.status(), StatusCode::FOUND);
        assert_eq!(
            download.headers()[header::LOCATION],
            "http://127.0.0.1:9000/releases/desktop/0.1.13/app.zip"
        );
    }

    #[tokio::test]
    async fn release_mutations_require_privileged_session() {
        use sea_orm::{ActiveModelTrait, IntoActiveModel};
        let (state, tmp, _app) = setup_release_stack().await;
        seed(&state, vec![doc("0.1.13", true)]).await;
        for user in [
            crate::console::handlers::test_helpers::unprivileged_user(),
            crate::console::handlers::test_helpers::superuser(),
        ] {
            user.clone()
                .into_active_model()
                .insert(state.db())
                .await
                .unwrap();
            let session = state.generate_session_token(user.id).unwrap();
            let mut statuses = Vec::new();
            for (method, path, content_type, body) in [
                (
                    "POST",
                    "/api/release",
                    "multipart/form-data; boundary=relboundary42",
                    multipart_body(
                        "relboundary42",
                        &[("version", "0.2.0")],
                        Some(("file", "app.zip", b"unauthorized")),
                    ),
                ),
                (
                    "PUT",
                    "/api/release/0.1.13",
                    "application/json",
                    b"{\"published\":false}".to_vec(),
                ),
                (
                    "DELETE",
                    "/api/release/0.1.13",
                    "application/json",
                    Vec::new(),
                ),
                ("GET", "/api/release/storage", "application/json", Vec::new()),
                (
                    "PUT",
                    "/api/release/storage",
                    "application/json",
                    br#"{"type":"local","path":"storage/test-releases"}"#.to_vec(),
                ),
                ("DELETE", "/api/release/storage", "application/json", Vec::new()),
            ] {
                let response = crate::api::router(state.clone())
                    .oneshot(
                        axum::http::Request::builder()
                            .method(method)
                            .uri(path)
                            .header(
                                header::COOKIE,
                                format!("rustpbx_session={session}; csrf_token=test-csrf"),
                            )
                            .header("x-csrf-token", "test-csrf")
                            .header(header::CONTENT_TYPE, content_type)
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                statuses.push(response.status());
            }
            let expected = if user.is_superuser {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            };
            assert_eq!(
                statuses,
                vec![expected; 6],
                "release administration must require system permissions"
            );
            assert_eq!(tmp.path().join("0.2.0/app.zip").exists(), user.is_superuser);
            let releases = load_docs(&config_store(&state)).await.unwrap();
            assert_eq!(releases.len(), 1);
            assert!(releases[0].published);
        }
    }

    #[tokio::test]
    async fn upload_preserves_artifact_when_manifest_corrupt() {
        assert_upload_preserves_artifact_when_manifest_unreadable(true).await;
    }

    #[tokio::test]
    async fn upload_preserves_artifact_when_manifest_read_fails() {
        assert_upload_preserves_artifact_when_manifest_unreadable(false).await;
    }

    async fn assert_upload_preserves_artifact_when_manifest_unreadable(malformed_toml: bool) {
        use sea_orm::ConnectionTrait;
        let (state, tmp, _app) = setup_release_stack().await;
        create_release(
            &state,
            CreateReleaseParams {
                version: "0.1.13".into(),
                file_name: "app.zip".into(),
                data: bytes::Bytes::from_static(b"original"),
                release_notes: None,
                published: true,
                extra: ReleaseDoc::default(),
                storage: None,
            },
        )
        .await
        .unwrap();
        let store = config_store(&state);
        if malformed_toml {
            store
                .write(RELEASE_CATEGORY, RELEASE_ENTRY, "[[broken")
                .await
                .unwrap();
        } else {
            _app.db()
                .execute_unprepared(
                    "ALTER TABLE config_entries RENAME TO unavailable_config_entries",
                )
                .await
                .unwrap();
        }
        let result = create_release(
            &state,
            CreateReleaseParams {
                version: "0.1.13".into(),
                file_name: "app.zip".into(),
                data: bytes::Bytes::from_static(b"replacement"),
                release_notes: None,
                published: true,
                extra: ReleaseDoc::default(),
                storage: None,
            },
        )
        .await;
        assert!(result.is_err(), "unreadable manifest must abort upload");
        assert_eq!(
            tokio::fs::read(tmp.path().join("0.1.13/app.zip"))
                .await
                .unwrap(),
            b"original"
        );
        if malformed_toml {
            assert_eq!(
                store
                    .read(RELEASE_CATEGORY, RELEASE_ENTRY)
                    .await
                    .unwrap()
                    .unwrap(),
                "[[broken"
            );
        }
    }

    #[tokio::test]
    async fn queued_upload_and_delete_keep_artifact_consistent() {
        let (state, _tmp, _app) = setup_release_stack().await;
        create_release(
            &state,
            CreateReleaseParams {
                version: "0.1.13".into(),
                file_name: "app.zip".into(),
                data: bytes::Bytes::from_static(b"original"),
                release_notes: None,
                published: true,
                extra: ReleaseDoc::default(),
                storage: None,
            },
        )
        .await
        .unwrap();
        let guard = RELEASE_FILE_LOCK.lock().await;
        let deleting = delete_release_handler(
            State(state.clone()),
            AuthRequired(crate::console::handlers::test_helpers::superuser()),
            AxumPath("0.1.13".into()),
        );
        tokio::pin!(deleting);
        assert!(futures::poll!(&mut deleting).is_pending());
        let uploading = create_release(
            &state,
            CreateReleaseParams {
                version: "0.1.13".into(),
                file_name: "app.zip".into(),
                data: bytes::Bytes::from_static(b"replacement"),
                release_notes: None,
                published: true,
                extra: ReleaseDoc::default(),
                storage: None,
            },
        );
        tokio::pin!(uploading);
        // Keep the real manifest lock held while asynchronous artifact I/O runs.
        // An upload must not write an artifact that the queued deletion owns.
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), &mut uploading)
                .await
                .is_err()
        );
        let current = get(&state, "/api/release/0.1.13/download").await;
        let current = axum::body::to_bytes(current.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            current.as_ref(),
            b"original",
            "artifact writes must share the manifest lock"
        );
        drop(guard);
        assert_eq!(deleting.await.status(), StatusCode::OK);
        uploading.await.unwrap();
        let downloaded = get(&state, "/api/release/0.1.13/download").await;
        assert_eq!(downloaded.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(downloaded.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), b"replacement");
        let meta = json_body(get(&state, "/api/release").await).await;
        assert_eq!(meta["sha256"], "95713e9cbdd1dfcb2d4080c2537f418d43ca0da25f0d7d6631f4f7c97b89dc47");
    }

    /// Public reads pass without credentials; mutations stay behind auth.
    #[tokio::test]
    async fn public_reads_open_but_mutations_require_auth() {
        let (state, _tmp, _app) = setup_release_stack().await;

        let resp = get(&state, "/api/release/list").await;
        assert_eq!(resp.status(), StatusCode::OK, "list must be public");

        for (method, uri) in [
            ("POST", "/api/release"),
            ("DELETE", "/api/release/0.1.13"),
            ("PUT", "/api/release/0.1.13"),
        ] {
            let resp = crate::api::router(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri} must require auth"
            );
        }
    }

    /// Full client-visible flow: Bearer-token multipart upload → disk
    /// artifact + manifest entry → public check/download. Re-upload of the
    /// same version replaces the entry and cleans the previous file.
    #[tokio::test]
    async fn upload_via_bearer_then_public_download_and_replace() {
        let (state, tmp, _app) = setup_release_stack().await;

        let payload: &[u8] = b"PK\x03\x04 fake package payload for 0.1.13";
        let boundary = "relboundary42";
        let body = multipart_body(
            boundary,
            &[
                ("version", "0.1.13"),
                ("release_notes", "first"),
                ("published", "true"),
            ],
            Some(("file", "app-0.1.13.zip", payload)),
        );
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/release")
                    .header(
                        "content-type",
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "Bearer upload must succeed");
        let created = json_body(resp.into_response()).await;
        assert_eq!(created["release"]["version"], "0.1.13");
        let sha = created["release"]["sha256"].as_str().unwrap().to_string();
        assert_eq!(sha.len(), 64);

        // Artifact landed in the configured local storage root.
        let artifact = tmp.path().join("0.1.13").join("app-0.1.13.zip");
        assert!(artifact.exists(), "artifact must exist at {:?}", artifact);
        let stored = tokio::fs::read(&artifact).await.unwrap();
        assert_eq!(stored.as_slice(), payload);

        // Public download streams the exact bytes.
        let resp = get(&state, "/api/release/0.1.13/download").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let downloaded = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(&downloaded[..], payload);

        // Check endpoint reflects the upload.
        let resp = get(&state, "/api/release").await;
        let meta = json_body(resp).await;
        assert_eq!(meta["version"], "0.1.13");
        assert_eq!(meta["sha256"], sha);
        assert_eq!(meta["size_bytes"], payload.len() as u64);

        // Re-upload the same version with a new file: manifest replaced,
        // old artifact removed.
        let payload2: &[u8] = b"PK\x03\x04 replacement payload";
        let body = multipart_body(
            "relboundary42",
            &[("version", "0.1.13"), ("published", "true")],
            Some(("file", "app-fixed.zip", payload2)),
        );
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/release")
                    .header(
                        "content-type",
                        "multipart/form-data; boundary=relboundary42",
                    )
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!artifact.exists(), "previous artifact must be cleaned up");

        let store = config_store(&state);
        let docs = load_docs(&store).await.unwrap();
        assert_eq!(docs.len(), 1, "same version must replace, not duplicate");
        assert_eq!(docs[0].file_name, "app-fixed.zip");

        let resp = get(&state, "/api/release/0.1.13/download").await;
        let downloaded = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(&downloaded[..], payload2);
    }

    /// Drafts are invisible to every public endpoint; publishing via PUT
    /// makes them visible.
    #[tokio::test]
    async fn draft_hidden_until_published_via_put() {
        let (state, _tmp, _app) = setup_release_stack().await;

        let boundary = "relboundary42";
        let body = multipart_body(
            boundary,
            &[("version", "0.2.0"), ("published", "false")],
            Some(("file", "beta.zip", b"beta payload".as_slice())),
        );
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/release")
                    .header(
                        "content-type",
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        assert_eq!(
            get(&state, "/api/release").await.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(&state, "/api/release/0.2.0/download").await.status(),
            StatusCode::NOT_FOUND
        );
        let list = json_body(get(&state, "/api/release/list").await).await;
        assert_eq!(list["releases"].as_array().unwrap().len(), 0);

        // Publish it.
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/release/0.2.0")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(
                        "{\"published\":true,\"release_notes\":\"ga now\"}",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = get(&state, "/api/release").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let meta = json_body(resp).await;
        assert_eq!(meta["version"], "0.2.0");
        assert_eq!(meta["notes"], "ga now");

        // Delete removes artifact + entry.
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("DELETE")
                    .uri("/api/release/0.2.0")
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            get(&state, "/api/release").await.status(),
            StatusCode::NOT_FOUND
        );
        let docs = load_docs(&config_store(&state)).await.unwrap();
        assert!(docs.is_empty(), "manifest entry must be gone");
    }

    // ── storage settings: local + S3 on the releases page ───────────────

    /// Policy fields (force / window / min_supported / deadline) flow through
    /// upload → UpdateMeta, PUT rejects a malformed window, and PUT with an
    /// empty window clears the stored value.
    #[tokio::test]
    async fn policy_fields_flow_through_upload_and_put_validates_window() {
        let (state, _tmp, _app) = setup_release_stack().await;

        let boundary = "relpolicy1";
        let body = multipart_body(
            boundary,
            &[
                ("version", "0.3.0"),
                ("published", "true"),
                ("force", "true"),
                ("window", "22:00-07:00"),
                ("min_supported", "0.1.10"),
                ("deadline", "2026-11-01T00:00:00Z"),
            ],
            Some(("file", "app.zip", b"policy payload".as_slice())),
        );
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/release")
                    .header(
                        "content-type",
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let saved = json_body(resp.into_response()).await;
        assert_eq!(saved["release"]["force"], true);
        assert_eq!(saved["release"]["window"], "22:00-07:00");
        assert_eq!(saved["release"]["min_supported"], "0.1.10");
        assert_eq!(saved["release"]["deadline"], "2026-11-01T00:00:00Z");

        // The check endpoint passes the policy through to update clients.
        let meta = json_body(get(&state, "/api/release").await).await;
        assert_eq!(meta["force"], true);
        assert_eq!(meta["window"], "22:00-07:00");
        assert_eq!(meta["min_supported"], "0.1.10");
        assert_eq!(meta["deadline"], "2026-11-01T00:00:00Z");

        // Malformed window → 400, stored value untouched.
        let resp = authed(
            &state,
            "PUT",
            "/api/release/0.3.0",
            Body::from("{\"window\":\"25:00-07:00\"}"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let docs = load_docs(&config_store(&state)).await.unwrap();
        assert_eq!(
            docs.iter().find(|d| d.version == "0.3.0").unwrap().window,
            Some("22:00-07:00".into())
        );

        // Empty window → clears the stored value.
        let resp = authed(
            &state,
            "PUT",
            "/api/release/0.3.0",
            Body::from("{\"window\":\"\"}"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let docs = load_docs(&config_store(&state)).await.unwrap();
        assert!(
            docs.iter()
                .find(|d| d.version == "0.3.0")
                .unwrap()
                .window
                .is_none(),
            "empty window must clear the stored value"
        );
    }

    async fn authed(state: &Arc<ConsoleState>, method: &str, uri: &str, body: Body) -> Response {
        crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .header("content-type", "application/json")
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap()
            .into_response()
    }

    #[test]
    fn storage_kind_parse_is_closed_vocabulary() {
        assert_eq!(StorageKind::parse("local"), Some(StorageKind::Local));
        assert_eq!(StorageKind::parse(" S3 "), Some(StorageKind::S3));
        assert_eq!(StorageKind::parse("oss"), None);
        assert_eq!(StorageKind::parse(""), None);
    }

    #[test]
    fn release_storage_toml_roundtrip() {
        let file = ReleaseStorageFile {
            storage: Some(ArtifactStorage::S3 {
                vendor: crate::storage::S3Vendor::Minio,
                bucket: "rels".into(),
                region: "us-east-1".into(),
                access_key: Some("ak".into()),
                secret_key: Some("sk".into()),
                endpoint: Some("http://127.0.0.1:9000".into()),
                prefix: Some("pkgs".into()),
            }),
        };
        let s = toml::to_string_pretty(&file).unwrap();
        assert!(s.contains("[storage]"), "wrapped as a [storage] table: {s}");
        let back: ReleaseStorageFile = toml::from_str(&s).unwrap();
        match back.storage.unwrap() {
            ArtifactStorage::S3 {
                bucket,
                prefix,
                access_key,
                ..
            } => {
                assert_eq!(bucket, "rels");
                assert_eq!(prefix.as_deref(), Some("pkgs"));
                assert_eq!(access_key.as_deref(), Some("ak"));
            }
            other => panic!("expected s3 config, got {other:?}"),
        }

        // storage: absent → None (back to config.toml / default).
        let empty = toml::to_string_pretty(&ReleaseStorageFile { storage: None }).unwrap();
        let back: ReleaseStorageFile = toml::from_str(&empty).unwrap();
        assert!(back.storage.is_none());
    }

    #[test]
    fn storage_update_body_validates_and_inherits_credentials() {
        // local: default path when blank.
        let cfg = storage_from_update_body(
            &UpdateStorageBody {
                kind: Some("local".into()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(storage_kind_of(&cfg), StorageKind::Local);
        match cfg {
            ArtifactStorage::Local { path } => assert_eq!(path, "storage/releases"),
            other => panic!("expected local, got {other:?}"),
        }

        // type is mandatory.
        assert!(storage_from_update_body(&UpdateStorageBody::default(), None).is_err());

        // s3 requires vendor/bucket/region/endpoint (first miss reported).
        let err = storage_from_update_body(
            &UpdateStorageBody {
                kind: Some("s3".into()),
                vendor: Some("minio".into()),
                ..Default::default()
            },
            None,
        )
        .unwrap_err();
        assert!(err.contains("bucket"), "got: {err}");

        // Unknown vendor rejected with the closed list.
        let err = storage_from_update_body(
            &UpdateStorageBody {
                kind: Some("s3".into()),
                vendor: Some("oss9".into()),
                bucket: Some("b".into()),
                region: Some("r".into()),
                endpoint: Some("http://ep".into()),
                ..Default::default()
            },
            None,
        )
        .unwrap_err();
        assert!(err.contains("unknown S3 vendor"), "got: {err}");

        // Partial credential pair rejected.
        let err = storage_from_update_body(
            &UpdateStorageBody {
                kind: Some("s3".into()),
                vendor: Some("minio".into()),
                bucket: Some("b".into()),
                region: Some("r".into()),
                endpoint: Some("http://ep".into()),
                access_key: Some("ak".into()),
                ..Default::default()
            },
            None,
        )
        .unwrap_err();
        assert!(err.contains("together"), "got: {err}");

        let existing = ArtifactStorage::S3 {
            vendor: crate::storage::S3Vendor::Minio,
            bucket: "old".into(),
            region: "us-east-1".into(),
            access_key: Some("ak".into()),
            secret_key: Some("sk".into()),
            endpoint: Some("http://ep".into()),
            prefix: None,
        };

        // Blank credentials keep the saved pair; other fields update.
        let cfg = storage_from_update_body(
            &UpdateStorageBody {
                kind: Some("s3".into()),
                vendor: Some("minio".into()),
                bucket: Some("new".into()),
                region: Some("us-east-1".into()),
                endpoint: Some("http://ep".into()),
                ..Default::default()
            },
            Some(&existing),
        )
        .unwrap();
        match cfg {
            ArtifactStorage::S3 {
                bucket, access_key, secret_key, ..
            } => {
                assert_eq!(bucket, "new");
                assert_eq!(access_key.as_deref(), Some("ak"), "blank must inherit");
                assert_eq!(secret_key.as_deref(), Some("sk"));
            }
            other => panic!("expected s3, got {other:?}"),
        }

        // clear_credentials drops both (anonymous bucket).
        let cfg = storage_from_update_body(
            &UpdateStorageBody {
                kind: Some("s3".into()),
                vendor: Some("minio".into()),
                bucket: Some("new".into()),
                region: Some("us-east-1".into()),
                endpoint: Some("http://ep".into()),
                clear_credentials: true,
                ..Default::default()
            },
            Some(&existing),
        )
        .unwrap();
        match cfg {
            ArtifactStorage::S3 {
                access_key, secret_key, ..
            } => {
                assert!(access_key.is_none() && secret_key.is_none());
            }
            other => panic!("expected s3, got {other:?}"),
        }

        // Explicit non-empty credentials replace the saved pair.
        let cfg = storage_from_update_body(
            &UpdateStorageBody {
                kind: Some("s3".into()),
                vendor: Some("minio".into()),
                bucket: Some("new".into()),
                region: Some("us-east-1".into()),
                endpoint: Some("http://ep".into()),
                access_key: Some(" ak2 ".into()),
                secret_key: Some("sk2".into()),
                ..Default::default()
            },
            Some(&existing),
        )
        .unwrap();
        match cfg {
            ArtifactStorage::S3 { access_key, .. } => {
                assert_eq!(access_key.as_deref(), Some("ak2"), "trimmed replacement");
            }
            other => panic!("expected s3, got {other:?}"),
        }
    }

    #[test]
    fn storage_json_never_leaks_secrets() {
        let cfg = ArtifactStorage::S3 {
            vendor: crate::storage::S3Vendor::Minio,
            bucket: "rels".into(),
            region: "us-east-1".into(),
            access_key: Some("secret-ak".into()),
            secret_key: Some("secret-sk".into()),
            endpoint: Some("http://127.0.0.1:9000".into()),
            prefix: None,
        };
        let v = storage_json(&cfg, "stored");
        assert_eq!(v["type"], "s3");
        assert_eq!(v["bucket"], "rels");
        assert_eq!(v["has_credentials"], true);
        assert_eq!(v["source"], "stored");
        let s = v.to_string();
        assert!(!s.contains("secret-ak") && !s.contains("secret-sk"), "secrets leaked: {s}");
        assert!(v.get("access_key").is_none() && v.get("secret_key").is_none());

        let local = ArtifactStorage::Local {
            path: "storage/releases".into(),
        };
        let v = storage_json(&local, "default");
        assert_eq!(v["type"], "local");
        assert_eq!(v["path"], "storage/releases");
        assert_eq!(v["source"], "default");
    }

    /// GET/PUT/DELETE `/release/storage`: masked reads, validation, blank
    /// credentials inherit, clear drops, reset falls back to config.toml —
    /// and the endpoint stays auth-required after the public-read exemption
    /// was narrowed.
    #[tokio::test]
    async fn storage_settings_roundtrip_masks_secrets_and_requires_auth() {
        let (state, _tmp, _app) = setup_release_stack().await;

        // Storage settings are not public even though /release reads are.
        assert_eq!(
            get(&state, "/api/release/storage").await.status(),
            StatusCode::UNAUTHORIZED
        );
        // The narrowed exemption keeps the documented public reads open.
        assert_eq!(get(&state, "/api/release/list").await.status(), StatusCode::OK);
        assert_eq!(get(&state, "/api/release").await.status(), StatusCode::NOT_FOUND);

        // Initial state: config.toml [release].storage (the test stack's
        // local tmp dir).
        let cfg = json_body(authed(&state, "GET", "/api/release/storage", Body::empty()).await).await;
        assert_eq!(cfg["type"], "local");
        assert_eq!(cfg["source"], "config");

        // PUT with a missing mandatory field → 400, nothing stored.
        let resp = authed(
            &state,
            "PUT",
            "/api/release/storage",
            Body::from(r#"{"type":"s3","vendor":"minio","region":"r","endpoint":"http://ep"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let stored = stored_storage(&config_store(&state)).await;
        assert!(stored.is_none(), "rejected save must not persist");

        // PUT full s3 → stored; response carries has_credentials, no secrets.
        let resp = authed(
            &state,
            "PUT",
            "/api/release/storage",
            Body::from(
                r#"{"type":"s3","vendor":"minio","bucket":"rels","region":"us-east-1","endpoint":"http://127.0.0.1:9000","access_key":"ak","secret_key":"sk","prefix":"pkgs"}"#,
            ),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let cfg = json_body(resp).await;
        assert_eq!(cfg["type"], "s3");
        assert_eq!(cfg["has_credentials"], true);
        assert_eq!(cfg["source"], "stored");
        assert!(cfg.get("access_key").is_none());

        let cfg = json_body(authed(&state, "GET", "/api/release/storage", Body::empty()).await).await;
        assert_eq!(cfg["source"], "stored");
        assert_eq!(cfg["bucket"], "rels");
        assert_eq!(cfg["prefix"], "pkgs");

        // Re-save without credentials → the saved pair is kept.
        let resp = authed(
            &state,
            "PUT",
            "/api/release/storage",
            Body::from(
                r#"{"type":"s3","vendor":"minio","bucket":"rels2","region":"us-east-1","endpoint":"http://127.0.0.1:9000"}"#,
            ),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let cfg = json_body(resp).await;
        assert_eq!(cfg["bucket"], "rels2");
        assert_eq!(
            cfg["has_credentials"], true,
            "blank credentials must keep the saved pair"
        );

        // Anonymous bucket: clear_credentials drops the pair.
        let resp = authed(
            &state,
            "PUT",
            "/api/release/storage",
            Body::from(
                r#"{"type":"s3","vendor":"minio","bucket":"rels","region":"us-east-1","endpoint":"http://127.0.0.1:9000","clear_credentials":true}"#,
            ),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let cfg = json_body(resp).await;
        assert_eq!(cfg["has_credentials"], false);

        // Switch to local.
        let resp = authed(
            &state,
            "PUT",
            "/api/release/storage",
            Body::from(r#"{"type":"local","path":"storage/pkg-releases"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let cfg = json_body(resp).await;
        assert_eq!(cfg["type"], "local");
        assert_eq!(cfg["path"], "storage/pkg-releases");

        // Reset → back to config.toml.
        let resp = authed(&state, "DELETE", "/api/release/storage", Body::empty()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let cfg = json_body(authed(&state, "GET", "/api/release/storage", Body::empty()).await).await;
        assert_eq!(cfg["source"], "config");
        assert_eq!(cfg["type"], "local");
    }

    #[tokio::test]
    async fn storage_settings_keep_config_credentials_on_first_save() {
        let (state, _tmp, _app) = setup_release_stack_with_storage(Some(ArtifactStorage::S3 {
            vendor: crate::storage::S3Vendor::Minio,
            bucket: "releases".into(),
            region: "us-east-1".into(),
            access_key: Some("test-access".into()),
            secret_key: Some("test-secret".into()),
            endpoint: Some("http://127.0.0.1:9000".into()),
            prefix: None,
        }))
        .await;
        let initial = json_body(authed(&state, "GET", "/api/release/storage", Body::empty()).await).await;
        assert_eq!(initial["has_credentials"], true);
        assert_eq!(initial["source"], "config");
        let response = authed(
            &state,
            "PUT",
            "/api/release/storage",
            Body::from(r#"{"type":"s3","vendor":"minio","bucket":"releases","region":"us-east-1","endpoint":"http://127.0.0.1:9000","access_key":"","secret_key":"","clear_credentials":false}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await["has_credentials"], true);
        let saved = stored_storage(&config_store(&state)).await.unwrap();
        let ArtifactStorage::S3 { access_key, secret_key, .. } = saved else {
            panic!("expected S3 backend");
        };
        assert_eq!(access_key.as_deref(), Some("test-access"));
        assert_eq!(secret_key.as_deref(), Some("test-secret"));
    }

    #[tokio::test]
    async fn stored_s3_default_preserves_downloads_from_configured_bucket() {
        for signed in [false, true] {
            let (state, _tmp, _app) = setup_release_stack_with_storage(Some(ArtifactStorage::S3 {
                vendor: crate::storage::S3Vendor::Minio,
                bucket: "original".into(),
                region: "us-east-1".into(),
                access_key: signed.then(|| "test-access".into()),
                secret_key: signed.then(|| "test-secret".into()),
                endpoint: Some("http://127.0.0.1:9000".into()),
                prefix: None,
            }))
            .await;
            seed(&state, vec![ReleaseDoc {
                storage_path: "s3://original/0.1.13/app.zip".into(),
                ..doc("0.1.13", true)
            }]).await;
            let response = authed(
                &state,
                "PUT",
                "/api/release/storage",
                Body::from(r#"{"type":"s3","vendor":"minio","bucket":"new-default","region":"us-east-1","endpoint":"http://127.0.0.1:9001","access_key":"new-access","secret_key":"new-secret"}"#),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let check = get(&state, "/api/release").await;
            assert_eq!(check.status(), StatusCode::OK);
            let url = json_body(check).await["url"].as_str().unwrap().to_string();
            assert!(url.starts_with("http://127.0.0.1:9000/original/"), "{url}");
            assert_eq!(url.contains("X-Amz-Signature"), signed);
            let download = get(&state, "/api/release/0.1.13/download").await;
            assert_eq!(download.status(), StatusCode::FOUND);
            assert!(download.headers()[header::LOCATION].to_str().unwrap()
                .starts_with("http://127.0.0.1:9000/original/"));
        }
    }

    /// The multipart `storage` field picks the backend per upload: unknown
    /// values and an unconfigured S3 target are rejected up front (400),
    /// explicit `local` and the default (no field) both land in the
    /// configured local directory.
    #[tokio::test]
    async fn upload_storage_field_routes_local_and_rejects_bad_choices() {
        let (state, tmp, _app) = setup_release_stack().await;

        let post = |fields: &[(&str, &str)]| {
            let body = multipart_body(
                "relboundary42",
                fields,
                Some(("file", "app.zip", b"payload".as_slice())),
            );
            crate::api::router(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/release")
                        .header(
                            "content-type",
                            "multipart/form-data; boundary=relboundary42",
                        )
                        .header("authorization", format!("Bearer {TEST_TOKEN}"))
                        .body(Body::from(body))
                        .unwrap(),
                )
        };

        // Unknown backend name → 400.
        let resp = post(&[
            ("version", "0.3.0"),
            ("storage", "ceph"),
        ])
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // S3 chosen while unconfigured → 400 with the actionable message.
        let resp = post(&[
            ("version", "0.3.0"),
            ("storage", "s3"),
        ])
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("not configured"), "got: {text}");
        let docs = load_docs(&config_store(&state)).await.unwrap();
        assert!(docs.is_empty(), "failed uploads must not add entries");

        // Explicit local → stored in the configured local dir.
        let resp = post(&[
            ("version", "0.3.0"),
            ("storage", "local"),
        ])
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "explicit local must upload");
        let saved = json_body(resp).await["release"].clone();
        assert_eq!(saved["storage_path"], "0.3.0/app.zip");
        assert!(tmp.path().join("0.3.0/app.zip").exists(), "file must land in the local dir");

        // No field → effective default (config.toml local here) — same dir.
        let resp = post(&[("version", "0.3.1")]).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let saved = json_body(resp).await["release"].clone();
        assert_eq!(saved["storage_path"], "0.3.1/app.zip");
        assert!(tmp.path().join("0.3.1/app.zip").exists());
    }

    /// An `s3://…` artifact is served through the page-saved S3 storage:
    /// offline SigV4 presigning for both the check endpoint (bare UpdateMeta
    /// `url`) and the download redirect — and fails with a clear error while
    /// no S3 storage is configured.
    #[tokio::test]
    async fn s3_artifacts_presign_via_page_saved_storage() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(
            &state,
            vec![ReleaseDoc {
                version: "0.1.13".into(),
                published: true,
                file_name: "app.zip".into(),
                storage_path: "s3://rels/0.1.13/app.zip".into(),
                sha256: "cafe".into(),
                ..Default::default()
            }],
        )
        .await;

        // No S3 storage anywhere → the artifact is unreachable with a clear
        // message (clients treat non-200 as "no update" and stay silent).
        let resp = get(&state, "/api/release/0.1.13/download").await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(get(&state, "/api/release").await.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // Save the S3 backend on the page.
        let resp = authed(
            &state,
            "PUT",
            "/api/release/storage",
            Body::from(
                r#"{"type":"s3","vendor":"minio","bucket":"rels","region":"us-east-1","endpoint":"http://127.0.0.1:9000","access_key":"ak","secret_key":"sk"}"#,
            ),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Check endpoint: presigned URL built offline from the saved keys.
        let resp = get(&state, "/api/release?version=0.1.9").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let meta = json_body(resp).await;
        let url = meta["url"].as_str().unwrap().to_string();
        assert!(
            url.starts_with("http://127.0.0.1:9000/rels/0.1.13/app.zip"),
            "presigned url: {url}"
        );
        assert!(url.contains("X-Amz-Signature"), "must be signed: {url}");

        // Download endpoint: 302 to the same presigned URL.
        let resp = get(&state, "/api/release/0.1.13/download").await;
        assert_eq!(resp.status(), StatusCode::FOUND);
        let loc = resp
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(loc.contains("X-Amz-Signature"), "redirect: {loc}");

        // Reset to config.toml (local) → unreachable again.
        let resp = authed(&state, "DELETE", "/api/release/storage", Body::empty()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            get(&state, "/api/release/0.1.13/download").await.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    // ── canary rollout ──────────────────────────────────────────────────

    fn canary(version: &str, devices: &[&str], max_devices: Option<u32>) -> ReleaseDoc {
        ReleaseDoc {
            version: version.into(),
            published: true,
            rollout: Some(Rollout {
                mode: "canary".into(),
                devices: devices.iter().map(|s| s.to_string()).collect(),
                max_devices,
                since: None,
            }),
            ..Default::default()
        }
    }

    async fn check(state: &Arc<ConsoleState>, did: Option<&str>, current: Option<&str>, env: Option<&str>) -> serde_json::Value {
        let mut query = String::from("/api/release");
        let mut sep = '?';
        if let Some(env) = env {
            query.push(sep);
            query.push_str(&format!("env={env}"));
            sep = '&';
        }
        if let Some(current) = current {
            query.push(sep);
            query.push_str(&format!("version={current}"));
            sep = '&';
        }
        if let Some(did) = did {
            query.push(sep);
            query.push_str(&format!("did={did}"));
        }
        let resp = get(state, &query).await;
        assert_eq!(resp.status(), StatusCode::OK, "check {query}");
        json_body(resp).await
    }

    async fn ledger(state: &Arc<ConsoleState>, version: &str) -> Vec<(Option<String>, i64)> {
        let kind = rollout_kind(version).expect("test versions fit the kind column");
        SnapshotEntity::find()
            .filter(SnapshotColumn::Kind.eq(kind))
            .all(state.db())
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.instance_id, r.num1))
            .collect()
    }

    async fn upload_zip(state: &Arc<ConsoleState>, version: &str, file_name: &str, payload: &[u8]) -> Response {
        let body = multipart_body(
            "relboundary42",
            &[("version", version)],
            Some(("file", file_name, payload)),
        );
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/release")
                    .header("content-type", "multipart/form-data; boundary=relboundary42")
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
            .into_response();
        // Consume the body before returning: callers drop the response when
        // they only care about persistence, and an unconsumed oneshot body
        // left the NEXT request on this state reading a stale manifest.
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 8 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "upload {version}: {}",
            String::from_utf8_lossy(&bytes)
        );
        (status, bytes).into_response()
    }

    #[test]
    fn toml_roundtrip_preserves_rollout_and_legacy_manifest_has_none() {
        let doc = canary("0.1.13", &["a1b2c3d4e5f6a7"], Some(20));
        let s = toml::to_string_pretty(&ReleaseFile { releases: vec![doc] }).unwrap();
        assert!(s.contains("[releases.rollout]"), "{s}");
        let back: ReleaseFile = toml::from_str(&s).unwrap();
        let r = back.releases[0].rollout.as_ref().unwrap();
        assert_eq!(r.mode, "canary");
        assert_eq!(r.devices, vec!["a1b2c3d4e5f6a7".to_string()]);
        assert_eq!(r.max_devices, Some(20));

        // A manifest written before the field existed deserializes to None
        // (and the unknown block would be ignored by older nodes too).
        let legacy: ReleaseFile = toml::from_str(
            "[[releases]]\nversion = \"0.1.12\"\npublished = true\n",
        )
        .unwrap();
        assert!(legacy.releases[0].rollout.is_none());
    }

    #[test]
    fn rollout_validation_rejects_unknown_mode_empty_criteria_and_long_versions() {
        assert!(validate_rollout("1.19.0", &Rollout { mode: "nightly".into(), ..Default::default() }).is_err());
        assert!(validate_rollout("1.19.0", &Rollout { mode: "canary".into(), ..Default::default() }).is_err());
        assert!(validate_rollout("1.19.0", &Rollout { mode: "paused".into(), ..Default::default() }).is_ok());
        assert!(validate_rollout("1.19.0", &Rollout { mode: "full".into(), ..Default::default() }).is_ok());
        assert!(validate_rollout("1.19.0", &canary("1.19.0", &["d1"], None).rollout.unwrap()).is_ok());
        assert!(validate_rollout("1.19.0", &canary("1.19.0", &[], Some(5)).rollout.unwrap()).is_ok());
        // The ledger kind prefixes the version: `rollout:` + version must fit
        // the 32-char kind column.
        let long = "1.19.0-with-a-very-long-suffix-xx";
        assert!(validate_rollout(long, &canary(long, &["d1"], None).rollout.unwrap()).is_err());
    }

    #[test]
    fn normalize_devices_trims_dedupes_and_bounds() {
        assert_eq!(
            normalize_devices(vec![" d1 ".into(), "d1".into(), "".into(), "d2".into()]).unwrap(),
            vec!["d1".to_string(), "d2".to_string()]
        );
        assert!(normalize_devices(vec!["x".repeat(70)]).is_err());
        assert!(normalize_devices(vec![" ".repeat(70)]).unwrap().is_empty(), "blank ids are dropped");
        assert!(normalize_devices((0..1001).map(|i| format!("d{i}")).collect()).is_err());
    }

    #[test]
    fn bump_version_increments_patch_and_skips_taken() {
        let taken: std::collections::HashSet<&str> = ["1.19.1", "1.19.2"].into_iter().collect();
        assert_eq!(bump_version("1.19.0", &taken), "1.19.3");
        let free: std::collections::HashSet<&str> = std::collections::HashSet::new();
        assert_eq!(bump_version("1.19.0", &free), "1.19.1");
        assert_eq!(bump_version("v1.19", &free), "1.20");
    }

    #[test]
    fn effective_build_prefers_equivalent_to() {
        let mut doc = doc("1.19.1", true);
        assert_eq!(effective_build(&doc), "1.19.1");
        doc.equivalent_to = Some(" 1.18.2 ".into());
        assert_eq!(effective_build(&doc), "1.18.2");
    }

    /// The matrix's allowlist / fallback cells: allowlisted devices get the
    /// canary, everyone else falls back to the newest ungated release, and
    /// every identified check leaves a scalar ledger row for the withheld
    /// or served canary.
    #[tokio::test]
    async fn rollout_gate_serves_canary_to_allowlisted_and_baseline_to_everyone_else() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(
            &state,
            vec![canary("1.19.0", &["d1"], Some(0)), doc("1.18.2", true)],
        )
        .await;

        assert_eq!(check(&state, Some("d1"), Some("1.18.2"), None).await["version"], "1.19.0");
        assert_eq!(check(&state, Some("d2"), Some("1.18.2"), None).await["version"], "1.18.2");

        let rows = ledger(&state, "1.19.0").await;
        assert!(rows.contains(&(Some("d1".into()), rollout_verdict::ALLOWLISTED)), "{rows:?}");
        assert!(rows.contains(&(Some("d2".into()), rollout_verdict::FALLBACK)), "{rows:?}");
    }

    /// A device already running a build newer than the baseline stays on the
    /// canary line: point releases must reach exactly the cohort that got
    /// the earlier canary, without consuming fresh cap slots.
    #[tokio::test]
    async fn clients_already_past_the_baseline_stay_on_the_canary_track() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(
            &state,
            vec![
                canary("1.19.1", &[], Some(0)), // allowlist-only new canary
                canary("1.19.0", &["d1"], Some(0)),
                doc("1.18.2", true),
            ],
        )
        .await;
        // d1 runs the previous canary build: not allowlisted on 1.19.1, but
        // 1.19.0 > baseline 1.18.2 → track.
        assert_eq!(check(&state, Some("d1"), Some("1.19.0"), None).await["version"], "1.19.1");
        // A baseline device gets nothing from 1.19.1 (cap 0) and is not
        // allowlisted on 1.19.0 either → baseline.
        assert_eq!(check(&state, Some("d2"), Some("1.18.2"), None).await["version"], "1.18.2");
    }

    /// did is the only rollout identity: missing/empty did → baseline even
    /// with a huge cap; agent_id/agent_name params are ignored entirely.
    #[tokio::test]
    async fn checks_without_did_never_enter_a_canary_and_agent_params_are_ignored() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(&state, vec![canary("1.19.0", &[], Some(100)), doc("1.18.2", true)]).await;
        assert_eq!(check(&state, None, Some("1.18.2"), None).await["version"], "1.18.2");

        // Same did with arbitrary agent params → identical decision; a
        // different did is a different device.
        let with_agent = get(
            &state,
            "/api/release?did=d1&version=1.18.2&agent_id=1002&agent_name=x",
        )
        .await;
        assert_eq!(json_body(with_agent).await["version"], "1.19.0");
        assert_eq!(check(&state, Some("d1"), Some("1.18.2"), None).await["version"], "1.19.0");
        assert_eq!(check(&state, Some("d2"), Some("1.18.2"), None).await["version"], "1.19.0");
    }

    /// The FCFS cap: the first `max` devices are admitted, the rest fall
    /// back, and early admissions are never evicted once the cap fills.
    #[tokio::test]
    async fn rollout_cap_admits_up_to_max_then_falls_back_and_keeps_early_admissions() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(&state, vec![canary("1.19.0", &[], Some(2)), doc("1.18.2", true)]).await;
        assert_eq!(check(&state, Some("d1"), Some("1.18.2"), None).await["version"], "1.19.0");
        assert_eq!(check(&state, Some("d2"), Some("1.18.2"), None).await["version"], "1.19.0");
        assert_eq!(check(&state, Some("d3"), Some("1.18.2"), None).await["version"], "1.18.2");

        let rows = ledger(&state, "1.19.0").await;
        assert_eq!(rows.iter().filter(|(_, c)| *c == rollout_verdict::ADMITTED).count(), 2, "{rows:?}");
        assert!(rows.contains(&(Some("d3".into()), rollout_verdict::FALLBACK)), "{rows:?}");

        // Cap is full, but an already-admitted device is still served.
        assert_eq!(check(&state, Some("d1"), Some("1.18.2"), None).await["version"], "1.19.0");
    }

    /// Burst of simultaneous first checks: admitted rows must stay within
    /// the cap. Pins the invariant the admission critical section exists
    /// for (the per-process lock cannot go red on a single-connection test
    /// SQLite, but any cap relaxation turns this test red).
    #[tokio::test]
    async fn concurrent_arrivals_never_exceed_the_device_cap() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(&state, vec![canary("1.19.0", &[], Some(3)), doc("1.18.2", true)]).await;
        let mut handles = Vec::new();
        for i in 0..10 {
            let state = state.clone();
            handles.push(tokio::spawn(async move {
                let resp = get(&state, &format!("/api/release?did=burst{i}&version=1.18.2")).await;
                assert_eq!(resp.status(), StatusCode::OK);
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let admitted = ledger(&state, "1.19.0")
            .await
            .into_iter()
            .filter(|(_, c)| *c == rollout_verdict::ADMITTED)
            .count();
        assert!(admitted <= 3, "cap exceeded: {admitted} admitted rows");
    }

    /// Paused withholds the release from everyone — allowlist included —
    /// and cuts the artifact download; flipping back to canary restores it.
    #[tokio::test]
    async fn paused_release_withholds_from_everyone_and_download_answers_404() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(
            &state,
            vec![
                ReleaseDoc {
                    file_name: "app.zip".into(),
                    storage_path: "1.19.0/app.zip".into(),
                    ..canary("1.19.0", &["d1"], Some(5))
                },
                doc("1.18.2", true),
            ],
        )
        .await;
        std::fs::create_dir_all(_tmp.path().join("1.19.0")).unwrap();
        std::fs::write(_tmp.path().join("1.19.0/app.zip"), b"canary payload").unwrap();

        assert_eq!(check(&state, Some("d1"), Some("1.18.2"), None).await["version"], "1.19.0");
        assert_eq!(get(&state, "/api/release/1.19.0/download").await.status(), StatusCode::OK);

        // Pause: nobody gets it, download 404s.
        let resp = authed(
            &state,
            "PUT",
            "/api/release/1.19.0",
            Body::from(r#"{"rollout":{"mode":"paused"}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(check(&state, Some("d1"), Some("1.18.2"), None).await["version"], "1.18.2");
        assert_eq!(check(&state, None, Some("1.18.2"), None).await["version"], "1.18.2");
        assert_eq!(get(&state, "/api/release/1.19.0/download").await.status(), StatusCode::NOT_FOUND);

        // Resume: allowlisted device gets it again.
        let resp = authed(
            &state,
            "PUT",
            "/api/release/1.19.0",
            Body::from(r#"{"rollout":{"mode":"canary","devices":["d1"]}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(check(&state, Some("d1"), Some("1.18.2"), None).await["version"], "1.19.0");
        assert_eq!(get(&state, "/api/release/1.19.0/download").await.status(), StatusCode::OK);
    }

    /// Promote flips the canary to full: unidentified and refused devices
    /// start receiving it; a second promote is an idempotent no-op.
    #[tokio::test]
    async fn promote_serves_everyone_and_is_idempotent() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(&state, vec![canary("1.19.0", &["d1"], Some(0)), doc("1.18.2", true)]).await;
        assert_eq!(check(&state, Some("d9"), Some("1.18.2"), None).await["version"], "1.18.2");

        let resp = authed(&state, "POST", "/api/release/1.19.0/promote", Body::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        assert_eq!(body["release"]["rollout"]["mode"], "full");
        assert_eq!(body["existing"], false);

        assert_eq!(check(&state, Some("d9"), Some("1.18.2"), None).await["version"], "1.19.0");
        assert_eq!(check(&state, None, Some("1.18.2"), None).await["version"], "1.19.0");

        let resp = authed(&state, "POST", "/api/release/1.19.0/promote", Body::from("{}")).await;
        assert_eq!(json_body(resp).await["existing"], true);
    }

    #[tokio::test]
    async fn promote_can_retag_environments_and_set_force_in_one_call() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(&state, vec![ReleaseDoc { environments: vec!["testing".into()], ..canary("1.19.0", &[], Some(5)) }, doc("1.18.2", true)]).await;
        let resp = authed(
            &state,
            "POST",
            "/api/release/1.19.0/promote",
            Body::from(r#"{"environments":["stable"],"force":true}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        assert_eq!(body["release"]["environments"], json!(["stable"]));
        assert_eq!(body["release"]["force"], true);
        assert_eq!(body["release"]["rollout"]["mode"], "full");
    }

    /// Full rollback flow: the auto-picked baseline build is republished
    /// under a bumped version referencing the baseline artifact, the target
    /// is paused in the same write, and clients on either side resolve to
    /// the rollback package (baseline clients skip it client-side via
    /// equivalent_to).
    #[tokio::test]
    async fn rollback_publishes_baseline_build_and_pauses_target() {
        let (state, _tmp, _app) = setup_release_stack().await;
        let resp = upload_zip(&state, "1.18.2", "base.zip", b"baseline build").await;
        assert_eq!(resp.status(), StatusCode::OK, "baseline upload");
        let resp = upload_zip(&state, "1.19.0", "canary.zip", b"canary build").await;
        assert_eq!(resp.status(), StatusCode::OK, "canary upload");
        let resp = authed(
            &state,
            "PUT",
            "/api/release/1.19.0",
            Body::from(r#"{"rollout":{"mode":"canary","devices":["d1"],"max_devices":5}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "gate the canary");

        let resp = authed(&state, "POST", "/api/release/1.19.0/rollback", Body::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::OK, "{}", resp.status());
        let body = json_body(resp).await;
        assert_eq!(body["paused"], "1.19.0");
        let rollback = &body["rollback"];
        assert_eq!(rollback["version"], "1.19.1");
        assert_eq!(rollback["equivalent_to"], "1.18.2");
        assert_eq!(rollback["storage_path"], "1.18.2/base.zip");
        assert_eq!(rollback["sha256"], rollback["sha256"]);
        assert_eq!(rollback["published"], true);
        assert!(rollback["rollout"].is_null());

        // Both sides resolve to the rollback package; the paused canary is
        // out of the walk for everyone.
        let meta = check(&state, Some("d1"), Some("1.19.0"), None).await;
        assert_eq!(meta["version"], "1.19.1");
        assert_eq!(meta["equivalent_to"], "1.18.2");
        assert_eq!(check(&state, Some("d2"), Some("1.18.2"), None).await["version"], "1.19.1");
        assert_eq!(check(&state, None, None, None).await["version"], "1.19.1");
    }

    #[tokio::test]
    async fn rollback_is_idempotent_and_skip_matches_existing_package() {
        let (state, _tmp, _app) = setup_release_stack().await;
        upload_zip(&state, "1.18.2", "base.zip", b"baseline build").await;
        upload_zip(&state, "1.19.0", "canary.zip", b"canary build").await;
        let resp = authed(&state, "POST", "/api/release/1.19.0/rollback", Body::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["existing"], false);

        let resp = authed(&state, "POST", "/api/release/1.19.0/rollback", Body::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        assert_eq!(body["existing"], true);
        assert_eq!(body["rollback"]["version"], "1.19.1");

        let docs = load_docs(&config_store(&state)).await.unwrap();
        assert_eq!(docs.len(), 3, "no extra manifest entry on repeat rollback");
    }

    #[tokio::test]
    async fn rollback_rejects_draft_target_inconsistent_or_missing_baseline() {
        let (state, _tmp, _app) = setup_release_stack().await;

        // Draft target: nobody has it, rollback is meaningless.
        seed(&state, vec![doc_env("1.19.0", false, &[]), doc_env("1.18.2", true, &[])]).await;
        let resp = authed(&state, "POST", "/api/release/1.19.0/rollback", Body::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // No ungated release below the target.
        seed(&state, vec![canary("1.19.0", &[], Some(5))]).await;
        let resp = authed(&state, "POST", "/api/release/1.19.0/rollback", Body::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Per-env baselines disagree → explicit `to` required.
        seed(
            &state,
            vec![
                ReleaseDoc { environments: vec!["stable".into()], ..doc("1.18.2", true) },
                ReleaseDoc { environments: vec!["testing".into()], ..doc("1.17.0", true) },
                ReleaseDoc { environments: vec!["stable".into(), "testing".into()], ..canary("1.19.0", &[], Some(5)) },
            ],
        )
        .await;
        let resp = authed(&state, "POST", "/api/release/1.19.0/rollback", Body::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = authed(
            &state,
            "POST",
            "/api/release/1.19.0/rollback",
            Body::from(r#"{"to":"1.18.2"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        assert_eq!(body["rollback"]["equivalent_to"], "1.18.2");
    }

    /// A rollback package (equivalent_to set) must stay ungated — gating it
    /// would strand devices on the bad build.
    #[tokio::test]
    async fn rollback_package_cannot_be_gated() {
        let (state, _tmp, _app) = setup_release_stack().await;
        upload_zip(&state, "1.18.2", "base.zip", b"baseline build").await;

        let body = multipart_body(
            "relboundary42",
            &[("version", "1.19.1"), ("equivalent_to", "1.18.2"), ("rollout_mode", "canary"), ("rollout_max_devices", "5")],
            Some(("file", "rb.zip", b"rollback build".as_slice())),
        );
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/release")
                    .header("content-type", "multipart/form-data; boundary=relboundary42")
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Same rule on the PATCH path: equivalent_to and the canary block in
        // one request — the whole request must be rejected atomically.
        upload_zip(&state, "1.19.1", "rb.zip", b"rollback build").await;
        let resp = authed(
            &state,
            "PUT",
            "/api/release/1.19.1",
            Body::from(r#"{"equivalent_to":"1.18.2","rollout":{"mode":"canary","devices":["d1"]}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let docs = load_docs(&config_store(&state)).await.unwrap();
        let doc = docs.iter().find(|d| d.version == "1.19.1").unwrap();
        assert!(doc.equivalent_to.is_none(), "rejected request must not half-apply");
        assert!(doc.rollout.is_none(), "rejected request must not half-apply");
    }

    /// The rollback doc references the baseline artifact without copying
    /// bytes: deleting either manifest entry must keep the shared object
    /// alive while the other entry survives.
    #[tokio::test]
    async fn shared_artifact_survives_deleting_either_doc() {
        let (state, tmp, _app) = setup_release_stack().await;
        upload_zip(&state, "1.18.2", "base.zip", b"baseline build").await;
        upload_zip(&state, "1.19.0", "canary.zip", b"canary build").await;
        let resp = authed(&state, "POST", "/api/release/1.19.0/rollback", Body::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let shared = tmp.path().join("1.18.2/base.zip");
        assert!(shared.is_file(), "baseline artifact on disk");

        // Delete the rollback package: the baseline artifact survives.
        let resp = authed(&state, "DELETE", "/api/release/1.19.1", Body::empty()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(shared.is_file(), "shared artifact must survive the rollback doc");
        assert_eq!(get(&state, "/api/release/1.18.2/download").await.status(), StatusCode::OK);

        // Delete the baseline too: last reference gone, object removed.
        let resp = authed(&state, "DELETE", "/api/release/1.18.2", Body::empty()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!shared.exists(), "last reference removed → artifact dropped");
    }

    #[tokio::test]
    async fn replacing_a_version_keeps_the_artifact_other_docs_reference() {
        let (state, tmp, _app) = setup_release_stack().await;
        upload_zip(&state, "1.18.2", "base.zip", b"baseline build").await;
        upload_zip(&state, "1.19.0", "canary.zip", b"canary build").await;
        let resp = authed(&state, "POST", "/api/release/1.19.0/rollback", Body::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Re-upload the baseline under a different file name: the old object
        // is still referenced by the rollback package and must survive.
        let resp = upload_zip(&state, "1.18.2", "rebuilt.zip", b"rebuilt baseline").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let old_object = tmp.path().join("1.18.2/base.zip");
        assert!(old_object.is_file(), "referenced artifact must survive the replace");

        let resp = get(&state, "/api/release/1.19.1/download").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(&bytes[..], b"baseline build", "rollback still serves the shared artifact");
    }

    #[tokio::test]
    async fn public_list_hides_rollout_policy() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(&state, vec![canary("1.19.0", &["secret-device"], Some(5)), doc("1.18.2", true)]).await;
        let resp = get(&state, "/api/release/list").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let list = json_body(resp).await;
        for r in list["releases"].as_array().unwrap() {
            assert!(r.get("rollout").is_none() || r["rollout"].is_null(), "{r}");
            assert!(!serde_json::to_string(r).unwrap().contains("secret-device"));
        }
    }

    #[tokio::test]
    async fn put_and_upload_rollout_fields_and_validations() {
        let (state, _tmp, _app) = setup_release_stack().await;
        upload_zip(&state, "1.18.2", "base.zip", b"baseline build").await;

        // PUT: good policy persists.
        let resp = authed(
            &state,
            "PUT",
            "/api/release/1.18.2",
            Body::from(r#"{"rollout":{"mode":"canary","devices":[" d1 ","d2","d1"],"max_devices":7}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let docs = load_docs(&config_store(&state)).await.unwrap();
        let r = docs[0].rollout.as_ref().unwrap();
        assert_eq!(r.devices, vec!["d1".to_string(), "d2".to_string()], "trimmed + deduped");
        assert_eq!(r.max_devices, Some(7));

        // PUT: unknown mode / missing criteria / rollback-gating → 400.
        for body in [
            r#"{"rollout":{"mode":"nightly"}}"#,
            r#"{"rollout":{"mode":"canary"}}"#,
            r#"{"equivalent_to":"1.18.1","rollout":{"mode":"canary","devices":["d1"]}}"#,
        ] {
            let resp = authed(&state, "PUT", "/api/release/1.18.2", Body::from(body.to_string())).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "body {body}");
        }

        // Upload: canary with a too-long version (ledger kind column) → 400.
        let body = multipart_body(
            "relboundary42",
            &[
                ("version", "1.19.0-with-a-ridiculously-long-suffix"),
                ("rollout_mode", "canary"),
                ("rollout_max_devices", "5"),
            ],
            Some(("file", "x.zip", b"x".as_slice())),
        );
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/release")
                    .header("content-type", "multipart/form-data; boundary=relboundary42")
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Upload: valid rollout fields persist.
        let body = multipart_body(
            "relboundary42",
            &[
                ("version", "1.19.0"),
                ("rollout_mode", "canary"),
                ("rollout_devices", "d1\nd2"),
                ("rollout_max_devices", "9"),
            ],
            Some(("file", "x.zip", b"x".as_slice())),
        );
        let resp = crate::api::router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/release")
                    .header("content-type", "multipart/form-data; boundary=relboundary42")
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let docs = load_docs(&config_store(&state)).await.unwrap();
        let r = docs.iter().find(|d| d.version == "1.19.0").unwrap().rollout.as_ref().unwrap();
        assert_eq!(r.devices, vec!["d1".to_string(), "d2".to_string()]);
        assert_eq!(r.max_devices, Some(9));
    }

    /// Stacked canaries: FCFS admission happens on the topmost canary only;
    /// lower canaries honor their own allowlist; the walk ends at the newest
    /// release the device is actually eligible for.
    #[tokio::test]
    async fn stacked_gated_releases_walk_down_to_the_first_eligible() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(
            &state,
            vec![
                canary("1.19.1", &[], Some(0)),     // allowlist-only top canary
                canary("1.19.0", &["d1"], Some(5)), // older canary, d1 pinned
                doc("1.18.2", true),
            ],
        )
        .await;
        // d1 is allowlisted on the older canary → served that one.
        assert_eq!(check(&state, Some("d1"), Some("1.18.2"), None).await["version"], "1.19.0");
        // d2 matches nothing → baseline.
        assert_eq!(check(&state, Some("d2"), Some("1.18.2"), None).await["version"], "1.18.2");
        // A device already running the older canary is on track for the top.
        assert_eq!(check(&state, Some("d1"), Some("1.19.0"), None).await["version"], "1.19.1");
    }

    #[tokio::test]
    async fn rollout_view_lists_cohort_and_requires_credentials() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(&state, vec![canary("1.19.0", &["d1"], Some(1)), doc("1.18.2", true)]).await;
        check(&state, Some("d1"), Some("1.18.2"), None).await;
        check(&state, Some("d2"), Some("1.18.2"), None).await;
        check(&state, Some("d3"), Some("1.18.2"), None).await;

        // Outside the public exemption list → credentials required.
        assert_eq!(get(&state, "/api/release/1.19.0/rollout").await.status(), StatusCode::UNAUTHORIZED);
        let resp = authed(&state, "GET", "/api/release/1.19.0/rollout", Body::empty()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        assert_eq!(body["policy"]["mode"], "canary");
        // Cap 1 + allowlist: d1 is allowlisted (verdict 1, not in the
        // admitted bucket); d2 takes the single FCFS slot; d3 checked after
        // the cap filled → fallback.
        assert_eq!(body["admitted"]["count"], 1);
        assert_eq!(body["admitted"]["devices"][0]["did"], "d2");
        assert_eq!(body["fallback"]["count"], 1);
        assert_eq!(body["fallback"]["devices"][0]["did"], "d3");
        assert_eq!(body["track"]["count"], 0);
    }

    #[tokio::test]
    async fn update_check_row_records_did() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(&state, vec![doc("1.18.2", true)]).await;
        check(&state, Some("d1"), Some("1.18.2"), None).await;
        let rows: Vec<crate::models::runtime_snapshot::Model> = SnapshotEntity::find()
            .filter(SnapshotColumn::Kind.eq("cr:update_check"))
            .all(state.db())
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].data.as_ref().unwrap()["did"], "d1");
    }

    // ── 共享存储上的两节点视图（"跨节点共享"的单元形态）────────────────
    //
    // 同一 sqlite 库 + 两个 ConsoleState 视图（generated_db=true → 清单入
    // config_entries，台账入 runtime_snapshots，两者天然共享）。真实的多进
    // 程/多主机接线属于部署配置，由 prd e2e stage（s32）在运行时探测。

    const V_BASE: &str = "99.31.0";
    const V_CANARY: &str = "99.31.1";
    const PAYLOAD_BASE: &[u8] = b"e2e s32 baseline build";
    const PAYLOAD_CANARY: &[u8] = b"e2e s32 canary build";

    async fn setup_two_nodes() -> (
        Arc<ConsoleState>,
        Arc<ConsoleState>,
        tempfile::TempDir,
        crate::app::AppState,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let mut console_cfg = ConsoleConfig::default();
        console_cfg.api_tokens = vec![ApiTokenConfig {
            token: TEST_TOKEN.into(),
            scopes: vec![],
        }];
        let config = Config {
            database_url: "sqlite::memory:".into(),
            // sqlite::memory is per-connection private: a multi-connection
            // pool silently forks the database (the documented setup_state
            // footgun). One connection = one shared store for both views.
            proxy: crate::config::ProxyConfig {
                generated_db: true,
                ..Default::default()
            },
            database_pool: crate::models::DatabasePoolConfig {
                max_connections: 1,
                ..Default::default()
            },
            console: Some(console_cfg.clone()),
            release: Some(ReleaseConfig {
                storage: Some(ArtifactStorage::Local {
                    path: tmp.path().to_string_lossy().to_string(),
                }),
                signed_url_expiry_secs: None,
                telemetry_dir: None,
            }),
            ..Default::default()
        };
        let app = crate::app::AppStateBuilder::new()
            .with_config(config)
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let node_a = ConsoleState::initialize(app.db().clone(), console_cfg, None)
            .await
            .unwrap();
        node_a.set_app_state(Some(Arc::downgrade(&app)));
        let node_b = ConsoleState::initialize(app.db().clone(), ConsoleConfig::default(), None)
            .await
            .unwrap();
        node_b.set_app_state(Some(Arc::downgrade(&app)));
        (node_a, node_b, tmp, app)
    }

    /// A 上传/灰度 → B 判定一致（清单共享）。
    #[tokio::test]
    async fn rollout_manifest_shared_across_node_views() {
        let (node_a, node_b, _tmp, _app) = setup_two_nodes().await;
        upload_zip(&node_a, V_BASE, "base.zip", PAYLOAD_BASE).await;
        upload_zip(&node_a, V_CANARY, "canary.zip", PAYLOAD_CANARY).await;
        let resp = authed(
            &node_a,
            "PUT",
            "/api/release/99.31.1",
            Body::from(r#"{"rollout":{"mode":"canary","devices":["d1"]}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "A 节点灰度上线");
        assert_eq!(check(&node_b, Some("d1"), Some(V_BASE), None).await["version"], V_CANARY);
    }

    /// 放量台账共享：A 放进唯一的槽，B 视角上限即满、且 A 的已放量设备
    /// 在 B 视角不被挤出。台账若不共享，d3 会在 B 侧被错误放量。
    #[tokio::test]
    async fn rollout_cap_ledger_shared_across_node_views() {
        let (node_a, node_b, _tmp, _app) = setup_two_nodes().await;
        seed(&node_a, vec![canary(V_CANARY, &[], Some(1)), doc(V_BASE, true)]).await;
        assert_eq!(check(&node_a, Some("d2"), Some(V_BASE), None).await["version"], V_CANARY);
        assert_eq!(check(&node_b, Some("d3"), Some(V_BASE), None).await["version"], V_BASE);
        assert_eq!(check(&node_b, Some("d2"), Some(V_BASE), None).await["version"], V_CANARY);
        let admitted = ledger(&node_b, V_CANARY)
            .await
            .into_iter()
            .filter(|(_, c)| *c == rollout_verdict::ADMITTED)
            .count();
        assert_eq!(admitted, 1, "台账跨节点视图必须一致");
    }

    /// A 暂停灰度 → B 视角同步生效（回落基线 + 下载 404）。
    #[tokio::test]
    async fn pause_on_one_node_withholds_on_the_other() {
        let (node_a, node_b, tmp, _app) = setup_two_nodes().await;
        upload_zip(&node_a, V_BASE, "base.zip", PAYLOAD_BASE).await;
        upload_zip(&node_a, V_CANARY, "canary.zip", PAYLOAD_CANARY).await;
        std::fs::create_dir_all(tmp.path().join("99.31.1")).unwrap();
        std::fs::write(tmp.path().join("99.31.1/canary.zip"), PAYLOAD_CANARY).unwrap();
        let resp = authed(
            &node_a,
            "PUT",
            "/api/release/99.31.1",
            Body::from(r#"{"rollout":{"mode":"canary","devices":["d1"]}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(check(&node_b, Some("d1"), Some(V_BASE), None).await["version"], V_CANARY);

        let resp = authed(
            &node_a,
            "PUT",
            "/api/release/99.31.1",
            Body::from(r#"{"rollout":{"mode":"paused"}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(check(&node_b, Some("d1"), Some(V_BASE), None).await["version"], V_BASE);
        assert_eq!(
            get(&node_b, "/api/release/99.31.1/download").await.status(),
            StatusCode::NOT_FOUND
        );
    }

    /// G1 链式回滚：基线本身是回滚包（equivalent_to 已设）时，新的回滚包
    /// 必须继承真实构建号——否则真跑旧构建的客户端会被无意义地重装一遍。
    #[tokio::test]
    async fn chained_rollback_inherits_the_true_baseline_build() {
        let (state, _tmp, _app) = setup_release_stack().await;
        upload_zip(&state, "1.18.2", "base.zip", b"true baseline build").await;
        upload_zip(&state, "1.19.0", "bad.zip", b"bad build").await;
        let resp = authed(&state, "POST", "/api/release/1.19.0/rollback", Body::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["rollback"]["equivalent_to"], "1.18.2");

        // 更高的新灰度包坏了，回滚它：基线是 1.19.1（回滚包，真实构建
        // 1.18.2）→ 新包必须 equivalent_to=1.18.2 而非 1.19.1。
        upload_zip(&state, "1.20.0", "bad2.zip", b"bad build 2").await;
        let resp = authed(&state, "POST", "/api/release/1.20.0/rollback", Body::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let rb = json_body(resp).await["rollback"].clone();
        assert_eq!(rb["version"], "1.20.1");
        assert_eq!(
            rb["equivalent_to"], "1.18.2",
            "链式回滚必须指向真实构建"
        );
        assert_eq!(rb["storage_path"], "1.18.2/base.zip", "引用同一基线构件");

        // 行为面：真跑 1.18.2 构建的客户端拿到的包被标记为等效 → 客户端跳过。
        let meta = check(&state, Some("d1"), Some("1.18.2"), None).await;
        assert_eq!(meta["version"], "1.20.1");
        assert_eq!(meta["equivalent_to"], "1.18.2");
    }

    /// G2 灰度 × env：canary 只标 testing 时，stable 设备拿到的是 stable
    /// 可见的最新版，绝不是灰度包。
    #[tokio::test]
    async fn canary_is_invisible_to_other_environments() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(
            &state,
            vec![
                ReleaseDoc {
                    environments: vec!["testing".into()],
                    ..canary("1.19.0", &["d1"], Some(5))
                },
                ReleaseDoc {
                    environments: vec!["stable".into()],
                    ..doc("1.18.2", true)
                },
            ],
        )
        .await;
        assert_eq!(
            check(&state, Some("d1"), Some("1.18.2"), Some("testing")).await["version"],
            "1.19.0"
        );
        assert_eq!(
            check(&state, Some("d1"), Some("1.18.2"), Some("stable")).await["version"],
            "1.18.2"
        );
    }

    /// G3 同一设备（同 did）反复检查绝不占用多个放量槽——不同的
    /// agent_id/agent_name 参数不能分裂设备身份。
    #[tokio::test]
    async fn same_device_never_occupies_two_cap_slots() {
        let (state, _tmp, _app) = setup_release_stack().await;
        seed(&state, vec![canary("1.19.0", &[], Some(1)), doc("1.18.2", true)]).await;
        for agent in ["", "1002", "1003"] {
            let q = format!(
                "/api/release?env=&did=d1&version=1.18.2&agent_id={agent}&agent_name=x"
            );
            let resp = get(&state, &q).await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(json_body(resp).await["version"], "1.19.0");
        }
        let admitted = ledger(&state, "1.19.0")
            .await
            .into_iter()
            .filter(|(_, c)| *c == rollout_verdict::ADMITTED)
            .count();
        assert_eq!(admitted, 1, "一台设备只占一个放量槽");
    }

    /// G4 放量（先到先得路径）设备的下载可达：下载端点不带身份，所以
    /// canary 状态下必须始终开放——这正是 paused 404 之外的全部语义。
    #[tokio::test]
    async fn admitted_device_can_download_the_canary() {
        let (state, _tmp, _app) = setup_release_stack().await;
        upload_zip(&state, "1.18.2", "base.zip", b"baseline build").await;
        upload_zip(&state, "1.19.0", "canary.zip", PAYLOAD_CANARY).await;
        let resp = authed(
            &state,
            "PUT",
            "/api/release/1.19.0",
            Body::from(r#"{"rollout":{"mode":"canary","max_devices":5}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(check(&state, Some("d2"), Some("1.18.2"), None).await["version"], "1.19.0");
        let resp = get(&state, "/api/release/1.19.0/download").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(&bytes[..], PAYLOAD_CANARY);
    }

    /// since 时钟生命周期：进入 canary 落时间戳；编辑策略/暂停/恢复不重置；
    /// 重新灰度（从 full/无块）才开新的一轮。
    #[tokio::test]
    async fn rollout_since_clock_survives_edits_and_pause_resume() {
        let (state, _tmp, _app) = setup_release_stack().await;
        upload_zip(&state, "1.18.2", "base.zip", b"baseline build").await;
        upload_zip(&state, "1.19.0", "canary.zip", b"canary build").await;
        let since_of = || async {
            load_docs(&config_store(&state))
                .await
                .unwrap()
                .iter()
                .find(|d| d.version == "1.19.0")
                .unwrap()
                .rollout
                .as_ref()
                .unwrap()
                .since
                .clone()
                .expect("canary carries since")
        };

        let resp = authed(
            &state,
            "PUT",
            "/api/release/1.19.0",
            Body::from(r#"{"rollout":{"mode":"canary","devices":["d1"]}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let t1 = since_of().await;
        assert!(!t1.is_empty(), "进入 canary 自动落 since");

        // 编辑策略（改白名单）：时钟不重置。
        let resp = authed(
            &state,
            "PUT",
            "/api/release/1.19.0",
            Body::from(r#"{"rollout":{"mode":"canary","devices":["d1","d2"],"max_devices":4}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(since_of().await, t1, "编辑策略不重置时钟");

        // 暂停 → 恢复：时钟保持（灰度时长跨暂停累计）。
        let resp = authed(
            &state,
            "PUT",
            "/api/release/1.19.0",
            Body::from(r#"{"rollout":{"mode":"paused"}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let paused_since = load_docs(&config_store(&state))
            .await
            .unwrap()
            .iter()
            .find(|d| d.version == "1.19.0")
            .unwrap()
            .rollout
            .as_ref()
            .unwrap()
            .since
            .clone();
        assert_eq!(paused_since.as_deref(), Some(t1.as_str()), "暂停保留 since");
        let resp = authed(
            &state,
            "PUT",
            "/api/release/1.19.0",
            Body::from(r#"{"rollout":{"mode":"canary","devices":["d1"],"max_devices":4}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(since_of().await, t1, "恢复不重置时钟");
    }

    /// 页面行 JSON 携带灰度设备数（白名单+放量+在轨去重）与时长文案。
    #[tokio::test]
    async fn releases_page_json_carries_canary_cohort_stats() {
        let (state, _tmp, _app) = setup_release_stack().await;
        let two_days_ago = (chrono::Utc::now() - chrono::Duration::hours(48))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        seed(
            &state,
            vec![
                ReleaseDoc {
                    rollout: Some(Rollout {
                        mode: "canary".into(),
                        devices: vec![],
                        max_devices: Some(2),
                        since: Some(two_days_ago.clone()),
                    }),
                    ..canary("1.19.0", &[], Some(5))
                },
                doc("1.18.2", true),
            ],
        )
        .await;
        check(&state, Some("d1"), Some("1.18.2"), None).await;
        check(&state, Some("d2"), Some("1.18.2"), None).await;
        check(&state, Some("d3"), Some("1.18.2"), None).await; // cap full → fallback

        assert_eq!(rollout_served_devices(&state, "1.19.0").await, 2,
            "fallback 不计入灰度设备数");

        let zh = humanize_canary_duration("zh", Some(&two_days_ago.clone())).unwrap();
        assert_eq!(zh, "已灰度 2 天", "{zh}");
        let en = humanize_canary_duration("en", Some(&two_days_ago)).unwrap();
        assert_eq!(en, "in canary 2d", "{en}");
        assert!(humanize_canary_duration("zh", None).is_none());
    }

    /// G5 未灰度（full / 无块）版本同样可一键回滚——全量发坏了也能退。
    #[tokio::test]
    async fn rollback_works_on_an_ungated_release() {
        let (state, _tmp, _app) = setup_release_stack().await;
        upload_zip(&state, "1.18.2", "base.zip", b"baseline build").await;
        upload_zip(&state, "1.19.0", "full.zip", b"broken full build").await;
        let resp = authed(&state, "POST", "/api/release/1.19.0/rollback", Body::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        assert_eq!(body["rollback"]["version"], "1.19.1");
        assert_eq!(body["rollback"]["equivalent_to"], "1.18.2");
        assert!(body["rollback"]["rollout"].is_null(), "未灰度目标保持无块");
        assert_eq!(check(&state, Some("d1"), Some("1.19.0"), None).await["version"], "1.19.1");
    }

    /// Console page: rollout badges, cohort/promote/rollback actions and the
    /// precomputed rollback plan render from the same shapes the handler
    /// embeds into the page JSON.
    #[tokio::test]
    async fn releases_page_renders_rollout_badges_and_actions() {
        let (state, _tmp, _app) = setup_release_stack().await;
        upload_zip(&state, "1.18.2", "base.zip", b"baseline build").await;
        upload_zip(&state, "1.19.0", "canary.zip", b"canary build").await;
        let resp = authed(
            &state,
            "PUT",
            "/api/release/1.19.0",
            Body::from(r#"{"rollout":{"mode":"canary","devices":["d1"],"max_devices":5}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        let mut docs = load_docs(&config_store(&state)).await.unwrap();
        sort_by_version_desc(&mut docs);
        let mut releases: Vec<serde_json::Value> = Vec::with_capacity(docs.len());
        for d in docs.iter() {
            let mut v = serde_json::to_value(d).unwrap();
            v["storage_is_s3"] = json!(d.storage_path.trim().starts_with("s3://"));
            v["can_promote"] = json!(d.rollout.as_ref().is_some_and(|r| r.mode != "full"));
            v["rollback_plan"] = match rollback_plan(&docs, d) {
                Ok(Some(plan)) => plan,
                _ => serde_json::Value::Null,
            };
            if effective_mode(d) == Some("canary") {
                let served = rollout_served_devices(&state, &d.version).await;
                v["canary_served"] = json!(served);
                v["canary_cap"] = json!(d.rollout.as_ref().and_then(|r| r.max_devices));
                v["canary_duration"] = json!(humanize_canary_duration(
                    "zh",
                    d.rollout.as_ref().and_then(|r| r.since.as_ref()),
                ));
            }
            releases.push(v);
        }
        let resp = state.render_with_locale(
            "console/releases.html",
            json!({ "nav_active": "releases", "releases": releases }),
            "zh",
        );
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let html = String::from_utf8_lossy(&bytes);
        assert!(html.contains("灰度"), "canary badge missing");
        assert!(html.contains("放量名单"), "cohort action missing");
        assert!(html.contains("转正"), "promote action missing");
        assert!(html.contains("回滚"), "rollback action missing");
        assert!(html.contains("灰度发布 (canary)"), "edit modal rollout section missing");
    }
}
