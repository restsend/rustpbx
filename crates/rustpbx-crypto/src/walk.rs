//! Sensitive-key walks for config documents.
//!
//! Config documents (generated `.toml` docs in the config store, static
//! `config.toml`, occasional JSON entries) mix secrets with structural
//! fields. Only values named by a sensitive key enter the cipher, so hosts,
//! names and routing stay plaintext and the documents remain diffable. The
//! walk collects all matching values first and settles them with one
//! batched cipher call — one round-trip per document regardless of size.
//!
//! Documents with nothing to change are reported as unchanged so callers
//! keep the original bytes (byte-faithful unless a change was actually
//! made).

use serde_json::Value as Json;

use crate::{FieldCipher, OnEncodeError, masking::DefaultMasker};

/// Key names whose string values are treated as secrets. Matched
/// case-insensitively as either an exact match or a suffix (e.g.
/// `auth_password`, `sipflow_secret_key`).
///
/// The bare `key` is deliberately NOT a suffix: configs name DTMF keys
/// `menu_key` / `replay_key` (values like `"1"`, `"#"`), which must stay
/// readable. Compound credential names are listed explicitly instead; use
/// value markers for anything the list does not cover.
pub const SENSITIVE_KEY_NAMES: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "secrete",
    "access_key",
    "api_key",
    "auth_key",
    "encryption_key",
    "private_key",
    "secret_key",
    "session_key",
    "signing_key",
    "session_secret",
    "token",
];

pub fn is_sensitive_key(key: &str) -> bool {
    let key = key.trim().to_ascii_lowercase();
    if key.is_empty() {
        return false;
    }
    // Plural names (`tokens`, `access_keys`) match through their singular
    // stem; an explicit plural entry stays unnecessary.
    let stemmed = key.strip_suffix('s').unwrap_or(key.as_str());
    SENSITIVE_KEY_NAMES.iter().any(|name| {
        key == *name || key.ends_with(name) || stemmed == *name || stemmed.ends_with(name)
    })
}

/// Whether a string value is cipher-managed: its key name is sensitive, it
/// contains a configured value marker, or it already carries this cipher's
/// form (so encrypted values under non-sensitive keys — e.g. `database_url`
/// — are collected on decode too; the encode direction skips already-encoded
/// values in `apply`).
fn wants_cipher(
    text: &str,
    key: Option<&str>,
    cipher: &dyn FieldCipher,
    value_markers: &[String],
) -> bool {
    !text.is_empty()
        && (key.is_some_and(is_sensitive_key)
            || value_markers.iter().any(|marker| text.contains(marker))
            || cipher.is_encoded(text))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PathStep {
    Key(String),
    Index(usize),
}

type Path = Vec<PathStep>;

/// One collected value: document path plus the plaintext read at collection
/// time (the document is not mutated until the batch comes back).
struct Pending {
    path: Path,
    plaintext: String,
}

fn collect_toml(
    value: &toml::Value,
    key: Option<&str>,
    cipher: &dyn FieldCipher,
    value_markers: &[String],
    path: Path,
    out: &mut Vec<Pending>,
) {
    match value {
        toml::Value::String(text) => {
            if wants_cipher(text, key, cipher, value_markers) {
                out.push(Pending {
                    path,
                    plaintext: text.clone(),
                });
            }
        }
        toml::Value::Array(items) => {
            // The naming key propagates into elements: `tokens = ["a"]`
            // collects the strings, `servers = [{password = "x"}]` recurses.
            for (index, item) in items.iter().enumerate() {
                let mut child = path.clone();
                child.push(PathStep::Index(index));
                collect_toml(item, key, cipher, value_markers, child, out);
            }
        }
        toml::Value::Table(table) => {
            for (name, item) in table {
                let mut child = path.clone();
                child.push(PathStep::Key(name.clone()));
                collect_toml(item, Some(name.as_str()), cipher, value_markers, child, out);
            }
        }
        _ => {}
    }
}

fn toml_at<'a>(doc: &'a mut toml::Value, path: &[PathStep]) -> Option<&'a mut toml::Value> {
    let mut cursor = doc;
    for step in path {
        cursor = match step {
            PathStep::Key(name) => cursor.get_mut(name.as_str())?,
            PathStep::Index(index) => cursor.get_mut(index)?,
        };
    }
    Some(cursor)
}

