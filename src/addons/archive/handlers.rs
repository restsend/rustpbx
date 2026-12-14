use super::{ArchiveAddon, ArchiveState, ManualTaskStatus};
use crate::app::AppState;
use axum::{
    Extension,
    extract::{Json, Path, Query, State},
    http::HeaderMap,
    response::IntoResponse,
};
use chrono::NaiveDate;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, RwLock};
use tracing::{error, info};
use uuid::Uuid;

#[derive(Serialize)]
pub struct ArchiveFile {
    name: String,
    size: u64,
    date: String,
    count: Option<u64>,
}

#[derive(Deserialize)]
pub struct DeleteArchivePayload {
    filename: String,
}

#[derive(Deserialize)]
pub struct UpdateConfigPayload {
    enabled: bool,
    archive_time: String,
    timezone: String,
    retention_days: u32,
    /// Archive records older than this many days. If 0, archives records from the previous day.
    #[serde(default)]
    archive_after_days: u32,
    /// Empty string means "use default"; omitted/None also means default.
    #[serde(default)]
    archive_dir: Option<String>,
}

pub async fn ui_index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(archive_state): Extension<ArchiveState>,
) -> impl IntoResponse {
    #[cfg(feature = "console")]
    {
        if let Some(console) = &state.console {
            let config = archive_state.config.read().unwrap().clone();
            let recorder_path = state.recorder_path();
            let archive_dir = config
                .as_ref()
                .map(|c| c.effective_archive_dir(&recorder_path))
                .unwrap_or_else(|| {
                    format!(
                        "{}/archive",
                        recorder_path.trim_end_matches('/')
                    )
                });
            let archives = list_archive_files(&archive_dir).await.unwrap_or_default();
            let effective_archive_dir = archive_dir.clone();
            return console.render_with_headers(
                "archive/archive_index.html",
                serde_json::json!({
                    "archives": archives,
                    "config": config,
                    "effective_archive_dir": effective_archive_dir,
                    "nav_active": "Archive"
                }),
                &headers,
            );
        }
    }

    #[cfg(feature = "console")]
    return axum::response::Html("Console not initialized".to_string()).into_response();

    #[cfg(not(feature = "console"))]
    axum::response::Html("Console feature not enabled".to_string()).into_response()
}

pub async fn list_archives(
    State(state): State<AppState>,
    Extension(archive_state): Extension<ArchiveState>,
) -> impl IntoResponse {
    let config = archive_state.config.read().unwrap().clone();
    let recorder_path = state.recorder_path();
    let archive_dir = config
        .as_ref()
        .map(|c| c.effective_archive_dir(&recorder_path))
        .unwrap_or_else(|| {
            format!(
                "{}/archive",
                recorder_path.trim_end_matches('/')
            )
        });
    let archives = list_archive_files(&archive_dir).await.unwrap_or_default();
    Json(archives)
}

pub async fn delete_archive(
    State(state): State<AppState>,
    Extension(archive_state): Extension<ArchiveState>,
    Json(payload): Json<DeleteArchivePayload>,
) -> impl IntoResponse {
    // Security check: ensure no path traversal
    if payload.filename.contains("..")
        || payload.filename.contains("/")
        || payload.filename.contains("\\")
    {
        return Json(serde_json::json!({"success": false, "error": "Invalid filename"}));
    }

    let config = archive_state.config.read().unwrap().clone();
    let recorder_path = state.recorder_path();
    let archive_dir = config
        .as_ref()
        .map(|c| c.effective_archive_dir(&recorder_path))
        .unwrap_or_else(|| {
            format!(
                "{}/archive",
                recorder_path.trim_end_matches('/')
            )
        });
    let full_path = format!("{}/{}", archive_dir, payload.filename);
    if let Err(e) = tokio::fs::remove_file(&full_path).await {
        return Json(serde_json::json!({"success": false, "error": e.to_string()}));
    }
    // Best-effort delete the count sidecar
    let _ = tokio::fs::remove_file(format!("{}.count", full_path)).await;
    Json(serde_json::json!({"success": true}))
}

