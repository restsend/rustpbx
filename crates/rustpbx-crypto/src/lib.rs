//! Field-level encryption for persisted sensitive values (CDR columns, CDR
//! JSON files, config secrets).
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
pub mod reload;
pub mod walk;

use std::sync::{Arc, OnceLock, RwLock};

use async_trait::async_trait;

use crate::http::{CipherHttpConfig, HttpFieldCipher};

/// Logical domain of a cipher handle. The scope is bound once at wiring time
/// (`CipherHandles` construction) so call sites stay scope-agnostic, and it
/// travels on the wire so one remote service can serve several domains with
/// separate keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CipherScope {
    /// CDR persisted fields: `rustpbx_call_records` row columns and CDR JSON
    /// files in storage.
    Cdr,
    /// Config secrets: generated config documents (FS or `config_entries`)
    /// and static `config.toml` values.
    Config,
}

impl CipherScope {
    /// Stable wire token carried in envelopes and remote requests.
    pub fn tag(self) -> &'static str {
        match self {
            CipherScope::Cdr => "cdr",
            CipherScope::Config => "cfg",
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
}

/// Delegating handle whose target can be swapped on config reload. The `Arc`
/// stays valid for the process lifetime, so long-lived owners (the call
/// record manager, savers) never need rebuilding when `[cipher.http]`
/// changes. `encode_many`/`decode_many` take one snapshot of the target per
/// call, so a swap never tears a batch.
pub struct ReloadableFieldCipher {
    current: RwLock<Arc<dyn FieldCipher>>,
}

impl ReloadableFieldCipher {
    pub fn new(initial: Arc<dyn FieldCipher>) -> Arc<Self> {
        Arc::new(Self {
            current: RwLock::new(initial),
        })
    }

    /// Atomically retarget the handle. In-flight batches keep the target they
    /// started with.
    pub fn swap(&self, next: Arc<dyn FieldCipher>) {
        *self.current.write().expect("cipher target lock poisoned") = next;
    }

    pub fn target(&self) -> Arc<dyn FieldCipher> {
        self.current.read().expect("cipher target lock poisoned").clone()
    }
}

#[async_trait]
impl FieldCipher for ReloadableFieldCipher {
    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        self.target().encode_many(values).await
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        self.target().decode_many(values).await
    }
}

/// One handle per [`CipherScope`], sharing a single HTTP client. Held by the
/// application state and threaded into the call record pipeline and the
/// config store.
#[derive(Clone)]
pub struct CipherHandles {
    pub cdr: Arc<dyn FieldCipher>,
    pub config: Arc<dyn FieldCipher>,
}

impl CipherHandles {
    /// Both scopes passthrough (encryption globally off).
    pub fn identity() -> Self {
        Self {
            cdr: Arc::new(IdentityCipher),
            config: Arc::new(IdentityCipher),
        }
    }
}

/// [`CipherHandles`] wrapped in reloadable targets: the runtime owns stable
/// `Arc`s that survive `[cipher.http]` reloads (swap, never rebuild).
#[derive(Clone)]
pub struct CipherRuntime {
    pub cdr: Arc<ReloadableFieldCipher>,
    pub config: Arc<ReloadableFieldCipher>,
}

impl CipherRuntime {
    pub fn new(handles: CipherHandles) -> Self {
        Self {
            cdr: ReloadableFieldCipher::new(handles.cdr),
            config: ReloadableFieldCipher::new(handles.config),
        }
    }

    /// The current targets as plain handles, for wiring call sites that
    /// expect `Arc<dyn FieldCipher>`.
    pub fn handles(&self) -> CipherHandles {
        CipherHandles {
            cdr: self.cdr.target(),
            config: self.config.target(),
        }
    }

    /// Retarget both scopes (config reload). In-flight batches keep the
    /// target they started with.
    pub fn swap(&self, handles: CipherHandles) {
        self.cdr.swap(handles.cdr);
        self.config.swap(handles.config);
    }
}

static SHARED_RUNTIME: OnceLock<CipherRuntime> = OnceLock::new();

/// Initialize the process-wide cipher runtime. Called once at application
/// boot with the effective handles (embedder injection or built from
/// `[cipher.http]`). Later calls keep the first handles — reloads go through
/// [`CipherRuntime::swap`] instead of re-initialization.
pub fn init_shared_runtime(handles: CipherHandles) -> &'static CipherRuntime {
    SHARED_RUNTIME.get_or_init(|| CipherRuntime::new(handles))
}

/// The process-wide runtime; identity passthrough when never initialized.
/// For code paths that only hold `&Config` or `&DatabaseConnection` (the
/// config store constructors) and cannot thread an explicit handle.
pub fn shared_runtime() -> &'static CipherRuntime {
    SHARED_RUNTIME.get_or_init(|| CipherRuntime::new(CipherHandles::identity()))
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
            client,
            config.clone(),
            CipherScope::Config,
        )),
    })
}

#[cfg(test)]
mod tests;
