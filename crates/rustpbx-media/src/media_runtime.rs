//! Dedicated Tokio runtime handle for media-plane tasks.
//!
//! When configured at startup via [`set_media_runtime`], all data-plane tasks
//! in `rustpbx-media` (RTC `PeerConnection` sockets/SRTP loops, egress pacing,
//! RTCP feedback forwarding, transcoding, conference mixing, recording, and
//! per-leg media watchers) run on the dedicated `media-worker` pool instead of
//! the caller's SIP runtime.
//!
//! When unset (e.g. in unit/integration tests or simple embedders), every
//! helper falls back transparently to the ambient Tokio runtime.

use std::future::Future;
use std::sync::OnceLock;

use tokio::runtime::Handle;
use tokio::task::JoinHandle;

static MEDIA_RUNTIME: OnceLock<Handle> = OnceLock::new();

/// Atomically set the global media runtime handle.
///
/// Must be called at most once at startup, before any media task is spawned.
/// Panics if called more than once so a stale registration cannot silently
/// shadow a later configuration.
pub fn set_media_runtime(handle: Handle) {
    MEDIA_RUNTIME
        .set(handle)
        .expect("set_media_runtime called more than once");
}

/// Return a reference to the explicitly configured media runtime handle, if
/// [`set_media_runtime`] has been called.
pub fn configured() -> Option<&'static Handle> {
    MEDIA_RUNTIME.get()
}

/// Return the configured media runtime handle, falling back to the ambient
/// Tokio runtime if `set_media_runtime` has not been called.
pub fn media_runtime_handle() -> Option<Handle> {
    MEDIA_RUNTIME
        .get()
        .cloned()
        .or_else(|| Handle::try_current().ok())
}

/// Return the configured media runtime handle, or the current Tokio runtime
/// handle if `set_media_runtime` has not been called.
///
/// Panics if neither the media runtime nor an ambient Tokio runtime is active.
pub fn media_runtime_or_current() -> Handle {
    MEDIA_RUNTIME
        .get()
        .cloned()
        .unwrap_or_else(Handle::current)
}

/// Spawn a future onto the dedicated media runtime, falling back to the
/// ambient Tokio runtime when `set_media_runtime` has not been called.
#[track_caller]
pub fn media_spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    if let Some(handle) = MEDIA_RUNTIME.get() {
        handle.spawn(future)
    } else {
        tokio::spawn(future)
    }
}
