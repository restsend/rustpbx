//! Pluggable HTTP access-log rendering seam.
//!
//! The core access middleware collects request/response facts; an embedder
//! supplies a [`HttpLogRenderer`] to decide which lines are written and what
//! they look like (entry/exit records, seconds, route templates, their own
//! field style). Without a renderer the access log keeps its legacy
//! single-line exit format byte-for-byte.
//!
//! Assembly (embedder side):
//! ```ignore
//! let router = create_router_with_access_log(state, Some(Arc::new(MyRenderer)));
//! ```
//! `create_router_with_access_log` layers the template capture middleware
//! (`route_layer` — it runs after routing where `MatchedPath` exists) and an
//! injector that carries the renderer as a request extension. No statics:
//! the renderer is captured from config at router build time.
//!
//! Contract: each returned line must not contain newlines (the middleware
//! drops such elements — records stay single-line for log consumers that
//! read half-lines safely).

use axum::{body::Body, http::Request, middleware::Next, response::Response};
use std::sync::Arc;

/// Facts available when the request enters the access middleware (before the
/// handler, therefore before any auth check — rejected requests are covered).
pub struct RequestFacts<'a> {
    /// 32-hex validated/generated request id; identical on the exit facts.
    pub request_id: &'a str,
    pub method: &'a str,
    /// Raw path + query with sensitive query values already redacted.
    pub uri: &'a str,
    pub client_ip: &'a str,
}

/// Facts available once the handler returned.
pub struct ResponseFacts<'a> {
    pub request_id: &'a str,
    pub method: &'a str,
    pub status: u16,
    pub body_len: &'a str,
    /// Raw elapsed time; the renderer picks the unit/format (seconds, ms…).
    pub cost: std::time::Duration,
    /// Raw path + query with sensitive query values already redacted.
    pub uri: &'a str,
    /// Matched route template (e.g. `/api/cc/agents/{id}`); `None` when the
    /// request never matched a route.
    pub route_template: Option<&'a str>,
}

/// Render the access-log lines for a request. Return an empty `Vec` for a
/// phase to write nothing. Every element is written as its own log record
/// and must not contain newlines.
pub trait HttpLogRenderer: Send + Sync + 'static {
    fn on_request(&self, facts: &RequestFacts<'_>) -> Vec<String>;
    fn on_response(&self, facts: &ResponseFacts<'_>) -> Vec<String>;
}

/// Renderer handle carried as a request extension by the router injector.
#[derive(Clone)]
pub struct AccessLogRenderer(pub Arc<dyn HttpLogRenderer>);

/// Matched route template, stashed on the response by
/// [`capture_route_template`] for the exit phase.
#[derive(Clone)]
pub struct RouteTemplate(pub String);

/// Capture the matched route template onto the response. Mount with
/// `route_layer` so it only runs for matched routes (where `MatchedPath`
/// exists); it runs before handlers, so 401-rejected requests keep their
/// template too.
pub async fn capture_route_template(req: Request<Body>, next: Next) -> Response {
    let matched = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|matched| matched.as_str().to_owned());
    let mut response = next.run(req).await;
    if let Some(template) = matched {
        response.extensions_mut().insert(RouteTemplate(template));
    }
    response
}

