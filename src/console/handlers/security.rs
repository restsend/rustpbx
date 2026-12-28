use axum::Router;
use axum::extract::{Form, Path, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use crate::console::ConsoleState;
use crate::console::middleware::AuthRequired;

pub fn urls() -> Router<Arc<ConsoleState>> {
    Router::new()
        .route("/security/bans", get(bans_page))
        .route("/security/bans/data", get(bans_data))
        .route("/security/bans/stream", get(bans_stream))
        .route("/security/bans/release-all", post(release_all_bans))
        .route("/security/bans/release-ip", post(release_ip))
        .route("/security/bans/{ip}/release", post(release_ban))
}

fn ban_store(state: &ConsoleState) -> Option<Arc<crate::security::BanStore>> {
    state
        .app_state()
        .and_then(|app| app.sip_server().inner.bans.clone())
}

fn submit_audit(
    state: &ConsoleState,
    actor: &str,
    action: &str,
    resource_id: Option<String>,
    after: serde_json::Value,
) {
    if let Some(app) = state.app_state() {
        app.audit.submit(crate::audit::AuditEvent {
            actor: Some(actor.to_string()),
            action: action.to_string(),
            resource: "security_ban".to_string(),
            resource_id,
            method: Some("POST".to_string()),
            path: None,
            status: Some(303),
            source_ip: None,
            before: None,
            after: Some(after),
        });
    }
}

async fn payload_for(store: &Arc<crate::security::BanStore>) -> serde_json::Value {
    let bans = store.list_active().await.unwrap_or_default();
    let summary = store.summary().await;
    let recent_events = store.recent_events(50);
    json!({
        "bans": bans,
        "summary": summary,
        "recent_events": recent_events,
    })
}

async fn bans_page(
    State(state): State<Arc<ConsoleState>>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "read").await {
        return resp;
    }
    let current_user = state.build_current_user_ctx(&user).await;
    let payload = match ban_store(&state) {
        Some(store) => payload_for(&store).await,
        None => json!({
            "bans": [],
            "summary": null,
            "recent_events": [],
        }),
    };
    let mut context = payload;
    if let Some(obj) = context.as_object_mut() {
        obj.insert("nav_active".to_string(), json!("security"));
        obj.insert(
            "current_user".to_string(),
            serde_json::to_value(&current_user).unwrap_or_default(),
        );
    }
    state.render_with_headers("console/security_bans.html", context, &headers)
}

async fn bans_data(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "read").await {
        return resp;
    }
    let Some(store) = ban_store(&state) else {
        return axum::Json(json!({
            "bans": [],
            "summary": null,
            "recent_events": [],
        }))
        .into_response();
    };
    axum::Json(payload_for(&store).await).into_response()
}

