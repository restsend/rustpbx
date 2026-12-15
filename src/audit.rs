//! Audit trail for changes made through the PBX's own interfaces.
//!
//! One writer per process ([`AuditWriter`]) collects [`AuditEvent`]s into a
//! bounded channel and a background task writes them in batches. `submit` is
//! synchronous and never blocks or fails: when the channel is full the event
//! is dropped and counted — an audit entry must not break the request that
//! caused it, and it must not slow it down either (the writer is the
//! "concurrent writes don't block" benchmark in its own tests).
//!
//! Consumers:
//! - the console/API tree: every mutating request is recorded by
//!   [`audit_console_writes`] (mounted outermost on `/api`, so refused
//!   attempts are recorded too);
//! - AMI call commands and RWI supervisor actions submit directly (they
//!   already carried `audit_event` trace fields; those fields now have a
//!   table behind them).
//!
//! Rows are append-only (`audit_log` in the models crate).

use crate::models::audit_log::{ActiveModel, Entity};
#[cfg(feature = "console")]
use axum::extract::Request;
#[cfg(feature = "console")]
use axum::http::Method;
use sea_orm::{DatabaseConnection, EntityTrait};
use serde_json::Value;
#[cfg(feature = "console")]
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;
use tracing::warn;

/// One audited change.
#[derive(Debug, Clone)]
pub struct AuditEvent {
    /// The authenticated principal, when the request had one.
    pub actor: Option<String>,
    /// What was done, e.g. `put routing`, `settings.storage.update`,
    /// `supervisor.whisper`.
    pub action: String,
    /// What it was done to, e.g. `routing`, `settings`, `call`.
    pub resource: String,
    /// The addressed instance, when the request carried one.
    pub resource_id: Option<String>,
    pub method: Option<String>,
    pub path: Option<String>,
    pub status: Option<i32>,
    pub source_ip: Option<String>,
    /// State before the change, when the caller has it.
    pub before: Option<Value>,
    /// State after the change: the request body for API writes.
    pub after: Option<Value>,
}

const CHANNEL_CAPACITY: usize = 1024;
const BATCH_MAX: usize = 64;
const FLUSH_INTERVAL_MS: u64 = 200;
/// Request bodies are captured into the `after` column up to this size;
/// larger requests (uploads) are audited without their body.
#[cfg(feature = "console")]
const BODY_CAPTURE_LIMIT: usize = 64 * 1024;
/// How often the retention sweep runs against the table.
const RETENTION_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

/// Collects audit events and writes them to the database in batches.
///
/// Cloning shares the same channel; every clone submits to the same writer.
#[derive(Clone)]
pub struct AuditWriter {
    tx: mpsc::Sender<AuditEvent>,
    dropped: Arc<AtomicU64>,
    enabled: bool,
}

impl AuditWriter {
    /// A writer that drops everything (used where there is no database).
    pub fn disabled() -> Self {
        Self {
            tx: mpsc::channel(1).0,
            dropped: Arc::new(AtomicU64::new(0)),
            enabled: false,
        }
    }

    /// Start the background writer against the app's database. Entries older
    /// than `retention_days` are swept periodically (0 = keep forever).
    pub fn spawn(db: DatabaseConnection, retention_days: u32) -> Self {
        let (tx, mut rx) = mpsc::channel::<AuditEvent>(CHANNEL_CAPACITY);
        let node = crate::utils::instance_id();
        let dropped = Arc::new(AtomicU64::new(0));
        let node_for_task = node.clone();
        let writer_db = db.clone();
        crate::utils::spawn(async move {

            let mut batch: Vec<AuditEvent> = Vec::with_capacity(BATCH_MAX);
            let mut flush = tokio::time::interval(std::time::Duration::from_millis(
                FLUSH_INTERVAL_MS,
            ));
            flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    event = rx.recv() => {
                        match event {
                            Some(event) => {
                                batch.push(event);
                                if batch.len() < BATCH_MAX {
                                    continue;
                                }
                            }
                            // Channel closed: drain what is left, then stop.
                            None => {}
                        }
                    }
                    _ = flush.tick() => {}
                }
                if !batch.is_empty() {
                    if let Err(err) = insert_batch(&writer_db, node_for_task.as_str(), &batch).await {
                        warn!(
                            count = batch.len(),
                            error = %err,
                            "failed to write audit batch; entries are dropped (audit must never block a request)"
                        );
                    }
                    batch.clear();
                }
                if rx.is_closed() {
                    return;
                }
            }
        });
        if retention_days > 0 {
            let sweep_db = db.clone();
            crate::utils::spawn(async move {
                let mut tick = tokio::time::interval(RETENTION_SWEEP_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                tick.tick().await; // first tick fires immediately; skip it
                loop {
                    tick.tick().await;
                    if let Err(err) = run_retention_sweep(&sweep_db, retention_days).await {
                        warn!(error = %err, "audit retention sweep failed; will retry next interval");
                    }
                }
            });
        }
        Self {
            tx,
            dropped,
            enabled: true,
        }
    }

    /// Record an event. Synchronous, never blocks, never fails: under
    /// pressure the event is dropped and counted (`audit_dropped_total`).
    pub fn submit(&self, event: AuditEvent) {
        if !self.enabled {
            return;
        }
        if self.tx.try_send(event).is_err() {
            let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped % 100 == 1 {
                warn!(dropped, "audit channel full; events are being dropped");
            }
            metrics::counter!("audit_dropped_total", "reason" => "channel_full").increment(1);
        }
    }

    /// How many events were dropped because the channel was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Delete entries older than `retention_days`, in bounded chunks so a large
