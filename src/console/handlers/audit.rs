//! Read side of the audit trail (`audit_log`). Rows are written by
//! [`rustpbx::audit::AuditWriter`]; this endpoint is the only way to look at
//! them. Superuser only: audit entries carry who did what across every
//! operator with console access, so exposing them beyond the superuser would
//! let one operator read another's actions.

use crate::console::ConsoleState;
use crate::console::middleware::AuthRequired;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::get};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

pub fn api_urls() -> Router<Arc<ConsoleState>> {
    Router::new().route("/audit", get(list_audit))
}

#[derive(Debug, Deserialize)]
pub struct AuditListQuery {
    /// Only entries written by this actor.
    #[serde(default)]
    pub actor: Option<String>,
    /// Only entries whose action starts with this prefix (e.g. `put`).
    #[serde(default)]
    pub action: Option<String>,
    /// Only entries for this resource (e.g. `routing`).
    #[serde(default)]
    pub resource: Option<String>,
    /// Max entries returned (default 100, capped at 500).
    #[serde(default)]
    pub limit: Option<u64>,
}

pub async fn list_audit(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Query(query): Query<AuditListQuery>,
) -> Response {
    if !user.is_superuser {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "status": "error", "message": "superuser required" })),
        )
            .into_response();
    }

    let limit = query.limit.unwrap_or(100).min(500);
    let mut selector = crate::models::audit_log::Entity::find()
        .order_by_desc(crate::models::audit_log::Column::Id)
        .limit(limit);
    if let Some(actor) = query.actor.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        selector = selector.filter(crate::models::audit_log::Column::Actor.eq(actor));
    }
    if let Some(action) = query.action.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        selector = selector
            .filter(crate::models::audit_log::Column::Action.starts_with(action));
    }
    if let Some(resource) = query.resource.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        selector = selector.filter(crate::models::audit_log::Column::Resource.eq(resource));
    }

    match selector.all(state.db()).await {
        Ok(entries) => Json(json!({ "entries": entries })).into_response(),
        Err(err) => {
            tracing::warn!("failed to list audit entries: {}", err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "status": "error", "message": format!("Failed to list audit entries: {err}") })),
            )
                .into_response()
        }
    }
}
