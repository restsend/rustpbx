//! Crate-level contract tests: trait invariants every implementation must
//! keep, plus the reloadable wrapper and the capacity guard.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;

use crate::http::CipherHttpConfig;
use crate::walk::encode_many_fitting;
use crate::{
    CipherHandles, CipherScope, FieldCipher, IdentityCipher, OnEncodeError,
    WritePolicyCipher, build_from_config, is_envelope_for,
};

/// Deterministic fake: `e1.<tag>.<prefix><value>`, passthrough for anything
/// else. Counts encode calls so tests can assert delegation targets.
struct FakeCipher {
    prefix: &'static str,
    encode_calls: AtomicUsize,
}

impl FakeCipher {
    fn new(prefix: &'static str) -> Arc<Self> {
        Arc::new(Self {
            prefix,
            encode_calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl FieldCipher for FakeCipher {
    fn is_encoded(&self, value: &str) -> bool {
        value.starts_with("e1.cdr.")
    }

    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        self.encode_calls.fetch_add(1, Ordering::SeqCst);
        Ok(values
            .iter()
            .map(|v| {
                if v.is_empty() {
                    String::new()
                } else {
                    format!("e1.cdr.{}{v}", self.prefix)
                }
            })
            .collect())
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .map(|v| {
                v.strip_prefix(&format!("e1.cdr.{}", self.prefix))
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            })
            .collect())
    }
}

#[tokio::test]
async fn identity_cipher_passes_values_through_unchanged() {
    let cipher = IdentityCipher;
    let values = vec!["1001", "", "e1.cdr.already", "sip:a@b"];
    let encoded = cipher.encode_many(&values).await.expect("encode");
    let encoded_refs: Vec<&str> = encoded.iter().map(String::as_str).collect();
    let decoded = cipher.decode_many(&encoded_refs).await.expect("decode");
    assert_eq!(encoded, values);
    assert_eq!(decoded, values);
}

#[tokio::test]
async fn batch_preserves_positional_order_and_empty_passthrough() {
    let cipher = FakeCipher::new("p");
    let values = vec!["1001", "", "+8613800138000"];
    let encoded = cipher.encode_many(&values).await.expect("encode");
    assert_eq!(encoded[0], "e1.cdr.p1001");
    assert_eq!(encoded[1], "");
    assert_eq!(encoded[2], "e1.cdr.p+8613800138000");
    let encoded_refs: Vec<&str> = encoded.iter().map(String::as_str).collect();
    let decoded = cipher.decode_many(&encoded_refs).await.expect("decode");
    assert_eq!(decoded, values);
}

#[tokio::test]
async fn capacity_guard_falls_back_to_plaintext_within_width() {
    let cipher = FakeCipher::new("p");
    let values = vec![("1001", 64usize), ("138000", 4usize)];
    let encoded = encode_many_fitting(cipher.as_ref(), &values)
        .await
        .expect("encode");
    // "e1.cdr.p1001" is 12 chars: fits 64.
    assert_eq!(encoded[0], "e1.cdr.p1001");
    // Ciphertext would not fit 4 chars: original plaintext kept, row alive.
    assert_eq!(encoded[1], "138000");
}

#[tokio::test]
async fn empty_input_batches_are_cheap() {
    let cipher = FakeCipher::new("p");
    let encoded = cipher.encode_many(&[]).await.expect("encode");
    assert!(encoded.is_empty());
}

#[tokio::test]
async fn unconfigured_section_builds_identity_handles() {
    let handles: CipherHandles = build_from_config(None).expect("identity handles");
    let encoded = handles.cdr.encode_many(&["1001"]).await.expect("encode");
    assert_eq!(encoded, vec!["1001".to_string()]);
    // The config handle is a distinct scope but still passthrough.
    let decoded = handles
        .config
        .decode_many(&["e1.cdr.x"])
        .await
        .expect("decode");
    assert_eq!(decoded, vec!["e1.cdr.x".to_string()]);
}

#[test]
fn envelope_gate_never_matches_plaintext_lookalikes() {
    assert!(!is_envelope_for("e1.unknown.value", CipherScope::Cdr));
    assert!(is_envelope_for("e1.cdr.value", CipherScope::Cdr));
    assert!(is_envelope_for("e1.cred.value", CipherScope::Credential));
    assert!(!is_envelope_for("e1.cred.value", CipherScope::Cdr));
}

#[test]
fn cipher_http_config_parses_minimal_section() {
    let parsed: CipherHttpConfig =
        toml::from_str("endpoint = \"http://kms/\"").expect("parse");
    assert_eq!(parsed.timeout_ms, 2000);
}

/// Always fails to encrypt (cipher service outage).
struct FailingCipher;

#[async_trait]
impl FieldCipher for FailingCipher {
    fn is_encoded(&self, _value: &str) -> bool {
        false
    }

    async fn encode_many(&self, _values: &[&str]) -> anyhow::Result<Vec<String>> {
        anyhow::bail!("cipher service unavailable")
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values.iter().map(|v| v.to_string()).collect())
    }
}

#[tokio::test]
async fn identity_cipher_reports_disabled_and_recognizes_nothing() {
    let cipher = IdentityCipher;
    assert!(!cipher.is_enabled());
    assert!(!cipher.is_encoded("e1.cdr.x"));
    assert_eq!(cipher.on_encode_error(), OnEncodeError::Plaintext);
}

#[tokio::test]
async fn write_policy_plaintext_keeps_values_on_encode_failure() {
    let cipher = WritePolicyCipher::new(Arc::new(FailingCipher), OnEncodeError::Plaintext);
    assert_eq!(cipher.on_encode_error(), OnEncodeError::Plaintext);
    assert_eq!(
        cipher.encode_many(&["13812348000", ""]).await.unwrap(),
        vec!["13812348000".to_string(), String::new()]
    );
}

#[tokio::test]
async fn write_policy_mask_stores_display_masked_values_on_failure() {
    let cipher = WritePolicyCipher::new(Arc::new(FailingCipher), OnEncodeError::Mask);
    assert_eq!(
        cipher.encode_many(&["13812348000"]).await.unwrap(),
        vec!["138****8000".to_string()]
    );
}

#[tokio::test]
async fn write_policy_fail_closed_surfaces_the_error() {
    let cipher = WritePolicyCipher::new(Arc::new(FailingCipher), OnEncodeError::FailClosed);
    assert!(cipher.encode_many(&["13812348000"]).await.is_err());
}

#[tokio::test]
async fn write_policy_delegates_every_other_method() {
    let inner = FakeCipher::new("p");
    let cipher = WritePolicyCipher::new(inner, OnEncodeError::Mask);
    assert!(cipher.is_enabled());
    assert!(cipher.is_encoded("e1.cdr.x"));
    assert!(!cipher.is_encoded("1001"));
    // Successful encodes pass through untouched.
    assert_eq!(
        cipher.encode_many(&["1001"]).await.unwrap(),
        vec!["e1.cdr.p1001".to_string()]
    );
    assert_eq!(
        cipher.decode_many(&["e1.cdr.p1001"]).await.unwrap(),
        vec!["1001".to_string()]
    );
}

#[tokio::test]
async fn capacity_guard_follows_the_write_policy() {
    // "e1.cdr.p13812348000" is 19 chars: it does not fit a 10-char column.
    let values = [("13812348000", 10usize)];
    let inner = FakeCipher::new("p");

    let mask = WritePolicyCipher::new(inner.clone(), OnEncodeError::Mask);
    assert_eq!(
        crate::walk::encode_many_fitting(&mask, &values).await.unwrap(),
        vec!["138****8000".to_string()]
    );

    let fail_closed = WritePolicyCipher::new(inner.clone(), OnEncodeError::FailClosed);
    assert!(crate::walk::encode_many_fitting(&fail_closed, &values).await.is_err());

    let plaintext = WritePolicyCipher::new(inner, OnEncodeError::Plaintext);
    assert_eq!(
        crate::walk::encode_many_fitting(&plaintext, &values)
            .await
            .unwrap(),
        vec!["13812348000".to_string()]
    );
}

/// Contract-violating cipher: every batch comes back one item short
/// (`values[i]` must map to `results[i]`).
pub(crate) struct ShortCipher;

#[async_trait]
impl FieldCipher for ShortCipher {
    fn is_encoded(&self, value: &str) -> bool {
        value.starts_with("e1.cdr.")
    }

    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .take(values.len().saturating_sub(1))
            .map(|v| format!("e1.cdr.{v}"))
            .collect())
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .take(values.len().saturating_sub(1))
            .map(|v| v.strip_prefix("e1.cdr.").unwrap_or(v).to_string())
            .collect())
    }
}

/// The trait contract is `values[i]` maps to `results[i]`. A batch that
/// comes back short is refused by the single-value helpers (they used to
/// panic on `remove(0)`) and by the capacity guard (which used to hand
/// back fewer values than columns).
#[tokio::test]
async fn short_batches_are_refused_by_the_helpers() {
    let cipher = ShortCipher;
    assert!(cipher.encode("1001").await.is_err());
    assert!(cipher.decode("e1.cdr.1001").await.is_err());
    assert!(encode_many_fitting(&cipher, &[("1001", 64usize)])
        .await
        .is_err());
}
