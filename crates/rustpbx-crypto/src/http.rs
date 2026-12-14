//! Built-in cipher backed by a remote encryption service over HTTP.
//!
//! Wire contract (one JSON POST per batch — one round-trip per logical
//! operation, never per field):
//!
//! ```text
//! POST {endpoint}
//! {"op":"enc","scope":"cdr","items":["1001","+8613800138000"]}
//! -> 200 {"items":["e1.cdr.<opaque>","e1.cdr.<opaque>"]}
//!
//! {"op":"dec","scope":"cdr","items":["e1.cdr.<opaque>"]}
//! -> 200 {"items":["1001","+8613800138000"]}
//! ```
//!
//! Key material, algorithms and envelope payload format live entirely on the
//! service side; this client only owns the `e1.<tag>.` envelope gate (see
//! [`is_envelope_for`]) and the availability policies:
//!
//! * `encode_many` fails on transport/shape errors — the caller decides the
//!   fallback (CDR rows degrade to plaintext, config saves fail closed).
//! * `decode_many` never fails — undecryptable values pass through unchanged
//!   with a warning.

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{CipherScope, FieldCipher, ENVELOPE_PREFIX, is_envelope_for};

/// `[cipher.http]` section: endpoint of the remote encryption service.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CipherHttpConfig {
    pub endpoint: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_timeout_ms() -> u64 {
    2000
}

impl CipherHttpConfig {
    pub(crate) fn build_client(&self) -> anyhow::Result<reqwest::Client> {
        Ok(reqwest::Client::builder()
            .timeout(Duration::from_millis(self.timeout_ms.max(1)))
            .build()?)
    }
}

#[derive(Serialize)]
struct WireRequest<'a> {
    op: &'static str,
    scope: &'static str,
    items: &'a [String],
}

#[derive(Deserialize)]
struct WireResponse {
    items: Vec<String>,
}

/// Remote cipher handle for one [`CipherScope`].
#[derive(Clone)]
pub struct HttpFieldCipher {
    client: reqwest::Client,
    config: CipherHttpConfig,
    scope: CipherScope,
}

impl HttpFieldCipher {
    pub fn new(client: reqwest::Client, config: CipherHttpConfig, scope: CipherScope) -> Self {
        Self {
            client,
            config,
            scope,
        }
    }

    /// One POST for the whole batch. Returns the response items or a terse
    /// error (no plaintext ever appears in error paths).
    async fn round_trip(&self, op: &'static str, items: &[String]) -> anyhow::Result<Vec<String>> {
        let mut request = self
            .client
            .post(&self.config.endpoint)
            .json(&WireRequest {
                op,
                scope: self.scope.tag(),
                items,
            });
        if let Some(token) = &self.config.token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("cipher service returned {status}");
        }
        let body: WireResponse = response.json().await?;
        if body.items.len() != items.len() {
            anyhow::bail!(
                "cipher service returned {} items for {} inputs",
                body.items.len(),
                items.len()
            );
        }
        Ok(body.items)
    }
}

impl HttpFieldCipher {
    /// Values produced by this handle carry `e1.<tag>.`.
    pub fn is_encoded_for(&self, value: &str) -> bool {
        crate::is_envelope_for(value, self.scope)
    }
}

#[async_trait]
impl FieldCipher for HttpFieldCipher {
    fn is_enabled(&self) -> bool {
        true
    }

    fn is_encoded(&self, value: &str) -> bool {
        crate::is_envelope_for(value, self.scope)
    }


    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        // Empty strings stay "": Option<String> columns must round-trip
        // exactly and there is nothing to protect in them.
        let mut slots: Vec<Option<String>> = vec![None; values.len()];
        let mut pending: Vec<String> = Vec::new();
        let mut pending_indices: Vec<usize> = Vec::new();
        for (index, value) in values.iter().enumerate() {
            if value.is_empty() {
                slots[index] = Some(String::new());
            } else {
                pending.push(value.to_string());
                pending_indices.push(index);
            }
        }
        if !pending.is_empty() {
            let items = self.round_trip("enc", &pending).await?;
            for (item, index) in items.into_iter().zip(pending_indices) {
                if !is_envelope_for(&item, self.scope) {
                    // Refuse to persist unrecognizable output: a malformed
                    // row would be unreadable forever. Whole batch fails and
                    // the caller applies its availability policy.
                    anyhow::bail!("cipher service returned a value without the e1. envelope");
                }
                slots[index] = Some(item);
            }
        }
        Ok(slots.into_iter().map(|slot| slot.unwrap_or_default()).collect())
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        // Split client-side: legacy plaintext values pass through without a
        // round-trip; only envelopes for this scope reach the service.
        let mut slots: Vec<Option<String>> = vec![None; values.len()];
        let mut pending: Vec<String> = Vec::new();
        let mut pending_indices: Vec<usize> = Vec::new();
        for (index, value) in values.iter().enumerate() {
            if is_envelope_for(value, self.scope) {
                pending.push(value.to_string());
                pending_indices.push(index);
            } else {
                slots[index] = Some(value.to_string());
            }
        }
        if !pending.is_empty() {
            // Decode is infallible by contract: any transport/shape failure
            // degrades to passthrough with a warning, never an error.
            let settled = match self.round_trip("dec", &pending).await {
                Ok(items) if items.len() == pending.len() => Ok(items),
                Ok(items) => {
                    tracing::warn!(
                        scope = self.scope.tag(),
                        expected = pending.len(),
                        got = items.len(),
                        "cipher service returned a mismatched batch; returning stored values unchanged"
                    );
                    Err(anyhow::anyhow!("mismatched cipher response"))
                }
                Err(error) => {
                    tracing::warn!(
                        scope = self.scope.tag(),
                        count = pending.len(),
                        %error,
                        "cipher service unavailable; returning stored values unchanged"
                    );
                    Err(error)
                }
            };
            match settled {
                Ok(items) => {
                    for (item, index) in items.into_iter().zip(pending_indices) {
                        slots[index] = Some(item);
                    }
                }
                Err(_) => {
                    for (index, value) in pending_indices.into_iter().zip(pending) {
                        slots[index] = Some(value);
                    }
                }
            }
        }
        Ok(slots.into_iter().map(|slot| slot.unwrap_or_default()).collect())
    }
}

