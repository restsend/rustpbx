//! Field-level encryption for persisted sensitive values (CDR columns, CDR
//! JSON files, config secrets, static credentials).
//!
//! The abstraction is intentionally narrow: callers hold a scope-bound
//! [`FieldCipher`] handle and treat persisted strings as opaque. Values that
//! were not produced by a cipher (legacy plaintext rows, encryption disabled)
//! pass through [`FieldCipher::decode_many`] unchanged, so rollout and
//! rollback never require a data migration. The batch methods are the primary
//! interface: remote implementations complete a whole logical operation (one
//! CDR row, one config document, one result page) in a single round-trip.
//!
//! # Implementing your own cipher
//!
//! ```no_run
//! use async_trait::async_trait;
//! use rustpbx_crypto::{FieldCipher, CipherScope};
//!
//! struct MyKmsCipher { /* your SDK client */ }
//!
//! #[async_trait::async_trait]
//! impl FieldCipher for MyKmsCipher {
//!     fn is_encoded(&self, value: &str) -> bool {
//!         // Recognize your own ciphertext form; anything else passes through.
//!         value.starts_with("kms.")
//!     }
//!
//!     async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
//!         // One round-trip for the whole batch; empty strings must stay "".
//!         unimplemented!()
//!     }
//!
//!     async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
//!         // Contract: values without your envelope format pass through
//!         // unchanged; undecryptable values pass through with a warning.
//!         // This method must not fail — reads never break because of crypto.
//!         unimplemented!()
//!     }
//! }
//! ```

pub mod http;
pub mod masking;
pub mod reload;
pub mod walk;

use std::sync::Arc;

use async_trait::async_trait;

use crate::http::{CipherHttpConfig, HttpFieldCipher};
use crate::masking::DefaultMasker;

/// Logical domain of a cipher handle. The scope is bound once at wiring time
/// (`CipherHandles` construction) so call sites stay scope-agnostic, and it
/// travels on the wire so one remote service can serve several domains with
/// separate keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CipherScope {
    /// CDR persisted fields: `rustpbx_call_records` row columns, CDR JSON
    /// files in storage, and the cc domain's call rows (same sensitivity).
    Cdr,
    /// Config secrets: generated config documents (FS or `config_entries`)
    /// and static `config.toml` values.
    Config,
    /// Static credentials: SIP passwords, trunk auth credentials, MFA
    /// secrets, voicemail PINs. Separate key domain from Config so a
    /// config-document compromise does not expose SIP credentials.
    Credential,
}

impl CipherScope {
    /// Stable wire token carried in envelopes and remote requests.
    pub fn tag(self) -> &'static str {
        match self {
            CipherScope::Cdr => "cdr",
            CipherScope::Config => "cfg",
            CipherScope::Credential => "cred",
        }
    }
}

/// Envelope prefix produced/consumed by the built-in HTTP cipher. The payload
/// after `e1.<tag>.` is opaque to this crate: algorithms, nonces and key
/// versions live entirely on the service side.
pub const ENVELOPE_PREFIX: &str = "e1.";

/// Whether `stored` looks like an envelope minted for `scope`. Client-side
/// gate for the decode passthrough contract: legacy plaintext values never
/// cost a round-trip.
pub fn is_envelope_for(stored: &str, scope: CipherScope) -> bool {
    let Some(rest) = stored.strip_prefix(ENVELOPE_PREFIX) else {
        return false;
    };
    let tag = scope.tag();
    let Some(payload) = rest.strip_prefix(tag).and_then(|p| p.strip_prefix('.')) else {
        return false;
    };
    !payload.is_empty()
}

/// Scope-bound encryption handle. See the crate docs for the implementation
/// contract; the two invariants callers rely on:
///
/// * `decode_many` is infallible by contract — values without the
///   implementation's envelope pass through unchanged, so reads never break
///   because of crypto.
/// * `encode_many` treats empty strings as passthrough ("" → ""), keeping
///   `Option<String>` column round-trips exact.
#[async_trait]
pub trait FieldCipher: Send + Sync {
    /// Whether this cipher actually encrypts. `false` = disabled/passthrough
    /// posture: write paths skip enciphering entirely (values are stored as
    /// they arrive — this is what keeps the disabled posture regression-free).
    fn is_enabled(&self) -> bool {
        true
    }

    /// Whether `value` carries this implementation's encrypted form. Replaces
    /// the old global `is_envelope_for` gate so custom in-process
    /// implementations can recognize their own ciphertext format (with or
    /// without the `e1.` prefix).
    fn is_encoded(&self, value: &str) -> bool;

    /// Encrypt a batch. `values[i]` maps to `results[i]`.
    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>>;

    /// Decrypt a batch. Infallible by contract (returns `Ok` for any input);
    /// `values[i]` maps to `results[i]`.
    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>>;

    /// What a write does when a value cannot be encrypted or its ciphertext
    /// does not fit the column. Default: keep the plaintext (the call's
    /// record is never lost). [`WritePolicyCipher`] overrides it from
    /// configuration.
    fn on_encode_error(&self) -> OnEncodeError {
        OnEncodeError::Plaintext
    }