async fn bans_stream(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "read").await {
        return resp;
    }
    let Some(store) = ban_store(&state) else {
        let stream = futures::stream::once(async {
            Ok::<_, Infallible>(
                SseEvent::default()
                    .event("error")
                    .data(r#"{"error":"ban store unavailable"}"#),
            )
        });
        return Sse::new(stream).into_response();
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<SseEvent, Infallible>>();
    crate::utils::spawn(async move {
        let initial = payload_for(&store).await;
        let _ = tx.send(Ok(SseEvent::default()
            .event("snapshot")
            .data(initial.to_string())));

        let mut events = store.subscribe();
        let mut stats_tick = tokio::time::interval(Duration::from_secs(2));
        let mut full_tick = tokio::time::interval(Duration::from_secs(15));
        full_tick.tick().await;

        loop {
            tokio::select! {
                _ = tx.closed() => break,
                ev = events.recv() => {
                    match ev {
                        Ok(_) => {
                            let payload = payload_for(&store).await;
                            if tx.send(Ok(SseEvent::default().event("update").data(payload.to_string()))).is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let payload = payload_for(&store).await;
                            let _ = tx.send(Ok(SseEvent::default().event("update").data(payload.to_string())));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = stats_tick.tick() => {
                    let stats = store.counters_snapshot();
                    let payload = json!({ "stats": stats });
                    let _ = tx.send(Ok(SseEvent::default().event("stats").data(payload.to_string())));
                }
                _ = full_tick.tick() => {
                    let payload = payload_for(&store).await;
                    if tx.send(Ok(SseEvent::default().event("update").data(payload.to_string()))).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (event, rx))
    });
    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response()
}

async fn release_ban(
    State(state): State<Arc<ConsoleState>>,
    Path(ip): Path<String>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let actor = user.username.clone();
    let mut released = false;
    if let Some(store) = ban_store(&state) {
        tracing::info!(%ip, actor, "releasing ban via console");
        match store.release(&ip, &actor).await {
            Ok(value) => released = value,
            Err(e) => tracing::error!(%ip, error = %e, "failed to release ban"),
        }
    }
    submit_audit(
        &state,
        &actor,
        "security_ban.release",
        Some(ip.clone()),
        json!({ "ip": ip, "released": released }),
    );
    Redirect::to(&format!("{}/security/bans", state.base_path())).into_response()
}

#[derive(Debug, Deserialize)]
struct ReleaseIpForm {
    ip: String,
}

async fn release_ip(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Form(form): Form<ReleaseIpForm>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let ip = form.ip.trim().to_string();
    let actor = user.username.clone();
    let mut released = false;
    if !ip.is_empty()
        && let Some(store) = ban_store(&state)
    {
        tracing::info!(%ip, actor, "releasing ban by IP via console");
        match store.release(&ip, &actor).await {
            Ok(value) => {
                released = value;
                if !value {
                    tracing::info!(%ip, actor, "manual release found no active ban row");
                }
            }
            Err(e) => tracing::error!(%ip, error = %e, "failed to release ban"),
        }
    }
    if !ip.is_empty() {
        submit_audit(
            &state,
            &actor,
            "security_ban.release",
            Some(ip.clone()),
            json!({ "ip": ip, "released": released }),
        );
    }
    Redirect::to(&format!("{}/security/bans", state.base_path())).into_response()
}

async fn release_all_bans(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let actor = user.username.clone();
    let mut released = 0u64;
    if let Some(store) = ban_store(&state) {
        tracing::info!(actor, "releasing all bans via console");
        match store.release_all(&actor).await {
            Ok(count) => {
                released = count;
                tracing::info!(actor, count, "released all bans");
            }
            Err(e) => tracing::error!(error = %e, "failed to release all bans"),
        }
    }
    submit_audit(
        &state,
        &actor,
        "security_ban.release_all",
        None,
        json!({ "released": released }),
    );
    Redirect::to(&format!("{}/security/bans", state.base_path())).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::handlers::test_helpers::{setup_state, superuser, unprivileged_user};
    use crate::config::Config;
    use axum::http::StatusCode;

    async fn app_with_default_security() -> (
        crate::app::AppState,
        Arc<ConsoleState>,
        Arc<crate::security::BanStore>,
    ) {
        let app = crate::app::AppStateBuilder::new()
            .with_config(Config {
                database_url: "sqlite::memory:".into(),
                security: None,
                ..Default::default()
            })
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let state = setup_state().await;
        state.set_app_state(Some(Arc::downgrade(&app)));
        let store = app
            .sip_server()
            .inner
            .bans
            .clone()
            .expect("security ban store must be enabled by default");
        assert!(store.is_enabled());
        (app, state, store)
    }

    async fn ban_ip(store: &Arc<crate::security::BanStore>, ip: &str) {
        let parsed: std::net::IpAddr = ip.parse().unwrap();
        for _ in 0..store.config_snapshot().max_failures {
            store.record_auth_failure(parsed, "alice", "INVITE").await;
        }
    }

    #[tokio::test]
    async fn bans_page_and_data_expose_summary_events_and_controls() {
        let (_app, state, store) = app_with_default_security().await;
        ban_ip(&store, "203.0.113.50").await;
        let target: std::net::IpAddr = "203.0.113.50".parse().unwrap();
        assert!(store.is_banned(&target));

        let html = bans_page(
            State(state.clone()),
            HeaderMap::new(),
            AuthRequired(superuser()),
        )
        .await;
        assert_eq!(html.status(), StatusCode::OK);
        let body = axum::body::to_bytes(html.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("203.0.113.50"), "active ban row rendered");
        assert!(text.contains("Active bans"), "summary card rendered");
        assert!(text.contains("Release all"), "release-all control rendered");
        assert!(text.contains("Release by IP"), "manual release control rendered");
        assert!(text.contains("sb-active-bans"), "live stats hook present");
        assert!(text.contains("/security/bans/stream"), "SSE endpoint wired");
        assert!(text.contains("Connecting…"), "translation resolved in template");
    }

    #[tokio::test]
    async fn bans_data_reports_ban_summary_and_recent_events() {
        let (_app, state, store) = app_with_default_security().await;
        ban_ip(&store, "203.0.113.51").await;

        let response = bans_data(State(state.clone()), AuthRequired(superuser())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["bans"].as_array().unwrap().len(), 1);
        assert_eq!(payload["summary"]["active_bans"], 1);
        assert_eq!(payload["summary"]["enabled"], true);
        assert!(
            payload["summary"]["stats"]["bans_applied_total"]
                .as_u64()
                .unwrap()
                >= 1
        );
        assert!(
            payload["recent_events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["action"] == "ban" && e["ip"] == "203.0.113.51")
        );
    }

    #[tokio::test]
    async fn manual_and_release_all_handlers_unban_cluster_ready() {
        let (_app, state, store) = app_with_default_security().await;
        ban_ip(&store, "203.0.113.52").await;
        ban_ip(&store, "203.0.113.53").await;

        let response = release_ip(
            State(state.clone()),
            AuthRequired(superuser()),
            Form(ReleaseIpForm {
                ip: "203.0.113.52".into(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert!(!store.is_banned(&"203.0.113.52".parse().unwrap()));
        assert!(store.is_banned(&"203.0.113.53".parse().unwrap()));

        let response = release_all_bans(State(state.clone()), AuthRequired(superuser())).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert!(store.list_active().await.unwrap().is_empty());
        assert!(!store.is_banned(&"203.0.113.53".parse().unwrap()));
        assert!(
            store
                .recent_events(10)
                .iter()
                .any(|e| e.action == "release_all")
        );
    }
    #[tokio::test]
    async fn bans_stream_serves_event_stream() {
        let (_app, state, _store) = app_with_default_security().await;
        let response = bans_stream(State(state.clone()), AuthRequired(superuser())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(content_type.starts_with("text/event-stream"), "got {content_type}");
    }

    #[tokio::test]
    async fn security_bans_endpoints_enforce_system_permissions() {
        let (_app, state, store) = app_with_default_security().await;
        ban_ip(&store, "203.0.113.55").await;
        let target: std::net::IpAddr = "203.0.113.55".parse().unwrap();

        let r_page = bans_page(
            State(state.clone()),
            HeaderMap::new(),
            AuthRequired(unprivileged_user()),
        )
        .await;
        assert_eq!(r_page.status(), StatusCode::FORBIDDEN);

        let r_data = bans_data(State(state.clone()), AuthRequired(unprivileged_user())).await;
        assert_eq!(r_data.status(), StatusCode::FORBIDDEN);

        let r_stream = bans_stream(State(state.clone()), AuthRequired(unprivileged_user())).await;
        assert_eq!(r_stream.status(), StatusCode::FORBIDDEN);

        let r_ban = release_ban(
            State(state.clone()),
            Path("203.0.113.55".into()),
            AuthRequired(unprivileged_user()),
        )
        .await;
        assert_eq!(r_ban.status(), StatusCode::FORBIDDEN);

        let r_ip = release_ip(
            State(state.clone()),
            AuthRequired(unprivileged_user()),
            Form(ReleaseIpForm {
                ip: "203.0.113.55".into(),
            }),
        )
        .await;
        assert_eq!(r_ip.status(), StatusCode::FORBIDDEN);

        let r_all = release_all_bans(State(state.clone()), AuthRequired(unprivileged_user())).await;
        assert_eq!(r_all.status(), StatusCode::FORBIDDEN);

        assert!(
            store.is_banned(&target),
            "forbidden requests must not release active bans"
        );
    }

    #[test]
    fn every_security_bans_key_resolves_in_every_locale() {
        use crate::console::i18n::{I18n, LocaleConfig, LocaleInfo};
        let template = std::fs::read_to_string("templates/console/security_bans.html")
            .expect("read the security bans template");
        let pattern = regex::Regex::new(r"\bsecurity_bans\.[a-z_0-9]+").expect("key regex");
        let mut keys: std::collections::BTreeSet<String> = pattern
            .find_iter(&template)
            .map(|m| m.as_str().to_string())
            .filter(|key| !key.ends_with('_'))
            .collect();
        // Dynamic JS keys built as `'security_bans.event_' + action`.
        for action in ["ban", "release", "release_all"] {
            keys.insert(format!("security_bans.event_{action}"));
        }
        assert!(keys.len() >= 40, "the scan saw only {} keys", keys.len());
        let mut missing = Vec::new();
        for locale in ["en", "zh", "de", "ja", "ar"] {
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

}
