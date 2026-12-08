//! Walk tests: sensitive-key selection, round-trips and idempotency for the
//! TOML and JSON document walks.

use crate::walk::{
    decode_json_values, decode_toml_values, encode_json_values, encode_toml_values,
    is_sensitive_key,
};
use crate::CipherScope;
use crate::FieldCipher;

/// A cipher whose envelopes embed the value so round-trips are assertable:
/// `e1.<tag>.<value>`.
pub struct RoundTripCipher;

#[async_trait::async_trait]
impl FieldCipher for RoundTripCipher {
    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .map(|v| {
                if v.is_empty() {
                    String::new()
                } else {
                    format!("e1.cfg.{v}")
                }
            })
            .collect())
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .map(|v| v.strip_prefix("e1.cfg.").map(str::to_string).unwrap_or_else(|| v.to_string()))
            .collect())
    }
}

#[test]
fn sensitive_key_matching_is_case_insensitive_suffix() {
    assert!(is_sensitive_key("password"));
    assert!(is_sensitive_key("auth_password"));
    assert!(is_sensitive_key("SIPFLOW_SECRET_KEY"));
    assert!(is_sensitive_key("session_secret"));
    assert!(is_sensitive_key("api_key"));
    assert!(is_sensitive_key("uploadToken"));
    assert!(!is_sensitive_key("host"));
    assert!(!is_sensitive_key("caller"));
    assert!(!is_sensitive_key("tokenize"));
    assert!(!is_sensitive_key(""));
}

const DOC: &str = r#"
name = "trunk-a"
host = "sip.example.com"
auth_password = "hunter2"
sipflow_access_key = "AKIA123"

[servers]
primary_token = "tok-1"

[[sip]]
password = "nested-secret"
port = 5060
"#;

fn parse_doc() -> toml::Value {
    toml::from_str(DOC).expect("parse doc")
}

fn envelope(doc: &toml::Value, path: &[&str]) -> String {
    let mut cursor = doc.clone();
    for step in path {
        cursor = step
            .parse::<usize>()
            .map(|i| cursor.get(i).cloned().expect("index"))
            .unwrap_or_else(|_| cursor.get(*step).cloned().expect("key"));
    }
    cursor.as_str().expect("string").to_string()
}

#[tokio::test]
async fn toml_walk_encrypts_only_sensitive_values() {
    let scope = CipherScope::Config;
    let mut doc = parse_doc();
    let changed = encode_toml_values(&RoundTripCipher, scope, &mut doc)
        .await
        .expect("encode walk");
    assert!(changed);

    // Structure and non-sensitive fields stay plaintext.
    assert_eq!(envelope(&doc, &["name"]), "trunk-a");
    assert_eq!(envelope(&doc, &["host"]), "sip.example.com");

    // Sensitive values now carry the scope envelope.
    assert!(envelope(&doc, &["auth_password"]).starts_with("e1.cfg.hunter2"));
    assert!(envelope(&doc, &["sipflow_access_key"]).starts_with("e1.cfg.AKIA123"));
    assert!(envelope(&doc, &["servers", "primary_token"]).starts_with("e1.cfg.tok-1"));
    assert!(envelope(&doc, &["sip", "0", "password"]).starts_with("e1.cfg.nested-secret"));
}

#[tokio::test]
async fn toml_walk_roundtrip_recovers_the_document() {
    let scope = CipherScope::Config;
    let mut doc = parse_doc();
    encode_toml_values(&RoundTripCipher, scope, &mut doc)
        .await
        .expect("encode walk");
    decode_toml_values(&RoundTripCipher, scope, &mut doc)
        .await
        .expect("decode walk");
    assert_eq!(doc, parse_doc());
}

#[tokio::test]
async fn toml_encode_is_idempotent_and_decode_of_plaintext_is_unchanged() {
    let scope = CipherScope::Config;
    let cipher = RoundTripCipher;

    // Already-encrypted doc: second encode is a no-op.
    let mut doc = parse_doc();
    encode_toml_values(&cipher, scope, &mut doc).await.expect("first");
    assert!(!encode_toml_values(&cipher, scope, &mut doc)
        .await
        .expect("second"));

    // Plaintext doc decode: nothing to do, unchanged.
    let mut plain = parse_doc();
    assert!(!decode_toml_values(&cipher, scope, &mut plain)
        .await
        .expect("decode"));
    assert_eq!(plain, parse_doc());
}

#[tokio::test]
async fn json_walk_roundtrips_nested_documents() {
    let scope = CipherScope::Config;
    let cipher = RoundTripCipher;
    let mut doc: serde_json::Value = serde_json::json!({
        "name": "release",
        "storage": { "access_key": "AKIA", "bucket": "cdrs" },
        "tokens": ["t0", "t1"],
        "plain": [1, 2]
    });
    let changed = encode_json_values(&cipher, scope, &mut doc)
        .await
        .expect("encode walk");
    assert!(changed);
    assert_eq!(doc["name"], "release");
    assert_eq!(doc["storage"]["bucket"], "cdrs");
    assert_eq!(doc["storage"]["access_key"], "e1.cfg.AKIA");
    assert_eq!(doc["tokens"][0], "e1.cfg.t0");
    assert_eq!(doc["tokens"][1], "e1.cfg.t1");

    decode_json_values(&cipher, scope, &mut doc)
        .await
        .expect("decode walk");
    assert_eq!(doc["storage"]["access_key"], "AKIA");
    assert_eq!(doc["tokens"][0], "t0");
}

#[tokio::test]
async fn empty_and_missing_values_do_not_touch_the_document() {
    let scope = CipherScope::Config;
    let mut doc: serde_json::Value = serde_json::json!({ "password": "", "name": "x" });
    assert!(!encode_json_values(&RoundTripCipher, scope, &mut doc)
        .await
        .expect("encode walk"));
}
