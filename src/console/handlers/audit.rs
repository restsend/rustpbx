//! Read side of the audit trail (`audit_log`). Rows are written by
//! [`rustpbx::audit::AuditWriter`]; this endpoint is the only way to look at
//! them. Superuser only: audit entries carry who did what across every
//! operator with console access, so exposing them beyond the superuser would
//! let one operator read another's actions.

use crate::console::ConsoleState;
use crate::console::middleware::AuthRequired;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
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

/// Superuser-only console page: the audit trail of every change made
/// through the protected console/API tree. Filters arrive as query
/// parameters and are applied server-side; the row set is rendered in one
/// shot (no paging beyond the `limit` cap — audit volume is operator-scale).
pub fn page_urls() -> Router<Arc<ConsoleState>> {
    Router::new().route("/audit", get(audit_page))
}

#[derive(Debug, Deserialize)]
pub struct AuditPageQuery {
    #[serde(default)]
    pub actor: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub resource: Option<String>,
    #[serde(default)]
    pub limit: Option<u64>,
}

async fn audit_page(
    State(state): State<Arc<ConsoleState>>,
    Query(query): Query<AuditPageQuery>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
) -> Response {
    if !user.is_superuser {
        return Redirect::to(&state.base_path()).into_response();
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
    let entries = match selector.all(state.db()).await {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!("failed to load audit entries for the console page: {}", err);
            Vec::new()
        }
    };
    let entries: Vec<_> = entries
        .into_iter()
        .map(|entry| {
            // The `after` body can be a large request payload; render a
            // compact preview and carry the full JSON for the details fold.
            let after_preview = entry.after.as_ref().map(|value| {
                let rendered = value.to_string();
                if rendered.len() > 200 {
                    // Cut on a char boundary (the cap can land inside a
                    // multi-byte character).
                    let mut cut = 200;
                    while !rendered.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    format!("{}…", &rendered[..cut])
                } else {
                    rendered
                }
            });
            json!({
                "id": entry.id,
                "created_at": entry.created_at.to_rfc3339(),
                "actor": entry.actor,
                "action": entry.action,
                "resource": entry.resource,
                "resource_id": entry.resource_id,
                "method": entry.method,
                "path": entry.path,
                "status": entry.status,
                "source_ip": entry.source_ip,
                "node": entry.node,
                "after_preview": after_preview,
                "after_full": entry.after.as_ref().map(|value| serde_json::to_string_pretty(value).unwrap_or_default()),
            })
        })
        .collect();

    let current_user = state.build_current_user_ctx(&user).await;
    state.render_with_headers(
        "console/audit.html",
        json!({
            "nav_active": "audit",
            "entries": entries,
            "current_user": current_user,
            "filter_actor": query.actor.as_deref().unwrap_or(""),
            "filter_action": query.action.as_deref().unwrap_or(""),
            "filter_resource": query.resource.as_deref().unwrap_or(""),
            "limit": limit,
        }),
        &headers,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::handlers::test_helpers::{setup_state, superuser, unprivileged_user};
    use crate::console::middleware::AuthRequired;
    use axum::body::to_bytes;

    async fn seed_entry(state: &Arc<ConsoleState>, actor: &str, action: &str, resource: &str) {
        use sea_orm::ActiveModelTrait;
        let entry = crate::models::audit_log::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            created_at: sea_orm::ActiveValue::Set(chrono::Utc::now()),
            actor: sea_orm::ActiveValue::Set(actor.into()),
            action: sea_orm::ActiveValue::Set(action.into()),
            resource: sea_orm::ActiveValue::Set(resource.into()),
            resource_id: sea_orm::ActiveValue::Set(Some("42".into())),
            method: sea_orm::ActiveValue::Set(Some("PUT".into())),
            path: sea_orm::ActiveValue::Set(Some("/api/routing".into())),
            status: sea_orm::ActiveValue::Set(Some(200)),
            source_ip: sea_orm::ActiveValue::Set(Some("127.0.0.1".into())),
            node: sea_orm::ActiveValue::Set(Some("local".into())),
            before: sea_orm::ActiveValue::Set(None),
            after: sea_orm::ActiveValue::Set(Some(serde_json::json!({"name": "42"}))),
        };
        entry.insert(state.db()).await.expect("seed audit entry");
    }

    async fn page_body(
        state: &Arc<ConsoleState>,
        locale: &str,
        user: &crate::models::user::Model,
        query: &str,
    ) -> (StatusCode, String) {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::ACCEPT_LANGUAGE,
            format!("{locale};q=1").parse().expect("Accept-Language"),
        );
        let uri = if query.is_empty() { "/audit".to_string() } else { format!("/audit?{query}") };
        let response = audit_page(
            State(state.clone()),
            Query(
                serde_urlencoded::from_str::<AuditPageQuery>(&uri_query(&uri))
                    .expect("page query"),
            ),
            headers,
            AuthRequired(user.clone()),
        )
        .await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("page body");
        (status, String::from_utf8(body.to_vec()).expect("utf8"))
    }

    /// The page handler takes a `Query` extractor; build its inner value the
    /// way axum would from the request target.
    fn uri_query(uri: &str) -> String {
        uri.split_once('?').map(|(_, q)| q.to_string()).unwrap_or_default()
    }

    #[tokio::test]
    async fn audit_page_renders_entries_in_three_locales() {
        let state = setup_state().await;
        seed_entry(&state, "admin", "put routing", "routing").await;
        seed_entry(&state, "api-token", "call_command.answer", "call").await;

        for locale in ["en", "zh", "de"] {
            let (status, html) = page_body(&state, locale, &superuser(), "").await;
            assert_eq!(status, StatusCode::OK);
            // Seeded entries render.
            assert!(html.contains("put routing"), "{locale}: action missing");
            assert!(html.contains("call_command.answer"), "{locale}: second action missing");
            assert!(html.contains("admin"), "{locale}: actor missing");
            // Every audit_page key resolves — no bare key names on the page.
            assert!(
                !html.contains("audit_page."),
                "{locale}: untranslated audit_page keys on the page"
            );
            // The rendered title is the locale's, not another's.
            let title = state.i18n().t(locale, "audit_page.title");
            assert_ne!(title, "audit_page.title", "{locale}: title untranslated");
            assert!(html.contains(&title), "{locale}: title missing");
        }
    }

    #[tokio::test]
    async fn audit_page_filters_narrow_the_rows() {
        let state = setup_state().await;
        seed_entry(&state, "admin", "put routing", "routing").await;
        seed_entry(&state, "someone-else", "post probe", "probe").await;

        let (_, html) = page_body(&state, "en", &superuser(), "actor=admin").await;
        assert!(html.contains("put routing"));
        assert!(
            !html.contains("someone-else"),
            "the actor filter must hide other actors' rows"
        );

        let (_, html) = page_body(&state, "en", &superuser(), "resource=probe").await;
        assert!(html.contains("post probe"));
        assert!(!html.contains("put routing"), "the resource filter must hide other resources");
    }

    /// A missing translation must show up as the key's own name, not be
    /// masked by a fallback to the default locale: each locale is loaded on
    /// its own, as the only one and the default (the same guard as the
    /// routing pages').
    #[test]
    fn every_audit_page_key_resolves_in_every_locale() {
        use crate::console::i18n::{I18n, LocaleConfig, LocaleInfo};
        let template = std::fs::read_to_string("templates/console/audit.html")
            .expect("read the audit page template");
        let key_pattern = regex::Regex::new(r#""(audit_page\.[a-z_0-9]+)"\s*\|\s*t"#)
            .expect("key regex");
        let keys: Vec<String> = key_pattern
            .captures_iter(&template)
            .map(|capture| capture[1].to_string())
            .collect();
        assert!(keys.len() >= 15, "the scan saw only {} keys", keys.len());
        let mut missing = Vec::new();
        for locale in ["en", "zh", "de"] {
            let only_this_locale = I18n::new(LocaleConfig {
                default: locale.to_string(),
                available: vec![LocaleInfo {
                    code: locale.to_string(),
                    name: locale.to_string(),
                    native_name: locale.to_string(),
                }],
            });
            for key in &keys {
                if only_this_locale.t(locale, key) == *key {
                    missing.push(format!("{locale}:{key}"));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "keys without a translation: {}",
            missing.join(", ")
        );
    }

    #[tokio::test]
    async fn audit_page_is_superuser_only() {
        let state = setup_state().await;
        let (status, body) = page_body(&state, "en", &unprivileged_user(), "").await;
        assert_eq!(status, StatusCode::SEE_OTHER, "non-superusers are redirected away");
        assert!(body.is_empty(), "the redirect carries no page content");
    }
}
