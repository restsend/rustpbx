//! Worker selection for media owned by the PBX process. Standalone users can
//! supply their own PeerConnection handle or use their current Tokio runtime.
use std::future::Future;
use std::sync::OnceLock;
use tokio::runtime::Handle;

static MEDIA_RUNTIME: OnceLock<Handle> = OnceLock::new();

/// Atomically set the global media runtime handle. Must be called exactly
/// once at startup, before any media task is spawned.
pub fn set_media_runtime(handle: Handle) {
    MEDIA_RUNTIME
        .set(handle)
        .expect("set_media_runtime called more than once");
}

/// The configured media runtime, when the process installed one.
pub fn configured() -> Option<&'static Handle> {
    MEDIA_RUNTIME.get()
}

/// The handle media tasks should spawn on: the configured media runtime,
/// else the caller's current runtime (standalone / test use).
pub fn media_runtime_handle() -> Option<Handle> {
    configured().cloned().or_else(|| Handle::try_current().ok())
}

/// Spawn a task on the configured media runtime; falls back to the ambient
/// Tokio runtime when no media runtime is configured. 0.5.1 main's
/// media_runtime::media_spawn — both namespaces share this cell.
pub fn media_spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    if let Some(handle) = configured() {
        handle.spawn(future)
    } else {
        tokio::spawn(future)
    }
}

/// Set the handle used by rustrtc's later socket/sender/receiver spawns.
/// Enter its context only during synchronous construction of companion tasks.
pub(crate) fn bind_peer(config: &mut rustrtc::RtcConfiguration) -> Option<Handle> {
    if config.runtime_handle.is_none() {
        config.runtime_handle = media_runtime_handle();
    }
    config.runtime_handle.clone()
}

/// The runtime a peer connection's tasks belong to (its configured handle,
/// else the current one) - later spawns for that peer land there.
pub(crate) fn peer_worker(pc: &rustrtc::PeerConnection) -> Handle {
    pc.config()
        .runtime_handle
        .clone()
        .unwrap_or_else(Handle::current)
}
