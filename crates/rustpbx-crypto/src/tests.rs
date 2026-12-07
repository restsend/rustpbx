//! Crate-level contract tests: trait invariants every implementation must
//! keep, plus the reloadable wrapper and the capacity guard.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;

use crate::http::CipherHttpConfig;
use crate::walk::encode_many_fitting;
use crate::{
    CipherHandles, CipherScope, FieldCipher, IdentityCipher, ReloadableFieldCipher,
    build_from_config, is_envelope_for,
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
async fn swap_is_visible_through_the_same_arc() {
    let first = FakeCipher::new("one");
    let second = FakeCipher::new("two");
    let handle = ReloadableFieldCipher::new(first.clone());
    let handle_arc: Arc<dyn FieldCipher> = handle.clone();

    let encoded = handle_arc.encode_many(&["1001"]).await.expect("encode");
    assert_eq!(encoded[0], "e1.cdr.one1001");

    handle.swap(second.clone());
    // A long-lived owner holding the original Arc sees the new target.
    let encoded = handle_arc.encode_many(&["1001"]).await.expect("encode");
    assert_eq!(encoded[0], "e1.cdr.two1001");
    assert_eq!(first.encode_calls.load(Ordering::SeqCst), 1);
    assert_eq!(second.encode_calls.load(Ordering::SeqCst), 1);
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
}

#[test]
fn cipher_http_config_parses_minimal_section() {
    let parsed: CipherHttpConfig =
        toml::from_str("endpoint = \"http://kms/\"").expect("parse");
    assert_eq!(parsed.timeout_ms, 2000);
}
