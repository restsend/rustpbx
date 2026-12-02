use crate::config::LocatorWebhookConfig;
use crate::rwi::gateway::EventCacheEntry;
use anyhow::anyhow;
use serde_json::json;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

/// Default buffer size for the broadcast channel between gateway and webhook
/// handler. Overridable via [proxy] rwi_webhook_channel_size.
pub const WEBHOOK_CHANNEL_SIZE: usize = 512;

struct RwiWebhookSender {
    url: String,
    headers: std::collections::HashMap<String, String>,
    allowed_events: Vec<String>,
    client: reqwest::Client,
    retries: u32,
    track_queue_latency: bool,
    require_event_ack: bool,
}

impl RwiWebhookSender {
    fn new(config: LocatorWebhookConfig) -> Self {
        let timeout = std::time::Duration::from_millis(config.timeout_ms.unwrap_or(5000));
        Self {
            url: config.url.trim().to_string(),
            headers: config.headers.unwrap_or_default(),
            allowed_events: config.events,
            client: crate::http_util::build_keepalive_client(Some(timeout), None)
                .unwrap_or_else(|_| reqwest::Client::new()),
            retries: config.retries.unwrap_or(0),
            track_queue_latency: config.track_queue_latency.unwrap_or(false),
            require_event_ack: config.require_event_ack.unwrap_or(false),
        }
    }

    fn accepts_event(&self, event_type: &str) -> bool {
        self.allowed_events.is_empty() || self.allowed_events.iter().any(|e| e == event_type)
    }

    /// Deliver the payload to the configured webhook URL, returning a record
    /// describing the call (url, status code, latency) for structured logging.
    /// The request is sent directly (rather than via
    /// `http_util::execute_request`) so that the HTTP status code is captured
    /// for *every* response — including non-2xx — which is essential for
    /// observability. `body` is the pre-serialized payload; it is echoed into
    /// the record verbatim (never truncated) so log lines carry the complete
    /// event as a compensation record, and reused across retries so every
    /// attempt is byte-identical.
    async fn send_payload(
        &self,
        payload: &serde_json::Value,
        body: &str,
        event_type: &'static str,
    ) -> Result<WebhookCallRecord, anyhow::Error> {
        // Attempts = 1 + retries. A retryable outcome is a transport error,
        // a 5xx, or a 429; other 4xx are permanent and return immediately.
        // Backoff doubles from 200 ms. Each attempt is bounded by the
        // client's request timeout (`timeout_ms`, default 5 s).
        let attempts = self.retries.min(MAX_PUSH_RETRIES) as usize + 1;
        let mut attempt: usize = 0;
        loop {
            attempt += 1;
            match self.send_once(payload, body).await {
                Ok(record) => {
                    let status = record.status_code.unwrap_or(0);
                    let retryable = status == 429 || status >= 500;
                    if attempt >= attempts || !retryable {
                        return Ok(record);
                    }
                    warn!(
                        url = %self.url,
                        attempt,
                        attempts,
                        status_code = status,
                        "RWI webhook push failed, retrying"
                    );
                }
                Err(e) => {
                    if attempt >= attempts {
                        return Err(e);
                    }
                    warn!(
                        url = %self.url,
                        attempt,
                        attempts,
                        error = %e,
                        "RWI webhook push errored, retrying"
                    );
                }
            }
            metrics::counter!(
                "rwi_events_push_retries_total",
                "event_type" => event_type
            )
            .increment(1);
            let backoff = PUSH_RETRY_BACKOFF_MS.saturating_mul(1 << (attempt - 1).min(5));
            tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
        }
    }