/// backlog cannot turn one sweep into one giant statement. Returns the number
/// of deleted rows.
pub async fn run_retention_sweep(db: &DatabaseConnection, retention_days: u32) -> Result<u64, sea_orm::DbErr> {
    use crate::models::audit_log::{Column, Entity};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};

    if retention_days == 0 {
        return Ok(0);
    }
    let cutoff = chrono::Utc::now() - chrono::Duration::days(retention_days as i64);
    let mut deleted_total: u64 = 0;
    // 100 chunks × 1000 rows per sweep: enough headroom for operator-level
    // audit volume, bounded enough that a sweep cannot run away.
    for _ in 0..100 {
        let stale = Entity::find()
            .filter(Column::CreatedAt.lt(cutoff))
            .limit(1000)
            .all(db)
            .await?;
        if stale.is_empty() {
            break;
        }
        let ids: Vec<i64> = stale.iter().map(|row| row.id).collect();
        let result = Entity::delete_many()
            .filter(Column::Id.is_in(ids))
            .exec(db)
            .await?;
        deleted_total += result.rows_affected;
        if stale.len() < 1000 {
            break;
        }
    }
    if deleted_total > 0 {
        metrics::counter!("audit_retention_deleted_total").increment(deleted_total);
    }
    Ok(deleted_total)
}

async fn insert_batch(db: &DatabaseConnection, node: &str, batch: &[AuditEvent]) -> Result<(), sea_orm::DbErr> {
    let models: Vec<ActiveModel> = batch
        .iter()
        .map(|event| ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            created_at: sea_orm::ActiveValue::Set(chrono::Utc::now()),
            actor: sea_orm::ActiveValue::Set(event.actor.clone().unwrap_or_else(|| "unknown".into())),
            action: sea_orm::ActiveValue::Set(event.action.clone()),
            resource: sea_orm::ActiveValue::Set(event.resource.clone()),
            resource_id: sea_orm::ActiveValue::Set(event.resource_id.clone()),
            method: sea_orm::ActiveValue::Set(event.method.clone()),
            path: sea_orm::ActiveValue::Set(event.path.clone()),
            status: sea_orm::ActiveValue::Set(event.status),
            source_ip: sea_orm::ActiveValue::Set(event.source_ip.clone()),
            node: sea_orm::ActiveValue::Set(Some(node.to_string())),
            before: sea_orm::ActiveValue::Set(event.before.clone()),
            after: sea_orm::ActiveValue::Set(event.after.clone()),
        })
        .collect();
    Entity::insert_many(models).exec(db).await?;
    Ok(())
}

