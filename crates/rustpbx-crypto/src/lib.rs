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
    /// Encrypt a batch. `values[i]` maps to `results[i]`.
    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>>;

    /// Decrypt a batch. Infallible by contract (returns `Ok` for any input);
    /// `values[i]` maps to `results[i]`.
    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>>;

    /// Single-value convenience: a batch of one. Remote implementations still
    /// complete it in one round-trip.
    async fn encode(&self, value: &str) -> anyhow::Result<String> {
        Ok(self.encode_many(&[value]).await?.remove(0))
    }

    /// Single-value convenience: a batch of one.
    async fn decode(&self, value: &str) -> anyhow::Result<String> {
        Ok(self.decode_many(&[value]).await?.remove(0))
    }

    /// Whether this cipher actively transforms values (`false` for [`IdentityCipher`]).
    fn is_enabled(&self) -> bool {
        true
    }
}

/// Passthrough cipher used when encryption is not configured. Every value
/// round-trips byte-for-byte, so wiring the cipher unconditionally is safe.
#[derive(Clone, Copy, Debug, Default)]
pub struct IdentityCipher;

#[async_trait]
impl FieldCipher for IdentityCipher {
    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values.iter().map(|v| v.to_string()).collect())
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values.iter().map(|v| v.to_string()).collect())
    }

    fn is_enabled(&self) -> bool {
        false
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