pub async fn update_config(
    State(state): State<AppState>,
    Extension(archive_state): Extension<ArchiveState>,
    Json(payload): Json<UpdateConfigPayload>,
) -> impl IntoResponse {
    // Validate timezone before touching the config file
    let tz_str = payload.timezone.trim();
    if tz_str.parse::<chrono_tz::Tz>().is_err() {
        return Json(
            serde_json::json!({"success": false, "error": format!("Invalid timezone '{}'. Use IANA format, e.g. Asia/Shanghai, America/New_York, UTC.", tz_str)})
        ).into_response();
    }

    // Validate archive_time format HH:MM
    if chrono::NaiveTime::parse_from_str(payload.archive_time.trim(), "%H:%M").is_err() {
        return Json(
            serde_json::json!({"success": false, "error": format!("Invalid archive_time '{}'. Expected HH:MM format, e.g. 03:00.", payload.archive_time.trim())})
        ).into_response();
    }

    let archive_config_path = super::archive_config_path(&state.config_path);
    let new_archive_dir = payload
        .archive_dir
        .as_deref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let new_config = crate::addons::archive::ArchiveConfig {
        enabled: payload.enabled,
        archive_time: payload.archive_time.trim().to_string(),
        timezone: Some(tz_str.to_string()),
        retention_days: payload.retention_days,
        archive_after_days: payload.archive_after_days,
        archive_dir: new_archive_dir,
    };

    let res = async {
        if let Some(parent) = archive_config_path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await?;
        }

        let config_content = toml::to_string_pretty(&new_config)?;
        tokio::fs::write(&archive_config_path, config_content).await?;
        info!(
            "Updated archive config in {}",
            archive_config_path.display()
        );
        anyhow::Ok(())
    }
    .await;

    match res {
        Ok(_) => {
            // Update in-memory config
            *archive_state.config.write().unwrap() = Some(new_config);
            Json(serde_json::json!({"success": true})).into_response()
        }
        Err(e) => {
            error!("Failed to update archive config: {}", e);
            Json(serde_json::json!({"success": false, "error": e.to_string()})).into_response()
        }
    }
}

async fn list_archive_files(archive_dir: &str) -> anyhow::Result<Vec<ArchiveFile>> {
    use chrono::{DateTime, Utc};
    use std::time::SystemTime;

    let mut archives = Vec::new();
    let mut read_dir = match tokio::fs::read_dir(archive_dir).await {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(archives),
        Err(e) => return Err(e.into()),
    };
    while let Some(entry) = read_dir.next_entry().await? {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".gz") {
            continue;
        }
        let meta = entry.metadata().await?;
        let modified: DateTime<Utc> = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH).into();
        // Read sidecar count file
        let count_path = format!("{}/{}.count", archive_dir, name);
        let count = tokio::fs::read_to_string(&count_path)
            .await
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());
        archives.push(ArchiveFile {
            name,
            size: meta.len(),
            date: modified.to_rfc3339(),
            count,
        });
    }
    // Sort by date desc
    archives.sort_by(|a, b| b.date.cmp(&a.date));
    Ok(archives)
}

#[derive(Deserialize)]
pub struct DateRangeQuery {
    pub start_date: String,
    pub end_date: String,
}

#[derive(Deserialize)]
pub struct ManualArchivePayload {
    pub start_date: String,
    pub end_date: String,
}