/// Recompute the envelope prefix + tag gate as a pure helper for tests and
/// callers that need to recognize ciphertext without a handle.
pub fn envelope_tag(stored: &str) -> Option<&str> {
    let rest = stored.strip_prefix(ENVELOPE_PREFIX)?;
    let (tag, payload) = rest.split_once('.')?;
    if tag.is_empty() || payload.is_empty() {
        return None;
    }
    Some(tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(endpoint: &str) -> CipherHttpConfig {
        CipherHttpConfig {
            endpoint: endpoint.to_string(),
            token: Some("t".to_string()),
            timeout_ms: 500,
        }
    }

    #[test]
    fn envelope_recognizes_own_scope_only() {
        assert!(is_envelope_for("e1.cdr.abc", CipherScope::Cdr));
        assert!(!is_envelope_for("e1.cfg.abc", CipherScope::Cdr));
        assert!(!is_envelope_for("e1.cdr.", CipherScope::Cdr));
        assert!(!is_envelope_for("e1.cdr", CipherScope::Cdr));
        assert!(!is_envelope_for("1001", CipherScope::Cdr));
        assert!(!is_envelope_for("", CipherScope::Cdr));
        assert!(envelope_tag("e1.cfg.x").is_some());
        assert!(envelope_tag("e1..x").is_none());
    }

    #[test]
    fn default_timeout_is_two_seconds() {
        let parsed: CipherHttpConfig =
            toml::from_str("endpoint = \"http://kms/\"").expect("parse without optional fields");
        assert_eq!(parsed.timeout_ms, 2000);
        assert_eq!(parsed.token, None);
        assert_eq!(config("http://kms/"), toml::from_str("endpoint = \"http://kms/\"\ntoken = \"t\"\ntimeout_ms = 500\n").unwrap());
    }

    // ── Mock-server tests: wire contract, RTT counts, failure policies ──

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc as StdArc;

    use crate::{CipherScope as Scope, FieldCipher as Trait};

    #[derive(serde::Deserialize)]
    struct MockRequest {
        op: String,
        scope: String,
        items: Vec<String>,
    }

    /// Canned transform cipher service: records every request, answers enc
    /// with `e1.<scope>.<value>` and dec by stripping the envelope.
    async fn spawn_mock() -> (String, StdArc<AtomicUsize>) {
        let hits = StdArc::new(AtomicUsize::new(0));
        let hits_in_handler = hits.clone();
        let app = axum::Router::new().route(
            "/cipher",
            axum::routing::post(
                move |axum::Json(request): axum::Json<MockRequest>| async move {
                    hits_in_handler.fetch_add(1, Ordering::SeqCst);
                    let items: Vec<String> = request
                        .items
                        .iter()
                        .map(|item| match request.op.as_str() {
                            "enc" => format!("e1.{}.{}", request.scope, item),
                            _ => item
                                .strip_prefix(&format!("e1.{}.", request.scope))
                                .map(str::to_string)
                                .unwrap_or_else(|| item.clone()),
                        })
                        .collect();
                    axum::Json(serde_json::json!({ "items": items }))
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock cipher service");
        let address = format!("http://{}/cipher", listener.local_addr().expect("local addr"));
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (address, hits)
    }

    fn handle_for(address: &str, scope: Scope) -> HttpFieldCipher {
        HttpFieldCipher::new(
            reqwest::Client::new(),
            config(address),
            scope,
        )
    }

    #[tokio::test]
    async fn wire_roundtrip_preserves_values() {
        let (address, _) = spawn_mock().await;
        let cipher = handle_for(&address, Scope::Cdr);
        let values = vec!["1001", "+8613800138000"];
        let encoded = Trait::encode_many(&cipher, &values).await.expect("encode");
        assert_eq!(encoded[0], "e1.cdr.1001");
        assert_eq!(encoded[1], "e1.cdr.+8613800138000");
        let encoded_refs: Vec<&str> = encoded.iter().map(String::as_str).collect();
        let decoded = Trait::decode_many(&cipher, &encoded_refs).await.expect("decode");
        assert_eq!(decoded, values);
    }

    #[tokio::test]
    async fn six_field_row_costs_exactly_one_request() {
        let (address, hits) = spawn_mock().await;
        let cipher = handle_for(&address, Scope::Cdr);
        let row = vec!["1001", "2002", "sip:a@b", "sip:c@d", "1001", "2002"];
        let encoded = Trait::encode_many(&cipher, &row).await.expect("encode");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let encoded_refs: Vec<&str> = encoded.iter().map(String::as_str).collect();
        let _ = Trait::decode_many(&cipher, &encoded_refs).await.expect("decode");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn fifty_value_page_costs_exactly_one_request() {
        let (address, hits) = spawn_mock().await;
        let cipher = handle_for(&address, Scope::Cdr);
        let page: Vec<String> = (0..50).map(|i| format!("number{i}")).collect();
        let refs: Vec<&str> = page.iter().map(String::as_str).collect();
        let _ = Trait::encode_many(&cipher, &refs).await.expect("encode");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn plaintext_values_decode_without_a_round_trip() {
        let (address, hits) = spawn_mock().await;
        let cipher = handle_for(&address, Scope::Cdr);
        let decoded =
            Trait::decode_many(&cipher, &["1001", "", "e1.other.x"]).await.expect("decode");
        // Only envelopes for the handle's scope would go to the service;
        // legacy plaintext and foreign scopes pass through locally.
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(decoded, vec!["1001".to_string(), String::new(), "e1.other.x".to_string()]);
    }

    #[tokio::test]
    async fn server_failure_fails_encode_and_decode_still_passthrough() {
        let (address, _) = spawn_mock().await;
        // Point at a port with no listener: transport failure.
        let dead = HttpFieldCipher::new(
            reqwest::Client::new(),
            config("http://127.0.0.1:1/cipher"),
            Scope::Cdr,
        );
        let error = Trait::encode_many(&dead, &["1001"]).await;
        assert!(error.is_err(), "encode must surface the failure");

        // Decode contract: infallible, values come back unchanged.
        let decoded = Trait::decode_many(&dead, &["e1.cdr.1001", "plain"])
            .await
            .expect("decode is infallible");
        assert_eq!(decoded, vec!["e1.cdr.1001".to_string(), "plain".to_string()]);
        let _ = address;
    }

    #[tokio::test]
    async fn scope_tag_travels_on_the_request() {
        let (address, _) = spawn_mock().await;
        let cipher = handle_for(&address, Scope::Config);
        let encoded = Trait::encode_many(&cipher, &["s3cr3t"]).await.expect("encode");
        assert_eq!(encoded[0], "e1.cfg.s3cr3t");
    }

    /// Mock variant that misbehaves on purpose: drops the envelope prefix on
    /// enc, returns fewer items than requested.
    async fn spawn_broken_mock() -> String {
        async fn handle(
            axum::Json(request): axum::Json<MockRequest>,
        ) -> axum::Json<serde_json::Value> {
            let items: Vec<String> = match request.op.as_str() {
                "enc" => request.items.iter().map(|i| format!("raw-{i}")).collect(),
                _ => request.items[..request.items.len().saturating_sub(1)].to_vec(),
            };
            axum::Json(serde_json::json!({ "items": items }))
        }
        let app = axum::Router::new().route("/cipher", axum::routing::post(handle));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind broken mock");
        let address = format!("http://{}/cipher", listener.local_addr().expect("local addr"));
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        address
    }

    #[tokio::test]
    async fn encode_refuses_to_persist_non_envelope_responses() {
        let address = spawn_broken_mock().await;
        let cipher = handle_for(&address, Scope::Cdr);
        let error = Trait::encode_many(&cipher, &["1001"]).await;
        assert!(error.is_err(), "raw server output must not be stored");
    }

    #[tokio::test]
    async fn decode_with_mismatched_batch_size_passes_through() {
        let address = spawn_broken_mock().await;
        let cipher = handle_for(&address, Scope::Cdr);
        let decoded = Trait::decode_many(&cipher, &["e1.cdr.a", "e1.cdr.b"])
            .await
            .expect("decode is infallible");
        // Shape failure → every stored value returned unchanged.
        assert_eq!(decoded, vec!["e1.cdr.a".to_string(), "e1.cdr.b".to_string()]);
    }

    #[tokio::test]
    async fn empty_strings_never_reach_the_service() {
        let (address, hits) = spawn_mock().await;
        let cipher = handle_for(&address, Scope::Cdr);
        let encoded = Trait::encode_many(&cipher, &["", "1001", ""]).await.expect("encode");
        assert_eq!(encoded[0], "");
        assert_eq!(encoded[1], "e1.cdr.1001");
        assert_eq!(encoded[2], "");
        // One request (for the single non-empty value), not three.
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}