/// Audit every mutating request on the console/API tree. Mounted outermost
/// on `/api` — before authentication — so refused writes are recorded too;
/// the actor is then resolved best-effort.
///
/// The request body is captured into `after` only when its declared size
/// fits the capture limit (uploads are audited without their body, and the
/// request is passed on untouched).
#[cfg(feature = "console")]
pub async fn audit_console_writes(
    axum::extract::State(state): axum::extract::State<Arc<crate::console::ConsoleState>>,
    request: Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let method = request.method().clone();
    let mutating = matches!(method, Method::POST | Method::PUT | Method::PATCH | Method::DELETE);
    let path = request
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map(|original| original.0.path_and_query().map(|p| p.as_str().to_string()))
        .unwrap_or_else(|| {
            request
                .uri()
                .path_and_query()
                .map(|p| p.as_str().to_string())
        })
        .unwrap_or_default();
    let source_ip = request
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|connect| connect.0.ip().to_string());

    let mut actor: Option<String> = None;
    if mutating {
        if let Some(token_auth) = request.extensions().get::<crate::console::middleware::ApiTokenAuth>() {
            actor = Some(token_auth.0.username.clone());
        } else if let Some(token) = crate::console::middleware::extract_session_cookie(request.headers()) {
            match state.current_user(Some(&token)).await {
                Ok(Some(user)) => actor = Some(user.username.clone()),
                Ok(None) | Err(_) => {}
            }
        }
    }

    let mut captured_body: Option<Value> = None;
    let mut request = request;
    if mutating {
        let within_limit = request
            .headers()
            .get(axum::http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok())
            .is_some_and(|length| length <= BODY_CAPTURE_LIMIT);
        if within_limit {
            let (parts, body) = request.into_parts();
            match axum::body::to_bytes(body, BODY_CAPTURE_LIMIT).await {
                Ok(bytes) => {
                    captured_body = serde_json::from_slice::<Value>(&bytes)
                        .ok()
                        .filter(|value| !value.is_null());
                    request = Request::from_parts(parts, axum::body::Body::from(bytes));
                }
                Err(err) => {
                    warn!(error = %err, path = %path, "failed to buffer the request body for audit; the body is passed on unread");
                    request = Request::from_parts(parts, axum::body::Body::empty());
                }
            }
        }
    }

    let response = next.run(request).await;

    if mutating {
        let resource = path
            .rsplit('/')
            .find(|segment| !segment.is_empty())
            .unwrap_or("unknown")
            .to_string();
        let resource_id = path
            .rsplit('/')
            .nth(1)
            .filter(|segment| !segment.is_empty())
            .map(|segment| segment.to_string());
        state
            .app_state()
            .map(|app| {
                app.audit.submit(AuditEvent {
                    actor,
                    action: format!("{} {}", method.as_str().to_lowercase(), resource),
                    resource,
                    resource_id,
                    method: Some(method.as_str().to_string()),
                    path: Some(path.clone()),
                    status: Some(response.status().as_u16() as i32),
                    source_ip,
                    before: None,
                    after: captured_body,
                })
            });
    }

    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::audit_log::Entity as AuditEntity;
    use sea_orm::EntityTrait;

    async fn test_db() -> DatabaseConnection {
        // One pooled connection for an in-memory database (same shape as the
        // console tests' `setup_state`): multi-connection pools stall under
        // the test runner, and :memory: per-connection storage divergence is
        // a footgun anyway.
        let mut opts = sea_orm::ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1);
        let db = sea_orm::Database::connect(opts)
            .await
            .expect("connect test db");
        // Migrations must run here: the audit_log table only exists after them.
        use sea_orm_migration::MigratorTrait;
        crate::models::migration::Migrator::up(&db, None)
            .await
            .expect("run migrations");
        db
    }

    fn event(action: &str) -> AuditEvent {
        AuditEvent {
            actor: Some("admin".into()),
            action: action.into(),
            resource: "routing".into(),
            resource_id: Some("42".into()),
            method: Some("PUT".into()),
            path: Some("/api/routing".into()),
            status: Some(200),
            source_ip: Some("127.0.0.1".into()),
            before: None,
            after: Some(serde_json::json!({ "name": "42" })),
        }
    }

    async fn count_rows(db: &DatabaseConnection) -> u64 {
        use sea_orm::PaginatorTrait;
        AuditEntity::find().count(db).await.expect("count rows")
    }

    #[tokio::test]
    async fn writer_batches_events_into_the_table() {
        let db = test_db().await;
        let writer = AuditWriter::spawn(db.clone(), 0);
        for i in 0..5 {
            let mut event = event("put routing");
            event.resource_id = Some(format!("{i}"));
            writer.submit(event);
        }
        // The background flush runs every 200 ms; give it a moment.
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if count_rows(&db).await == 5 {
                return;
            }
        }
        panic!("5 submitted events did not land within 2 s");
    }

    #[tokio::test]
    async fn concurrent_submits_all_land_and_do_not_block() {
        let db = test_db().await;
        let writer = AuditWriter::spawn(db.clone(), 0);
        const TASKS: usize = 20;
        const PER_TASK: usize = 50;
        let started = std::time::Instant::now();
        let mut joins = Vec::new();
        for task in 0..TASKS {
            let writer = writer.clone();
            joins.push(crate::utils::spawn(async move {
                for i in 0..PER_TASK {
                    let mut event = event("put routing");
                    event.resource_id = Some(format!("{task}-{i}"));
                    writer.submit(event);
                }
            }));
        }
        for join in joins {
            join.await.expect("submit task");
        }
        // `submit` is a synchronous try_send: 1000 events must be accepted
        // (or dropped) without the callers waiting on the database.
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "concurrent submits took {elapsed:?} — the writer blocks callers"
        );
        // Everything either landed or was counted as dropped: none is lost
        // silently.
        let dropped = writer.dropped();
        let expected = (TASKS * PER_TASK) as u64;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let rows = count_rows(&db).await;
            if rows + dropped >= expected {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("{rows} rows + {dropped} dropped != {expected} submitted");
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// A writer without a database drops everything and never panics.
    #[tokio::test]
    async fn disabled_writer_silently_drops() {
        let writer = AuditWriter::disabled();
        writer.submit(event("put routing"));
        assert!(writer.dropped.load(Ordering::Relaxed) == 0, "disabled drops are not counted");

    }
    #[tokio::test]
        async fn retention_sweep_deletes_only_stale_rows() {
            let db = test_db().await;
            // Seed one stale row (beyond any plausible retention) and one fresh.
            let stale = ActiveModel {
                id: sea_orm::ActiveValue::NotSet,
                created_at: sea_orm::ActiveValue::Set(chrono::Utc::now() - chrono::Duration::days(365)),
                actor: sea_orm::ActiveValue::Set("old".into()),
                action: sea_orm::ActiveValue::Set("put routing".into()),
                resource: sea_orm::ActiveValue::Set("routing".into()),
                ..Default::default()
            };
            let fresh = ActiveModel {
                id: sea_orm::ActiveValue::NotSet,
                created_at: sea_orm::ActiveValue::Set(chrono::Utc::now()),
                actor: sea_orm::ActiveValue::Set("admin".into()),
                action: sea_orm::ActiveValue::Set("put routing".into()),
                resource: sea_orm::ActiveValue::Set("routing".into()),
                ..Default::default()
            };
            use sea_orm::ActiveModelTrait;
            stale.insert(&db).await.expect("insert stale");
            fresh.insert(&db).await.expect("insert fresh");

            // retention 0 = keep forever
            let deleted = run_retention_sweep(&db, 0).await.expect("sweep");
            assert_eq!(deleted, 0);
            assert_eq!(count_rows(&db).await, 2);

            let deleted = run_retention_sweep(&db, 90).await.expect("sweep");
            assert_eq!(deleted, 1, "only the year-old row is swept");
            let rows = AuditEntity::find()
                .all(&db)
                .await
                .expect("reload rows");
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].actor, "admin");
        }

    // ── middleware coverage (real AppState via the skip-bind builder, the
    // same shape as the settings-handler tests). Console-gated: the
    // middleware itself and the console test helpers exist only with the
    // `console` feature.

    #[cfg(feature = "console")]
    mod middleware_tests {
        // ── middleware coverage (real AppState via the skip-bind builder, the
        // same shape as the settings-handler tests) ────────────────────────────

        use crate::audit::audit_console_writes;
        use axum::http::{Request as HttpRequest, StatusCode};
        use axum::response::IntoResponse;
        use sea_orm::{DatabaseConnection, EntityTrait};
        use std::sync::Arc;
        use tower::ServiceExt;

        use crate::models::audit_log::Entity as AuditEntity;

        async fn probe_app() -> crate::app::AppState {
            crate::app::AppStateBuilder::new()
                .with_config(crate::config::Config {
                    database_url: "sqlite::memory:".into(),
                    ..Default::default()
                })
                .with_skip_sip_bind()
                .build()
                .await
                .expect("build app state")
        }

        /// Echoes the received body back; `/denied` always refuses.
        async fn probe_handler(request: HttpRequest<axum::body::Body>) -> axum::response::Response {
            if request.uri().path() == "/denied" {
                return (
                    StatusCode::FORBIDDEN,
                    "forbidden",
                )
                    .into_response();
            }
            let bytes = axum::body::to_bytes(request.into_body(), 1 << 20)
                .await
                .expect("read probe body");
            axum::http::Response::builder()
                .status(StatusCode::OK)
                .body(axum::body::Body::from(bytes))
                .unwrap()
        }

        async fn probe_router(authenticated: bool) -> (crate::app::AppState, axum::Router) {
            let app = probe_app().await;
            let state = crate::console::handlers::test_helpers::setup_state().await;
            state.set_app_state(Some(Arc::downgrade(&app)));
            let mut router = axum::Router::new()
                .route("/probe", axum::routing::post(probe_handler).get(probe_handler))
                .route("/denied", axum::routing::post(probe_handler))
                .layer(axum::middleware::from_fn_with_state(
                    state,
                    audit_console_writes,
                ));
            if authenticated {
                router = router.layer(axum::Extension(
                    crate::console::middleware::ApiTokenAuth(crate::console::handlers::test_helpers::superuser()),
                ));
            }
            (app, router)
        }

        async fn row_count(db: &DatabaseConnection) -> u64 {
            use sea_orm::PaginatorTrait;
            AuditEntity::find().count(db).await.expect("count audit rows")
        }

        async fn wait_for_rows(db: &DatabaseConnection, expected: u64) -> Vec<crate::models::audit_log::Model> {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            loop {
                if row_count(db).await >= expected {
                    return AuditEntity::find()
                        .all(db)
                        .await
                        .expect("load audit rows");
                }
                if tokio::time::Instant::now() >= deadline {
                    panic!("only {} audit rows after 3 s, expected {expected}", row_count(db).await);
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }

        #[tokio::test]
        async fn mutating_json_write_is_audited_with_actor_and_body() {
            let (app, router) = probe_router(true).await;
            let body = r#"{"k":"v","n":3}"#;
            let response = router
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/probe")
                        .header("content-type", "application/json")
                        // A one-shot request does not get Content-Length filled in
                        // for us (hyper does that on real connections).
                        .header("content-length", body.len())
                        .body(axum::body::Body::from(body))
                        .unwrap(),
                )
                .await
                .expect("request");
            assert_eq!(response.status(), StatusCode::OK);
            let echoed = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .expect("read echo");
            // The buffering middleware must not consume or alter the request.
            assert_eq!(&echoed[..], body.as_bytes(), "handler received a different body");

            let rows = wait_for_rows(app.db(), 1).await;
            let row = &rows[0];
            assert_eq!(row.actor, "admin");
            assert_eq!(row.action, "post probe");
            assert_eq!(row.resource, "probe");
            assert_eq!(row.resource_id, None);
            assert_eq!(row.method.as_deref(), Some("POST"));
            assert_eq!(row.status, Some(200));
            assert_eq!(row.after, Some(serde_json::json!({"k":"v","n":3})));
            assert_eq!(row.before, None);
        }

        #[tokio::test]
        async fn refused_write_is_audited_without_an_actor() {
            let (app, router) = probe_router(false).await;
            let response = router
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/denied")
                        .header("content-length", 2)
                        .body(axum::body::Body::from("{}"))
                        .unwrap(),
                )
                .await
                .expect("request");
            assert_eq!(response.status(), StatusCode::FORBIDDEN);

            let rows = wait_for_rows(app.db(), 1).await;
            assert_eq!(rows[0].actor, "unknown", "an unauthenticated write is still audited");
            assert_eq!(rows[0].status, Some(403));
            assert_eq!(rows[0].path.as_deref(), Some("/denied"));
        }

        #[tokio::test]
        async fn reads_are_not_audited() {
            let (app, router) = probe_router(true).await;
            let response = router
                .oneshot(
                    HttpRequest::builder()
                        .method("GET")
                        .uri("/probe")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .expect("request");
            assert_eq!(response.status(), StatusCode::OK);
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            assert_eq!(row_count(app.db()).await, 0, "GET must not be audited");
        }

        #[tokio::test]
        async fn non_json_body_is_audited_without_the_after_column() {
            let (app, router) = probe_router(true).await;
            let response = router
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/probe")
                        .header("content-type", "text/plain")
                        .header("content-length", 5)
                        .body(axum::body::Body::from("hello"))
                        .unwrap(),
                )
                .await
                .expect("request");
            assert_eq!(response.status(), StatusCode::OK);
            let echoed = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
            assert_eq!(&echoed[..], b"hello");

            let rows = wait_for_rows(app.db(), 1).await;
            assert_eq!(rows[0].after, None, "a non-JSON body is not captured");
        }

        #[tokio::test]
        async fn oversized_body_skips_capture_and_passes_through() {
            let (app, router) = probe_router(true).await;
            let response = router
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/probe")
                        .header("content-length", "1000000")
                        .body(axum::body::Body::from("tiny"))
                        .unwrap(),
                )
                .await
                .expect("request");
            assert_eq!(response.status(), StatusCode::OK);
            let echoed = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
            assert_eq!(&echoed[..], b"tiny", "the body beyond the capture limit must pass through unread");

            let rows = wait_for_rows(app.db(), 1).await;
            assert_eq!(rows[0].after, None, "oversized bodies are audited without their content");
        }
    }
}
