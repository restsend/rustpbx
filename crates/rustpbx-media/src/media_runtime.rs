//! Compatibility facade over [`crate::runtime`] — the canonical media
//! runtime cell.  Upstream 0.5.1 main names this module `media_runtime`;
//! our line keeps the historical `runtime` module.  Both namespaces now
//! delegate to ONE cell, so no call site can silently fall back to the
//! ambient runtime while another uses the dedicated media runtime.

use tokio::runtime::Handle;
use tokio::task::JoinHandle;

/// Atomically set the global media runtime handle.
pub fn set_media_runtime(handle: Handle) {
    crate::runtime::set_media_runtime(handle)
}

/// Reference to the configured media runtime handle, if set.
pub fn configured() -> Option<&'static Handle> {
    crate::runtime::configured()
}

/// Configured handle, falling back to the ambient Tokio runtime.
pub fn media_runtime_handle() -> Option<Handle> {
    crate::runtime::media_runtime_handle()
}

/// Configured handle if set; otherwise the ambient Tokio runtime (never
/// None — for call sites that need a handle unconditionally).
pub fn media_runtime_or_current() -> Handle {
    crate::runtime::configured().cloned().unwrap_or_else(Handle::current)
}

/// Spawn a task on the media runtime (ambient fallback when unconfigured).
pub fn media_spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    crate::runtime::media_spawn(future)
}