    /// Candidate ciphertext forms for a plaintext query term (deterministic
    /// encryption + key-version rotation + transition-period dual read).
    /// Empty by default: callers keep their existing query logic.
    async fn encode_for_query(&self, _plaintext: &str) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Single-value convenience: a batch of one. Remote implementations still
    /// complete it in one round-trip. Refuses a batch that does not come
    /// back as exactly one value.
    async fn encode(&self, value: &str) -> anyhow::Result<String> {
        let mut encoded = self.encode_many(&[value]).await?;
        anyhow::ensure!(
            encoded.len() == 1,
            "cipher returned {} values for one input",
            encoded.len()
        );
        Ok(encoded.pop().expect("checked length"))
    }

    /// Single-value convenience: a batch of one.
    async fn decode(&self, value: &str) -> anyhow::Result<String> {
        let mut decoded = self.decode_many(&[value]).await?;
        anyhow::ensure!(
            decoded.len() == 1,
            "cipher returned {} values for one input",
            decoded.len()
        );
        Ok(decoded.pop().expect("checked length"))
    }
}

/// Write policy for values that cannot be encrypted (cipher service
/// error) or whose ciphertext does not fit the column.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnEncodeError {
    /// Store the plaintext. Default: the call's record is never lost.
    #[default]
    Plaintext,
    /// Store the display-masked value: the row survives without the
    /// original number.
    Mask,
    /// Refuse the write; plaintext is never stored.
    FailClosed,
}

/// Applies an [`OnEncodeError`] policy to a cipher on the write path.
/// `encode_many` turns a failure into plaintext or masked values (or stays
/// an error under `FailClosed`); every other method delegates. Attached by
/// the application to the CDR-scope handle from `[cipher] on_encode_error`,
/// so no call site needs the policy threaded through.
pub struct WritePolicyCipher {
    inner: Arc<dyn FieldCipher>,
    policy: OnEncodeError,
}

impl WritePolicyCipher {
    pub fn new(inner: Arc<dyn FieldCipher>, policy: OnEncodeError) -> Self {
        Self { inner, policy }
    }
}

#[async_trait]
impl FieldCipher for WritePolicyCipher {
    fn is_enabled(&self) -> bool {
        self.inner.is_enabled()
    }

    fn is_encoded(&self, value: &str) -> bool {
        self.inner.is_encoded(value)
    }

    fn on_encode_error(&self) -> OnEncodeError {
        self.policy
    }

    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        match self.inner.encode_many(values).await {
            Ok(encoded) => Ok(encoded),
            Err(error) => match self.policy {
                OnEncodeError::Plaintext => {
                    tracing::warn!(
                        count = values.len(),
                        %error,
                        "cipher encode failed; policy plaintext: storing the values unchanged"
                    );
                    Ok(values.iter().map(|v| v.to_string()).collect())
                }
                OnEncodeError::Mask => {
                    tracing::warn!(
                        count = values.len(),
                        %error,
                        "cipher encode failed; policy mask: storing display-masked values"
                    );
                    Ok(values.iter().map(|v| DefaultMasker.mask(v)).collect())
                }
                OnEncodeError::FailClosed => Err(error),
            },
        }
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        self.inner.decode_many(values).await
    }

    async fn encode_for_query(&self, plaintext: &str) -> anyhow::Result<Vec<String>> {
        self.inner.encode_for_query(plaintext).await
    }
}

/// Passthrough cipher used when encryption is not configured. Every value
/// round-trips byte-for-byte, so wiring the cipher unconditionally is safe.
#[derive(Clone, Copy, Debug, Default)]
pub struct IdentityCipher;

#[async_trait]
impl FieldCipher for IdentityCipher {
    fn is_enabled(&self) -> bool {
        false
    }

    fn is_encoded(&self, _value: &str) -> bool {
        false
    }

    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values.iter().map(|v| v.to_string()).collect())
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values.iter().map(|v| v.to_string()).collect())
    }
}

/// One handle per [`CipherScope`], sharing a single HTTP client. Held by the
/// application state and threaded into the call record pipeline, the config
/// store and the credential backends.
#[derive(Clone)]
pub struct CipherHandles {
    pub cdr: Arc<dyn FieldCipher>,
    pub config: Arc<dyn FieldCipher>,
    /// Static credentials (SIP passwords, trunk auth, MFA secrets, mailbox
    /// PINs). Distinct key domain from `config`.
    pub credential: Arc<dyn FieldCipher>,
}

impl CipherHandles {
    /// All scopes passthrough (encryption globally off).
    pub fn identity() -> Self {
        Self {
            cdr: Arc::new(IdentityCipher),
            config: Arc::new(IdentityCipher),
            credential: Arc::new(IdentityCipher),
        }
    }
}

/// Build the built-in handles from the `[cipher.http]` section. `None`
/// (section absent) yields identity handles — encryption is off, but the
/// pipeline keeps calling the trait unconditionally.
pub fn build_from_config(config: Option<&CipherHttpConfig>) -> anyhow::Result<CipherHandles> {
    let Some(config) = config else {
        return Ok(CipherHandles::identity());
    };
    let client = config.build_client()?;
    Ok(CipherHandles {
        cdr: Arc::new(HttpFieldCipher::new(
            client.clone(),
            config.clone(),
            CipherScope::Cdr,
        )),
        config: Arc::new(HttpFieldCipher::new(
            client.clone(),
            config.clone(),
            CipherScope::Config,
        )),
        credential: Arc::new(HttpFieldCipher::new(
            client,
            config.clone(),
            CipherScope::Credential,
        )),
    })
}

#[cfg(test)]
mod tests;
