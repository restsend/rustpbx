//! Worker selection for media owned by the PBX process. Standalone users can
//! supply their own PeerConnection handle or use their current Tokio runtime.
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

/// Spawn a task on the dedicated media runtime when configured, falling back
/// to the caller's current Tokio runtime in standalone/test usage.
pub fn media_spawn<T>(future: T) -> tokio::task::JoinHandle<T::Output>
where
    T: std::future::Future + Send + 'static,
    T::Output: Send + 'static,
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