pub async fn count_records(
    State(state): State<AppState>,
    Query(params): Query<DateRangeQuery>,
) -> impl IntoResponse {
    let start = match params.start_date.parse::<NaiveDate>() {
        Ok(d) => d,
        Err(_) => {
            return Json(serde_json::json!({"success": false, "error": "Invalid start_date"}));
        }
    };
    let end = match params.end_date.parse::<NaiveDate>() {
        Ok(d) => d,
        Err(_) => return Json(serde_json::json!({"success": false, "error": "Invalid end_date"})),
    };
    if end <= start {
        return Json(
            serde_json::json!({"success": false, "error": "end_date must be after start_date"}),
        );
    }

    use crate::models::call_record;
    use chrono::{DateTime, Utc};

    let start_dt: DateTime<Utc> =
        DateTime::from_naive_utc_and_offset(start.and_hms_opt(0, 0, 0).unwrap(), Utc);
    let end_dt: DateTime<Utc> =
        DateTime::from_naive_utc_and_offset(end.and_hms_opt(0, 0, 0).unwrap(), Utc);

    match call_record::Entity::find()
        .filter(call_record::Column::StartedAt.gte(start_dt))
        .filter(call_record::Column::StartedAt.lt(end_dt))
        .count(state.db())
        .await
    {
        Ok(count) => Json(serde_json::json!({"success": true, "count": count})),
        Err(e) => Json(serde_json::json!({"success": false, "error": e.to_string()})),
    }
}

pub async fn manual_archive(
    State(state): State<AppState>,
    Extension(archive_state): Extension<ArchiveState>,
    Json(payload): Json<ManualArchivePayload>,
) -> impl IntoResponse {
    let start = match payload.start_date.parse::<NaiveDate>() {
        Ok(d) => d,
        Err(_) => {
            return Json(serde_json::json!({"success": false, "error": "Invalid start_date"}));
        }
    };
    let end = match payload.end_date.parse::<NaiveDate>() {
        Ok(d) => d,
        Err(_) => return Json(serde_json::json!({"success": false, "error": "Invalid end_date"})),
    };
    if end <= start {
        return Json(
            serde_json::json!({"success": false, "error": "end_date must be after start_date"}),
        );
    }

    let task_id = Uuid::new_v4().to_string();
    let task_status = Arc::new(RwLock::new(ManualTaskStatus {
        status: "running".to_string(),
        archived: 0,
        total: 0,
        message: "Starting...".to_string(),
        completed_at: None,
    }));

    // Prune tasks that finished more than 1 hour ago to prevent unbounded growth
    //
    // Lock order: `manual_tasks` DashMap shard → per-task inner RwLock.
    // Every other site follows the same direction (`get` → `read`/`write`);
    // never take a DashMap guard while holding a task's inner RwLock.
    {
        let ttl = std::time::Duration::from_secs(3600);
        archive_state.manual_tasks.retain(|_, v| {
            let s = v.read().unwrap();
            s.completed_at.is_none_or(|t| t.elapsed() < ttl)
        });
    }

    archive_state
        .manual_tasks
        .insert(task_id.clone(), task_status.clone());

    let config = archive_state.config.read().unwrap().clone();
    let recorder_path = state.recorder_path();
    let archive_dir = config
        .as_ref()
        .map(|c| c.effective_archive_dir(&recorder_path))
        .unwrap_or_else(|| {
            format!(
                "{}/archive",
                recorder_path.trim_end_matches('/')
            )
        });
    let db = state.db().clone();

    crate::utils::spawn(async move {
        if let Err(e) =
            ArchiveAddon::perform_archive_range(&db, start, end, &archive_dir, task_status.clone())
                .await
        {
            error!("Manual archive failed: {}", e);
            let mut s = task_status.write().unwrap();
            s.status = "error".to_string();
            s.message = e.to_string();
            s.completed_at = Some(std::time::Instant::now());
        }
    });

    Json(serde_json::json!({"success": true, "task_id": task_id}))
}

pub async fn task_status(
    Extension(archive_state): Extension<ArchiveState>,
    Path(task_id): Path<String>,
) -> impl IntoResponse {
    match archive_state.manual_tasks.get(&task_id) {
        Some(task) => {
            let s = task.read().unwrap();
            Json(serde_json::json!({
                "success": true,
                "status": s.status,
                "archived": s.archived,
                "total": s.total,
                "message": s.message,
            }))
        }
        None => Json(serde_json::json!({"success": false, "error": "Task not found"})),
    }
}