    async fn send_once(
        &self,
        payload: &serde_json::Value,
        body: &str,
    ) -> Result<WebhookCallRecord, anyhow::Error> {
        let start = std::time::Instant::now();
        let mut req = self.client.post(&self.url).json(payload);
        for (key, value) in &self.headers {
            req = req.header(key, value);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| anyhow!("HTTP request failed: {}", e))?;
        let status_code = resp.status().as_u16();
        // Event-specific receipt (standard-web contract): a receiver that
        // durably applied the event echoes its id back in the JSON response
        // body as `{"event_ack": "<event_id>"}`. Exactly one matching value
        // counts; a body that is not JSON (or names another event) does not.
        let ack_body = resp.text().await.unwrap_or_default();
        let acknowledged = payload["event_id"].as_str().is_some_and(|event_id| {
            serde_json::from_str::<serde_json::Value>(&ack_body)
                .ok()
                .and_then(|ack| {
                    ack.get("event_ack")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .is_some_and(|ack| ack == event_id)
        });
        Ok(WebhookCallRecord {
            url: self.url.clone(),
            status_code: Some(status_code),
            acknowledged,
            latency_ms: start.elapsed().as_millis() as u64,
            body: body.to_string(),
        })
    }
}

/// Hard cap on configured webhook push retries (protects the dedicated
/// runtime's queue from unbounded redelivery backlogs).
const MAX_PUSH_RETRIES: u32 = 5;
/// Base backoff between webhook push retries (doubles per attempt).
const PUSH_RETRY_BACKOFF_MS: u64 = 200;

/// Captured metadata for a single webhook delivery attempt, used for
/// structured observability logging. `body` carries the *complete* request
/// payload — never truncated — so the sender-side log can serve as a
/// compensation record when the receiver misses an event.
#[derive(Debug, Clone)]
pub struct WebhookCallRecord {
    pub url: String,
    pub status_code: Option<u16>,
    /// The receiver echoed this event's id back as `event_ack` in the JSON
    /// response body (event-specific receipt). Meaningful only when the
    /// delivery actually requires one (a `WebhookDelivery` on the entry and
    /// `require_event_ack` enabled).
    pub(crate) acknowledged: bool,
    pub latency_ms: u64,
    pub body: String,
}

/// Start the RWI webhook handler background task.
///
/// Returns a `broadcast::Sender` that the gateway can use to send events.
pub fn start_rwi_webhook_handler(
    config: LocatorWebhookConfig,
    channel_size: usize,
) -> broadcast::Sender<EventCacheEntry> {
    let (tx, rx) = broadcast::channel(channel_size.max(1));
    spawn_queue_metrics(tx.clone(), channel_size.max(1));
    crate::utils::rwi_webhook_spawn(run_rwi_webhook_handler(config, rx));
    tx
}

/// (Re)start the RWI webhook handler with a new configuration, e.g. after a
/// hot-reload of `[rwi_webhook]`.
///
/// A fresh broadcast channel + handler task is created and installed on the
/// gateway. Replacing the previous sender drops the only strong reference to
/// the old channel, so the old handler drains any buffered events and then
/// exits on `RecvError::Closed` — no in-flight event is lost across the swap.
/// Passing `None` stops delivery (`[rwi_webhook]` removed from the config).
pub fn restart_rwi_webhook_handler(
    gateway: &crate::rwi::RwiGatewayRef,
    config: Option<LocatorWebhookConfig>,
) {
    let mut gw = gateway.write();
    match config {
        Some(cfg) => {
            info!(url = %cfg.url, "RWI webhook handler (re)starting");
            let tx = start_rwi_webhook_handler(cfg, WEBHOOK_CHANNEL_SIZE);
            gw.set_webhook_tx(tx);
        }
        None => {
            info!("RWI webhook handler stopping ([rwi_webhook] removed)");
            gw.remove_webhook_tx();
        }
    }
}

/// Periodically export RWI webhook queue depth gauges: the channel's
/// capacity and the number of events currently queued (produced but not
/// yet seen by the handler). Slow-router backpressure shows up here as
/// `current` climbing toward `size`.
fn spawn_queue_metrics(tx: broadcast::Sender<EventCacheEntry>, size: usize) {
    crate::utils::rwi_webhook_spawn(async move {
        metrics::gauge!("rwi_event_queue_size").set(size as f64);
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await; // skip the immediate first tick
        loop {
            metrics::gauge!("rwi_event_queue_current").set(tx.len() as f64);
            interval.tick().await;
        }
    });
}

async fn run_rwi_webhook_handler(
    config: LocatorWebhookConfig,
    mut rx: broadcast::Receiver<EventCacheEntry>,
) {
    let sender = RwiWebhookSender::new(config);
    debug!("RWI webhook handler started for {}", sender.url);

    // Consecutive transport-failure counter — used only to log a single
    // "recovered" line when delivery succeeds again after an outage.
    let mut consecutive_send_failures: u32 = 0;

    loop {
        let entry = match rx.recv().await {
            Ok(entry) => {
                // Opt-in queueing latency: enqueued (gateway dispatch) ->
                // dequeued here. Excludes the HTTP push itself; a slow router
                // does NOT inflate this — queue wait does.
                if sender.track_queue_latency {
                    let queued =
                        (chrono::Utc::now() - entry.cached_at).num_milliseconds() as f64 / 1000.0;
                    metrics::histogram!(
                        "rwi_event_queue_latency_seconds",
                        "event_type" => entry.event.event_type
                    )
                    .record(queued);
                }
                entry
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                warn!("RWI webhook lagged, missed {} events", n);
                metrics::counter!("rwi_events_dropped_total").increment(n as u64);
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => {
                break;
            }
        };

        // No sender-side dedup: every produced event is delivered, including
        // same-type bursts emitted back-to-back (e.g. the flow-end
        // `ivr_step_trace` sequence: terminal step + `session_end`). A
        // microsecond-resolution `(call_id, cached_at, event_type)` key used
        // to collapse such bursts and silently drop the tail — the flow's
        // `end` marker never reached webhook consumers. Receivers dedupe
        // redeliveries via the envelope's `event_id` idempotency key.

        // Determine the RWI event type name and flat value from the enum variant.
        // The nested `event` object carries the flat RWI payload without its
        // `event_type` key — the envelope's top-level `event_type` is the
        // single source of truth, so receivers don't see it twice.
        let event_type = entry.event.event_type;
        let mut event_value = entry.event.payload;
        if let Some(obj) = event_value.as_object_mut() {
            obj.remove("event_type");
        }

        // Apply event type filter if configured.
        if !sender.accepts_event(event_type) {
            if let Some(delivery) = &entry.delivery {
                delivery.complete(false);
            }
            continue;
        }

        // The confirmed event name and ACK requirement are one receiver
        // contract: only a `WebhookDelivery` entry under `require_event_ack`
        // switches the wire type and demands the event-specific receipt.
        let confirmed = entry
            .delivery
            .as_ref()
            .filter(|_| sender.require_event_ack);
        let wire_event_type = confirmed.map_or(event_type, |delivery| delivery.wire_event_type);
        let payload = json!({
            "rwi": "1.0",
            // Idempotency key: re-sent unchanged on every retry attempt so
            // receivers can dedupe redeliveries. A delivery pins the
            // caller-provided event id regardless of the ACK gate — only
            // the receipt DEMAND is gated by require_event_ack.
            "event_id": entry
                .delivery
                .as_ref()
                .map(|delivery| delivery.event_id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            "timestamp": crate::utils::rfc3339_local(entry.cached_at),
            "call_id": entry.call_id,
            "event_type": wire_event_type,
            "event": event_value,
        });
        // Serialize once and reuse the exact bytes for every attempt and log
        // line. The body is never truncated: the full payload in the log
        // serves as a compensation record when the receiver misses an event.
        let body = payload.to_string();

        match sender.send_payload(&payload, &body, event_type).await {
            Ok(record) => {
                let http_success = record
                    .status_code
                    .map(|c| (200..300).contains(&c))
                    .unwrap_or(false);
                let success = http_success && (confirmed.is_none() || record.acknowledged);
                if let Some(delivery) = &entry.delivery {
                    delivery.complete(success);
                }
                let call_id = if entry.call_id.is_empty() {
                    "-"
                } else {
                    entry.call_id.as_str()
                };
                if success {
                    if consecutive_send_failures > 0 {
                        info!(
                            url = %record.url,
                            consecutive_failures = consecutive_send_failures,
                            "RWI webhook delivery recovered"
                        );
                    }
                    consecutive_send_failures = 0;
                    metrics::counter!("rwi_events_pushed_total", "event_type" => event_type)
                        .increment(1);
                    info!(
                        url = %record.url,
                        event_type,
                        call_id,
                        status_code = record.status_code.unwrap_or(0),
                        ack_required = confirmed.is_some(),
                        ack_matches = record.acknowledged,
                        latency_ms = record.latency_ms,
                        body = %record.body,
                        "RWI webhook delivered"
                    );
                } else {
                    consecutive_send_failures += 1;
                    metrics::counter!(
                        "rwi_events_push_failed_total",
                        "event_type" => event_type
                    )
                    .increment(1);
                    warn!(
                        url = %record.url,
                        event_type,
                        call_id,
                        status_code = record.status_code.unwrap_or(0),
                        ack_required = confirmed.is_some(),
                        ack_matches = record.acknowledged,
                        latency_ms = record.latency_ms,
                        body = %record.body,
                        "RWI webhook delivery failed"
                    );
                }
            }
            Err(e) => {
                if let Some(delivery) = &entry.delivery {
                    delivery.complete(false);
                }
                consecutive_send_failures += 1;
                metrics::counter!(
                    "rwi_events_push_failed_total",
                    "event_type" => event_type
                )
                .increment(1);
                // INFO with the full request body: when the receiver is
                // down this log is the only place to see which events
                // (and payloads) were generated. The body is never
                // truncated, so the log doubles as a compensation record.
                info!(
                    url = %sender.url,
                    event_type,
                    call_id = %entry.call_id,
                    body = %body,
                    error = %e,
                    "RWI webhook send failed"
                );
            }
        }
    }
}

/// Send a test RWI event to a webhook URL.
pub async fn send_test_event(
    url: &str,
    headers: Option<&std::collections::HashMap<String, String>>,
) -> Result<(), anyhow::Error> {
    let sender = RwiWebhookSender::new(LocatorWebhookConfig {
        url: url.to_string(),
        events: Vec::new(),
        headers: headers.cloned(),
        timeout_ms: Some(5000),
        retries: Some(2),
        track_queue_latency: None,
        require_event_ack: None,
    });
    let test_payload = json!({
        "rwi": "1.0",
        "timestamp": crate::utils::rfc3339_local(chrono::Utc::now()),
        "call_id": "test-call-id",
        "event_type": "test",
        "event": {
            "test": {
                "message": "RustPBX RWI webhook test"
            }
        }
    });

    let body = test_payload.to_string();
    sender
        .send_payload(&test_payload, &body, "test")
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct TestHttpServer {
        port: u16,
        received: Arc<Mutex<Vec<serde_json::Value>>>,
    }
    impl TestHttpServer {
        async fn start() -> Self {
            let received: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
            let rc = received.clone();
            let app = axum::Router::new().route(
                "/hook",
                axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    rc.lock().unwrap().push(body);
                    async { axum::Json(serde_json::json!({"status":"ok"})) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            crate::utils::spawn(async move {
                axum::serve(listener, app).await.ok();
            });
            Self { port, received }
        }
        fn url(&self) -> String {
            format!("http://127.0.0.1:{}/hook", self.port)
        }
    }

    async fn wait_for_events(received: &Arc<Mutex<Vec<serde_json::Value>>>, min: usize, ms: u64) {
        let start = std::time::Instant::now();
        loop {
            if received.lock().unwrap().len() >= min {
                return;
            }
            if start.elapsed() > Duration::from_millis(ms) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn test_webhook_receives_call_ringing() {
        let server = TestHttpServer::start().await;
        let config = LocatorWebhookConfig {
            url: server.url(),
            events: vec![],
            headers: None,
            timeout_ms: Some(5000),
            retries: Some(2),
            track_queue_latency: None,
            require_event_ack: None,
        };
        let tx = start_rwi_webhook_handler(config, WEBHOOK_CHANNEL_SIZE);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let entry = EventCacheEntry {
            delivery: None,
            cached_at: chrono::Utc::now(),
            call_id: "c1".into(),
            event: crate::rwi::event::RwiEvent::from_spec(
                &crate::rwi::CallRinging {
                    leg_id: None,
                    call_id: "c1".into(),
                    early_media: true,
                        agent_id: None,
                        agent_name: None,
                    leg_role: None,
},
                None,
            ),
        };
        tx.send(entry).ok();
        wait_for_events(&server.received, 1, 2000).await;
        let body = &server.received.lock().unwrap()[0];
        assert_eq!(body["event_type"], "call_ringing");
        assert_eq!(
            body["event"]["early_media"].as_bool(),
            Some(true),
            "call_ringing must carry the early_media flag through the webhook"
        );
        // Envelope timestamp is a fully-qualified RFC 3339 string in the
        // server's local timezone (e.g. `+08:00`), not a Unix epoch number.
        let ts = body["timestamp"]
            .as_str()
            .expect("envelope timestamp must serialize as a string");
        chrono::DateTime::parse_from_rfc3339(ts)
            .unwrap_or_else(|e| panic!("envelope timestamp {ts:?} is not RFC3339: {e}"));
    }

    /// Hot-reload regression: `restart_rwi_webhook_handler` must re-target
    /// event delivery to the new endpoint without touching the old one, and
    /// `None` (config section removed) must stop delivery entirely.
    #[tokio::test]
    async fn test_restart_rwi_webhook_handler_retargets_and_stops_delivery() {
        let server_a = TestHttpServer::start().await;
        let server_b = TestHttpServer::start().await;
        let gateway: crate::rwi::RwiGatewayRef =
            std::sync::Arc::new(parking_lot::RwLock::new(crate::rwi::RwiGateway::new()));
        let mk_config = |url: String| LocatorWebhookConfig {
            url,
            events: vec![],
            headers: None,
            timeout_ms: Some(5000),
            retries: None,
            track_queue_latency: None,
            require_event_ack: None,
        };

        restart_rwi_webhook_handler(&gateway, Some(mk_config(server_a.url())));
        tokio::time::sleep(Duration::from_millis(50)).await;
        restart_rwi_webhook_handler(&gateway, Some(mk_config(server_b.url())));
        tokio::time::sleep(Duration::from_millis(50)).await;

        gateway.read().broadcast(&crate::rwi::CallAnswered {
            leg_id: None,
            call_id: "swap-1".into(),
            leg_role: None,
            });
        wait_for_events(&server_b.received, 1, 2000).await;
        assert!(
            server_a.received.lock().unwrap().is_empty(),
            "the old endpoint must not receive events after the restart"
        );

        restart_rwi_webhook_handler(&gateway, None);
        tokio::time::sleep(Duration::from_millis(50)).await;
        gateway.read().broadcast(&crate::rwi::CallAnswered {
            leg_id: None,
            call_id: "swap-2".into(),
            leg_role: None,
            });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            server_b.received.lock().unwrap().len(),
            1,
            "no further delivery after [rwi_webhook] removal"
        );
    }

    /// Regression canary (2026-10: sender-side dedup REMOVED): a same-type
    /// burst sharing one microsecond `cached_at` — exactly what the step-IVR
    /// executor emits at flow end (terminal step trace + `session_end` trace,
    /// back-to-back with no await) — must ALL be delivered. The former
    /// `(call_id, cached_at, event_type)` dedup key collapsed such bursts and
    /// silently dropped every event after the first, so webhook consumers
    /// never saw the flow's `end` marker.
    #[tokio::test]
    async fn test_webhook_same_type_burst_all_delivered() {
        let server = TestHttpServer::start().await;
        let config = LocatorWebhookConfig {
            url: server.url(),
            events: vec![],
            headers: None,
            timeout_ms: Some(5000),
            retries: None,
            track_queue_latency: None,
            require_event_ack: None,
        };
        let tx = start_rwi_webhook_handler(config, WEBHOOK_CHANNEL_SIZE);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let ts = chrono::Utc::now();
        // Three `ivr_step_trace` events for one call, same microsecond,
        // differing only in payload (as real flow-end traces do).
        let mk_trace = |trigger: &str| EventCacheEntry {
            delivery: None,
            cached_at: ts,
            call_id: "burst-call".into(),
            event: crate::rwi::event::RwiEvent {
                event_type: "ivr_step_trace",
                kind: Default::default(),
                meta: Default::default(),
                call_id: Some("burst-call".into()),
                payload: serde_json::json!({
                    "event_type": "ivr_step_trace",
                    "call_id": "burst-call",
                    "trigger": { "type": trigger },
                    "step_end_time": "2026-10-14T00:00:00+00:00",
                }),
            },
        };
        tx.send(mk_trace("session_start")).ok();
        tx.send(mk_trace("audio_complete")).ok();
        tx.send(mk_trace("session_end")).ok();

        wait_for_events(&server.received, 3, 2000).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let received = server.received.lock().unwrap();
        let triggers: Vec<&str> = received
            .iter()
            .map(|b| b["event"]["trigger"]["type"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            triggers.len(),
            3,
            "same-type same-microsecond burst must be fully delivered"
        );
        for expected in ["session_start", "audio_complete", "session_end"] {
            assert!(
                triggers.contains(&expected),
                "burst member trigger={expected} must be delivered, got {triggers:?}"
            );
        }
    }

    /// No sender-side dedup at all: even a byte-identical redelivery is
    /// delivered again. Receivers own dedup via the `event_id` idempotency
    /// key — the sender must never silently drop produced events.
    #[tokio::test]
    async fn test_webhook_identical_redelivery_still_delivered() {
        let server = TestHttpServer::start().await;
        let config = LocatorWebhookConfig {
            url: server.url(),
            events: vec![],
            headers: None,
            timeout_ms: Some(5000),
            retries: None,
            track_queue_latency: None,
            require_event_ack: None,
        };
        let tx = start_rwi_webhook_handler(config, WEBHOOK_CHANNEL_SIZE);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let ts = chrono::Utc::now();
        let mk = || EventCacheEntry {
            delivery: None,
            cached_at: ts,
            call_id: "redelivery-call".into(),
            event: crate::rwi::event::RwiEvent::from_spec(
                &crate::rwi::CallRinging {
                    leg_id: None,
                    call_id: "redelivery-call".into(),
                    early_media: false,
                    agent_id: None,
                    agent_name: None,
                    leg_role: None,
                },
                None,
            ),
        };
        tx.send(mk()).ok();
        tx.send(mk()).ok();

        wait_for_events(&server.received, 2, 2000).await;
        let count = server.received.lock().unwrap().len();
        assert_eq!(
            count, 2,
            "identical redelivery must NOT be dropped sender-side"
        );
    }

    /// Regression: agent status, recording metadata, and recording finalization
    /// events must all be deliverable through the RWI webhook — the ones most
    /// commonly missing from a stale `events` allow-list.
    #[tokio::test]
    async fn test_webhook_receives_agent_and_recording_events() {
        let server = TestHttpServer::start().await;
        let config = LocatorWebhookConfig {
            url: server.url(),
            events: vec![],
            headers: None,
            timeout_ms: Some(5000),
            retries: Some(2),
            track_queue_latency: None,
            require_event_ack: None,
        };
        let tx = start_rwi_webhook_handler(config, WEBHOOK_CHANNEL_SIZE);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let now = chrono::Utc::now();

        // agent_state_changed: broadcast-style event (empty call_id).
        let agent_entry = EventCacheEntry {
            delivery: None,
            cached_at: now,
            call_id: String::new(),
            event: crate::rwi::event::RwiEvent {
                event_type: "agent_state_changed",
                kind: Default::default(),
                meta: Default::default(),
                call_id: None,
                payload: serde_json::json!({
                    "event_type": "agent_state_changed",
                    "agent_id": "agent-1",
                    "from_status": "offline",
                    "to_status": "idle",
                }),
            },
        };
        // recording_metadata_available: carries the download URL after upload.
        let rec_meta_entry = EventCacheEntry {
            delivery: None,
            cached_at: now + chrono::Duration::milliseconds(1),
            call_id: "call-1".into(),
            event: crate::rwi::event::RwiEvent {
                event_type: "recording_metadata_available",
                kind: Default::default(),
                meta: Default::default(),
                call_id: Some("call-1".into()),
                payload: serde_json::json!({
                    "event_type": "recording_metadata_available",
                    "call_id": "call-1",
                    "metadata": { "download_url": "https://example.com/rec.wav" },
                }),
            },
        };
        // record_end: recording finalization (url/duration/file_size).
        let record_end_entry = EventCacheEntry {
            delivery: None,
            cached_at: now + chrono::Duration::milliseconds(2),
            call_id: "call-1".into(),
            event: crate::rwi::event::RwiEvent {
                event_type: "record_end",
                kind: Default::default(),
                meta: Default::default(),
                call_id: Some("call-1".into()),
                payload: serde_json::json!({
                    "event_type": "record_end",
                    "call_id": "call-1",
                    "url": "https://example.com/rec.wav",
                    "duration_secs": 12,
                    "file_size": 1024,
                }),
            },
        };

        tx.send(agent_entry).ok();
        tx.send(rec_meta_entry).ok();
        tx.send(record_end_entry).ok();

        wait_for_events(&server.received, 3, 2000).await;

        let received = server.received.lock().unwrap();
        let types: Vec<String> = received
            .iter()
            .map(|v| v["event_type"].as_str().unwrap().to_string())
            .collect();
        assert!(
            types.contains(&"agent_state_changed".to_string()),
            "agent_state_changed should be delivered via webhook: {types:?}"
        );
        assert!(
            types.contains(&"recording_metadata_available".to_string()),
            "recording_metadata_available should be delivered via webhook: {types:?}"
        );
        assert!(
            types.contains(&"record_end".to_string()),
            "record_end should be delivered via webhook: {types:?}"
        );

        // Envelope contract: the top-level `event_type` is the single source
        // of truth — the nested flat payload must not repeat it.
        for body in received.iter() {
            let event = body["event"].as_object().expect("event object");
            assert!(
                !event.contains_key("event_type"),
                "nested event must not carry event_type: {body}"
            );
            assert!(
                body["event_type"].is_string(),
                "envelope carries event_type"
            );
        }
    }

    /// `send_payload` returns a `WebhookCallRecord` capturing the response
    /// status code and latency, used for structured observability logging.
    #[tokio::test]
    async fn test_send_payload_captures_status_and_latency() {
        let server = TestHttpServer::start().await;
        let sender = RwiWebhookSender::new(LocatorWebhookConfig {
            url: server.url(),
            events: vec![],
            headers: None,
            timeout_ms: Some(5000),
            retries: Some(2),
            track_queue_latency: None,
            require_event_ack: None,
        });

        let payload = json!({"event_type": "test", "call_id": "c1"});
        let body = payload.to_string();
        let record = sender
            .send_payload(&payload, &body, "test")
            .await
            .expect("send ok");

        assert_eq!(record.url, server.url());
        assert_eq!(record.status_code, Some(200));
        assert!(record.latency_ms < 5000, "latency should be bounded");
        assert!(record.body.contains("test"), "body should reflect payload");
        assert_eq!(record.body, body, "body must be the full payload");
    }

    /// Regression (panic fix): payloads whose serialized form exceeds 1024
    /// bytes and contains multi-byte UTF-8 characters (e.g. Chinese) straddling
    /// the old truncation boundary must be handled without panicking. Bodies
    /// are never truncated — the full payload is echoed for log compensation.
    #[tokio::test]
    async fn test_send_payload_handles_large_multibyte_body() {
        let server = TestHttpServer::start().await;
        let sender = RwiWebhookSender::new(LocatorWebhookConfig {
            url: server.url(),
            events: vec![],
            headers: None,
            timeout_ms: Some(5000),
            retries: None,
            track_queue_latency: None,
            require_event_ack: None,
        });

        // 1800 bytes of '请' (3 bytes each): byte 1024 falls inside a char,
        // which panicked the old `&s[..1024]` slice.
        let payload = json!({"event_type": "test", "note": "请".repeat(600)});
        let body = payload.to_string();
        assert!(body.len() > 1024);

        let record = sender
            .send_payload(&payload, &body, "test")
            .await
            .expect("send ok");
        assert_eq!(record.status_code, Some(200));
        assert_eq!(record.body, body, "body must not be truncated");
    }

    /// Non-success responses are still captured (status code recorded) so the
    /// dispatch loop can log them at warn.
    #[tokio::test]
    async fn test_send_payload_captures_non_success_status() {
        let app = axum::Router::new().route(
            "/hook",
            axum::routing::post(|| async {
                (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom")
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let sender = RwiWebhookSender::new(LocatorWebhookConfig {
            url: format!("http://127.0.0.1:{}/hook", port),
            events: vec![],
            headers: None,
            timeout_ms: Some(5000),
            retries: Some(2),
            track_queue_latency: None,
            require_event_ack: None,
        });

        let payload = json!({"event_type": "test"});
        // send_payload treats any HTTP response as Ok (it only errors on
        // transport failure); the status code is captured in the record.
        let body = payload.to_string();
        let record = sender
            .send_payload(&payload, &body, "test")
            .await
            .expect("http ok");
        assert_eq!(record.status_code, Some(500));
    }

    /// HTTP server that answers `fail_status` for the first `fail_first`
    /// requests, then 200. Records every request body for retry assertions.
    struct RetryTestServer {
        port: u16,
        received: Arc<Mutex<Vec<serde_json::Value>>>,
    }

    impl RetryTestServer {
        async fn start(fail_first: u32, fail_status: axum::http::StatusCode) -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            let received: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
            let rc = received.clone();
            let counter = Arc::new(AtomicU32::new(0));
            let app = axum::Router::new().route(
                "/hook",
                axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let rc = rc.clone();
                    let counter = counter.clone();
                    async move {
                        let n = counter.fetch_add(1, Ordering::SeqCst);
                        rc.lock().unwrap().push(body);
                        if n < fail_first {
                            (
                                fail_status,
                                axum::Json(serde_json::json!({"status": "error"})),
                            )
                        } else {
                            (
                                axum::http::StatusCode::OK,
                                axum::Json(serde_json::json!({"status": "ok"})),
                            )
                        }
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            crate::utils::spawn(async move {
                axum::serve(listener, app).await.ok();
            });
            Self { port, received }
        }

        fn url(&self) -> String {
            format!("http://127.0.0.1:{}/hook", self.port)
        }
    }

    fn retry_test_entry(call_id: &str) -> EventCacheEntry {
        EventCacheEntry {
            delivery: None,
            cached_at: chrono::Utc::now(),
            call_id: call_id.into(),
            event: crate::rwi::event::RwiEvent::from_spec(
                &crate::rwi::CallAnswered {
                    leg_id: None,
                    call_id: call_id.into(),
                    leg_role: None,
},
                None,
            ),
        }
    }

    /// Failed deliveries (retryable statuses: 5xx/429) are retried up to the
    /// configured `retries` count, and every attempt re-sends a
    /// byte-identical payload (stable `event_id`) so receivers can dedupe.
    #[tokio::test]
    async fn test_webhook_retries_until_success_with_identical_payload() {
        let server = RetryTestServer::start(2, axum::http::StatusCode::SERVICE_UNAVAILABLE).await;
        let config = LocatorWebhookConfig {
            url: server.url(),
            events: vec![],
            headers: None,
            timeout_ms: Some(5000),
            retries: Some(3),
            track_queue_latency: None,
            require_event_ack: None,
        };
        let tx = start_rwi_webhook_handler(config, WEBHOOK_CHANNEL_SIZE);
        tokio::time::sleep(Duration::from_millis(50)).await;

        tx.send(retry_test_entry("retry-1")).ok();

        // 2 initial failures + 1 successful retry = 3 requests.
        wait_for_events(&server.received, 3, 5000).await;
        let received = server.received.lock().unwrap();
        assert_eq!(received.len(), 3, "expected exactly 3 delivery attempts");
        assert_eq!(
            received[0], received[1],
            "retry attempts must carry identical payloads"
        );
        assert_eq!(
            received[1], received[2],
            "retry attempts must carry identical payloads"
        );
        assert!(
            received[0].get("event_id").is_some(),
            "payload must carry an event_id idempotency key"
        );
    }

    /// After the initial attempt plus all configured retries fail, the
    /// handler gives up (exactly `1 + retries` requests) and stays alive so
    /// subsequent events are still delivered.
    #[tokio::test]
    async fn test_webhook_gives_up_after_max_retries_and_stays_alive() {
        let server = RetryTestServer::start(u32::MAX, axum::http::StatusCode::BAD_GATEWAY).await;
        let config = LocatorWebhookConfig {
            url: server.url(),
            events: vec![],
            headers: None,
            timeout_ms: Some(5000),
            retries: Some(3),
            track_queue_latency: None,
            require_event_ack: None,
        };
        let tx = start_rwi_webhook_handler(config, WEBHOOK_CHANNEL_SIZE);
        tokio::time::sleep(Duration::from_millis(50)).await;

        tx.send(retry_test_entry("retry-2")).ok();

        // 1 initial attempt + 3 retries = 4 requests.
        wait_for_events(&server.received, 4, 8000).await;
        // No 5th attempt may follow (wait longer than the retry interval).
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(
            server.received.lock().unwrap().len(),
            4,
            "delivery must stop after 1 attempt + 3 retries"
        );

        // The handler loop must still be alive for the next event.
        tx.send(retry_test_entry("retry-3")).ok();
        wait_for_events(&server.received, 5, 8000).await;
        assert!(server.received.lock().unwrap().len() >= 5);
    }

    /// Large multi-byte payloads flow through the whole handler untouched —
    /// end-to-end regression for the UTF-8 char-boundary panic: the receiver
    /// must get the complete, untruncated payload.
    #[tokio::test]
    async fn test_webhook_delivers_large_multibyte_payload_end_to_end() {
        let server = TestHttpServer::start().await;
        let config = LocatorWebhookConfig {
            url: server.url(),
            events: vec![],
            headers: None,
            timeout_ms: Some(5000),
            retries: None,
            track_queue_latency: None,
            require_event_ack: None,
        };
        let tx = start_rwi_webhook_handler(config, WEBHOOK_CHANNEL_SIZE);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let transcript = "请检查录音质量与通话摘要。".repeat(100);
        let entry = EventCacheEntry {
            delivery: None,
            cached_at: chrono::Utc::now(),
            call_id: "call-cn".into(),
            event: crate::rwi::event::RwiEvent {
                event_type: "recording_metadata_available",
                kind: Default::default(),
                meta: Default::default(),
                call_id: Some("call-cn".into()),
                payload: serde_json::json!({
                    "event_type": "recording_metadata_available",
                    "call_id": "call-cn",
                    "metadata": { "transcript": transcript },
                }),
            },
        };
        tx.send(entry).ok();

        wait_for_events(&server.received, 1, 2000).await;
        let body = &server.received.lock().unwrap()[0];
        assert_eq!(
            body["event"]["metadata"]["transcript"], transcript,
            "payload must be delivered in full, without truncation"
        );
    }

    #[tokio::test]
    async fn test_durable_webhook_requires_matching_event_acknowledgement() {
        check_durable_webhook(true).await;
    }

    /// Legacy default: no ACK demanded, plain HTTP 2xx decides, and the wire
    /// event type stays the gateway's own name.
    #[tokio::test]
    async fn test_durable_webhook_keeps_legacy_wire_contract_by_default() {
        check_durable_webhook(false).await;
    }

    async fn check_durable_webhook(require_ack: bool) {
        use axum::http::StatusCode;

        let (outgoing, mut incoming) = tokio::sync::mpsc::unbounded_channel();
        let app = axum::Router::new().route(
            "/hook",
            axum::routing::post(
                move |axum::Json(body): axum::Json<serde_json::Value>| async move {
                    outgoing.send(body["event_type"].clone()).unwrap();
                    let (status, acknowledgement) = match body["event_id"].as_str().unwrap_or("") {
                        "plain-200" => (StatusCode::OK, None),
                        "mismatched" => (StatusCode::OK, Some("another-event")),
                        "failed" => (StatusCode::SERVICE_UNAVAILABLE, Some("failed")),
                        "accepted" => (StatusCode::OK, Some("accepted")),
                        // Legacy mode sends fresh UUID event ids — plain 2xx.
                        _ => (StatusCode::OK, None),
                    };
                    // The event-specific receipt rides the JSON response
                    // body: `{"event_ack": "<event_id>"}` — no custom header.
                    let mut ack = serde_json::Map::new();
                    if let Some(acknowledgement) = acknowledgement {
                        ack.insert(
                            "event_ack".into(),
                            serde_json::Value::String(acknowledgement.to_string()),
                        );
                    }
                    (status, axum::Json(serde_json::Value::Object(ack)))
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut gateway = crate::rwi::RwiGateway::new();
        gateway.set_webhook_tx(start_rwi_webhook_handler(
            LocatorWebhookConfig {
                url,
                events: vec!["call_ringing".into()],
                headers: None,
                timeout_ms: Some(2000),
                retries: None,
                track_queue_latency: None,
                require_event_ack: Some(require_ack),
            },
            WEBHOOK_CHANNEL_SIZE,
        ));

        // (event_id, expected receipt) — under require_event_ack only the
        // exact event-specific receipt on a 2xx resolves true; legacy mode
        // keeps plain 2xx semantics and never renames the wire type.
        let cases: &[(&str, bool, &str)] = if require_ack {
            &[
                ("plain-200", false, "confirmed_call_ringing"),
                ("mismatched", false, "confirmed_call_ringing"),
                ("failed", false, "confirmed_call_ringing"),
                ("accepted", true, "confirmed_call_ringing"),
            ]
        } else {
            &[
                ("plain-200", true, "call_ringing"),
                ("mismatched", true, "call_ringing"),
                ("failed", false, "call_ringing"),
                ("accepted", true, "call_ringing"),
            ]
        };
        for (event_id, accepted, wire_type) in cases {
            let receipt = gateway
                .enqueue_confirmed_webhook(
                    crate::rwi::RwiEvent::from_spec(
                        &crate::rwi::CallRinging {
                            leg_id: None,
                            call_id: "call-ack".into(),
                            leg_role: None,
                            agent_id: None,
                            agent_name: None,
                            early_media: false,
                        },
                        None,
                    ),
                    event_id.to_string(),
                    "confirmed_call_ringing",
                    chrono::Utc::now(),
                )
                .unwrap();
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(3), receipt)
                    .await
                    .unwrap()
                    .unwrap(),
                *accepted,
                "unexpected receipt for {event_id}"
            );
            assert_eq!(incoming.try_recv().unwrap(), *wire_type);
        }
        server.abort();
    }
}