fn collect_json(
    value: &Json,
    key: Option<&str>,
    cipher: &dyn FieldCipher,
    value_markers: &[String],
    path: Path,
    out: &mut Vec<Pending>,
) {
    match value {
        Json::String(text) => {
            if wants_cipher(text, key, cipher, value_markers) {
                out.push(Pending {
                    path,
                    plaintext: text.clone(),
                });
            }
        }
        Json::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let mut child = path.clone();
                child.push(PathStep::Index(index));
                collect_json(item, key, cipher, value_markers, child, out);
            }
        }
        Json::Object(map) => {
            for (name, item) in map {
                let mut child = path.clone();
                child.push(PathStep::Key(name.clone()));
                collect_json(item, Some(name.as_str()), cipher, value_markers, child, out);
            }
        }
        _ => {}
    }
}

fn json_at<'a>(doc: &'a mut Json, path: &[PathStep]) -> Option<&'a mut Json> {
    let mut cursor = doc;
    for step in path {
        cursor = match step {
            PathStep::Key(name) => cursor.get_mut(name.as_str())?,
            PathStep::Index(index) => cursor.get_mut(*index)?,
        };
    }
    Some(cursor)
}

/// Shared walk: collect -> one batched cipher call -> write back. Returns
/// whether any value actually changed.
async fn apply(
    cipher: &dyn FieldCipher,
    encode: bool,
    collect: Vec<Pending>,
    mut settle: impl FnMut(&Pending, String),
) -> anyhow::Result<bool> {
    if collect.is_empty() {
        return Ok(false);
    }
    let plaintexts: Vec<String> = collect.iter().map(|p| p.plaintext.clone()).collect();
    let settled = if encode {
        // Skip values already carrying this cipher's form: re-saving a
        // document must not double-encrypt it.
        let fresh: Vec<usize> = plaintexts
            .iter()
            .enumerate()
            .filter(|(_, v)| !cipher.is_encoded(v))
            .map(|(i, _)| i)
            .collect();
        if fresh.is_empty() {
            return Ok(false);
        }
        let selected: Vec<&str> = fresh.iter().map(|&i| plaintexts[i].as_str()).collect();
        let items = cipher.encode_many(&selected).await?;
        // `values[i]` maps to `results[i]`: a short batch is refused, or
        // zipping it would leave the tail values plaintext in a document
        // believed to be encrypted.
        anyhow::ensure!(
            items.len() == fresh.len(),
            "cipher returned {} values for {} inputs",
            items.len(),
            fresh.len()
        );
        let mut result = plaintexts.clone();
        for (item, position) in items.into_iter().zip(fresh) {
            result[position] = item;
        }
        result
    } else {
        // Decode_many applies the passthrough contract itself; a value that
        // comes back unchanged (plaintext, service down) leaves the doc
        // byte-identical at that spot.
        let refs: Vec<&str> = plaintexts.iter().map(String::as_str).collect();
        let decoded = cipher.decode_many(&refs).await?;
        anyhow::ensure!(
            decoded.len() == plaintexts.len(),
            "cipher returned {} values for {} inputs",
            decoded.len(),
            plaintexts.len()
        );
        let changed = decoded.iter().zip(&plaintexts).any(|(out, input)| out != input);
        if !changed {
            return Ok(false);
        }
        decoded
    };
    for (pending, value) in collect.iter().zip(settled) {
        settle(pending, value);
    }
    Ok(true)
}

/// Decrypt sensitive values in a parsed TOML document in place. Returns
/// whether anything changed (callers keep the original serialization when
/// nothing did).
pub async fn decode_toml_values(
    cipher: &dyn FieldCipher,
    value_markers: &[String],
    doc: &mut toml::Value,
) -> anyhow::Result<bool> {
    let mut pending = Vec::new();
    collect_toml(doc, None, cipher, value_markers, Vec::new(), &mut pending);
    apply(
        cipher,
        false,
        pending,
        |pending, value| {
            if let Some(slot) = toml_at(doc, &pending.path) {
                if let toml::Value::String(slot) = slot {
                    *slot = value;
                }
            }
        },
    )
    .await
}