/// Emit renderer lines as native records: the standard envelope (timestamp,
/// level, target) from the core formatter, the line content from the
/// renderer. Elements containing newlines are dropped — records stay
/// single-line.
pub(crate) fn emit_rendered_lines(lines: Vec<String>) {
    for line in lines {
        if line.contains('\n') {
            tracing::warn!(
                target: "http.access.renderer",
                dropped_lines = 1,
                "renderer line contained a newline; dropped to keep records single-line"
            );
            continue;
        }
        tracing::info!(target: "http.access.rendered", "{}", line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::StatusCode, middleware, routing::get};
    use tower::ServiceExt;

    #[derive(Clone)]
    struct LineBuf(Arc<parking_lot::Mutex<Vec<u8>>>);
    impl std::io::Write for LineBuf {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct DualRenderer;
    impl HttpLogRenderer for DualRenderer {
        fn on_request(&self, facts: &RequestFacts<'_>) -> Vec<String> {
            vec![format!(
                "entry | {} | {} | {} | request_id={}",
                facts.client_ip, facts.method, facts.uri, facts.request_id
            )]
        }

        fn on_response(&self, facts: &ResponseFacts<'_>) -> Vec<String> {
            vec![format!(
                "exit | {} | {} | {:.6}s | request_id={}",
                facts.status,
                facts.route_template.unwrap_or(facts.uri),
                facts.cost.as_secs_f64(),
                facts.request_id
            )]
        }
    }

    #[tokio::test]
    async fn dual_records_cover_401_with_paired_ids_and_template() {
        // Router shape mirrors create_router_with_access_log: template
        // capture (route_layer) under the access middleware with the
        // renderer extension injected outside.
        let buf = LineBuf(Arc::new(parking_lot::Mutex::new(Vec::new())));
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _capture = tracing::subscriber::set_default(subscriber);

        let renderer: Arc<dyn HttpLogRenderer> = Arc::new(DualRenderer);
        let app = Router::new()
            .route("/api/cc/agents/{id}", get(|| async { (StatusCode::UNAUTHORIZED, "no") }))
            .route_layer(middleware::from_fn(capture_route_template))
            .layer(middleware::from_fn_with_state(
                Arc::new(Vec::<String>::new()),
                crate::handler::middleware::request_log::log_requests,
            ))
            .layer(middleware::from_fn(
                move |mut req: Request<Body>, next: Next| {
                    let renderer = renderer.clone();
                    async move {
                        req.extensions_mut().insert(AccessLogRenderer(renderer));
                        next.run(req).await
                    }
                },
            ));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/cc/agents/1001")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let request_id = response
            .headers()
            .get("x-request-id")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let text = String::from_utf8(buf.0.lock().clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(
            lines[0].contains("entry | 0.0.0.0 | GET | /api/cc/agents/1001 |"),
            "{text}"
        );
        assert!(
            lines[1].contains("exit | 401 | /api/cc/agents/{id} |"),
            "route template on exit: {text}"
        );
        assert!(lines[1].contains("s | "), "cost in seconds: {text}");
        assert!(
            lines[0].contains(&format!("request_id={request_id}"))
                && lines[1].contains(&format!("request_id={request_id}")),
            "ids paired: {text}"
        );
        // Single-line records only.
        assert!(!text.contains("\n\n"), "{text}");
    }

    #[tokio::test]
    async fn handler_logs_carry_request_id_and_children_inherit() {
        use tracing::field::{Field, Visit};
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::registry::LookupSpan;

        #[derive(Default, Clone)]
        struct Captured {
            request_id: Option<String>,
        }

        struct CaptureLayer(Arc<parking_lot::Mutex<Vec<String>>>);
        struct Visitor(Captured);

        impl Visit for Visitor {
            fn record_str(&mut self, field: &Field, value: &str) {
                if field.name() == "request_id" {
                    self.0.request_id = Some(value.to_string());
                }
            }
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.record_str(field, &format!("{value:?}"));
            }
        }

        impl<S> tracing_subscriber::Layer<S> for CaptureLayer
        where
            S: tracing::Subscriber + for<'a> LookupSpan<'a>,
        {
            fn on_new_span(
                &self,
                attrs: &tracing::span::Attributes<'_>,
                id: &tracing::Id,
                ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if attrs.metadata().name() != "http_request" {
                    return;
                }
                let mut visitor = Visitor(Captured::default());
                attrs.record(&mut visitor);
                if let Some(span) = ctx.span(id) {
                    span.extensions_mut().insert(visitor.0);
                }
            }
        }

        let seen: Arc<parking_lot::Mutex<Vec<String>>> = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let seen_for_renderer = seen.clone();
        struct Renderer(Arc<parking_lot::Mutex<Vec<String>>>);
        impl<S, N> tracing_subscriber::fmt::FormatEvent<S, N> for Renderer
        where
            S: tracing::Subscriber + for<'a> LookupSpan<'a>,
            N: for<'writer> tracing_subscriber::fmt::format::FormatFields<'writer> + 'static,
        {
            fn format_event(
                &self,
                ctx: &tracing_subscriber::fmt::FmtContext<'_, S, N>,
                mut writer: tracing_subscriber::fmt::format::Writer<'_>,
                _event: &tracing::Event<'_>,
            ) -> std::fmt::Result {
                let request_id = ctx
                    .parent_span()
                    .and_then(|span| span.extensions().get::<Captured>().map(|c| c.request_id.clone()))
                    .flatten()
                    .unwrap_or_else(|| "-".into());
                self.0.lock().push(request_id);
                writeln!(writer, "handled")
            }
        }

        let buf = LineBuf(Arc::new(parking_lot::Mutex::new(Vec::new())));
        let writer = buf.clone();
        let subscriber = tracing_subscriber::registry()
            .with(CaptureLayer(seen.clone()))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .event_format(Renderer(seen_for_renderer))
                    .with_writer(move || writer.clone()),
            );
        let _capture = tracing::subscriber::set_default(subscriber);

        let app = Router::new()
            .route("/work", get(|| async {
                tracing::info!(target: "rustpbx::test", "handler log inside request");
                let child = crate::utils::spawn(async {
                    tracing::info!(target: "rustpbx::test", "child task log");
                });
                let _ = child.await;
            }))
            .layer(middleware::from_fn_with_state(
                Arc::new(Vec::<String>::new()),
                crate::handler::middleware::request_log::log_requests,
            ));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/work")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let request_id = response
            .headers()
            .get("x-request-id")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let ids = seen.lock().clone();
        // Events inside the request span carry the request_id; the access
        // record itself is emitted after the span closed (no facts → "-").
        let with_facts: Vec<&String> = ids.iter().filter(|id| id.as_str() != "-").collect();
        assert_eq!(with_facts.len(), 2, "handler + child events captured: {ids:?}");
        assert!(
            with_facts
                .iter()
                .all(|id| id.as_str() == request_id.as_str()),
            "32-hex request ids match the response header: {ids:?} vs {request_id}"
        );
    }

    #[tokio::test]
    async fn newline_elements_are_dropped_records_stay_single_line() {
        let buf = LineBuf(Arc::new(parking_lot::Mutex::new(Vec::new())));
        let writer = buf.clone();
        struct BrokenRenderer;
        impl HttpLogRenderer for BrokenRenderer {
            fn on_request(&self, _facts: &RequestFacts<'_>) -> Vec<String> {
                vec!["ok line".into(), "broken\nline".into()]
            }
            fn on_response(&self, _facts: &ResponseFacts<'_>) -> Vec<String> {
                vec![]
            }
        }
        let renderer: Arc<dyn HttpLogRenderer> = Arc::new(BrokenRenderer);
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _capture = tracing::subscriber::set_default(subscriber);
        emit_rendered_lines(BrokenRenderer.on_request(&RequestFacts {
            request_id: "x",
            method: "GET",
            uri: "/",
            client_ip: "0.0.0.0",
        }));
        let text = String::from_utf8(buf.0.lock().clone()).unwrap();
        // The clean record is written; the newline element is dropped (the
        // drop notice is its own record — no embedded-newline record exists).
        assert!(text.contains("ok line"), "{text}");
        assert!(!text.contains("broken"), "{text}");
        assert!(!text.contains("\n\n"), "{text}");
    }
}