/// Encrypt sensitive values in a parsed TOML document in place. Idempotent:
/// values already carrying this scope's envelope are left alone.
pub async fn encode_toml_values(
    cipher: &dyn FieldCipher,
    doc: &mut toml::Value,
    value_markers: &[String],
) -> anyhow::Result<bool> {
    let mut pending = Vec::new();
    collect_toml(doc, None, cipher, value_markers, Vec::new(), &mut pending);
    apply(
        cipher,
        true,
        pending,
        |pending, value| {
            if let Some(slot) = toml_at(doc, &pending.path) {
                if let toml::Value::String(slot) = slot {
                    *slot = value;
                }
            }
        },
    )
    .await
}

/// Decrypt sensitive values in a parsed JSON document in place.
pub async fn decode_json_values(
    cipher: &dyn FieldCipher,
    value_markers: &[String],
    doc: &mut Json,
) -> anyhow::Result<bool> {
    let mut pending = Vec::new();
    collect_json(doc, None, cipher, value_markers, Vec::new(), &mut pending);
    apply(
        cipher,
        false,
        pending,
        |pending, value| {
            if let Some(slot) = json_at(doc, &pending.path) {
                if let Json::String(slot) = slot {
                    *slot = value;
                }
            }
        },
    )
    .await
}

/// Encrypt sensitive values in a parsed JSON document in place. Idempotent.
pub async fn encode_json_values(
    cipher: &dyn FieldCipher,
    doc: &mut Json,
    value_markers: &[String],
) -> anyhow::Result<bool> {
    let mut pending = Vec::new();
    collect_json(doc, None, cipher, value_markers, Vec::new(), &mut pending);
    apply(
        cipher,
        true,
        pending,
        |pending, value| {
            if let Some(slot) = json_at(doc, &pending.path) {
                if let Json::String(slot) = slot {
                    *slot = value;
                }
            }
        },
    )
    .await
}

/// Column-capacity guard: encode the batch in one call, then fall back to
/// the original plaintext for any value whose ciphertext does not fit the
/// column (`max_len`). CDR writes are never lost to a width overflow.
pub async fn encode_many_fitting(
    cipher: &dyn FieldCipher,
    values: &[(&str, usize)],
) -> anyhow::Result<Vec<String>> {
    if values.is_empty() {
        return Ok(Vec::new());
    }
    let plaintexts: Vec<&str> = values.iter().map(|(value, _)| *value).collect();
    let encoded = cipher.encode_many(&plaintexts).await?;
    // `values[i]` maps to `results[i]`: a short batch is refused, or the
    // caller would zip fewer values than columns onto its row.
    anyhow::ensure!(
        encoded.len() == values.len(),
        "cipher returned {} values for {} inputs",
        encoded.len(),
        values.len()
    );
    let mut result = Vec::with_capacity(values.len());
    for ((original, max_len), ciphertext) in values.iter().zip(encoded) {
        if ciphertext.chars().count() <= *max_len || ciphertext == *original {
            result.push(ciphertext);
        } else {
            let stored_len = ciphertext.chars().count();
            match cipher.on_encode_error() {
                OnEncodeError::Plaintext => {
                    tracing::warn!(
                        stored_len,
                        max_len = *max_len,
                        "encoded value exceeds the column width; policy plaintext"
                    );
                    result.push(original.to_string());
                }
                OnEncodeError::Mask => {
                    tracing::warn!(
                        stored_len,
                        max_len = *max_len,
                        "encoded value exceeds the column width; policy mask"
                    );
                    result.push(DefaultMasker.mask(original));
                }
                OnEncodeError::FailClosed => anyhow::bail!(
                    "encrypted value is {stored_len} chars; the column holds {max_len} (policy fail_closed)"
                ),
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
