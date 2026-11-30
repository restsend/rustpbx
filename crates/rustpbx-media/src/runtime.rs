//! Worker selection for media owned by the PBX process. Standalone users can
//! supply their own PeerConnection handle or use their current Tokio runtime.
use std::sync::OnceLock;
use tokio::runtime::Handle;

static MEDIA_RUNTIME: OnceLock<Handle> = OnceLock::new();

pub fn set_media_runtime(handle: Handle) {
    MEDIA_RUNTIME
        .set(handle)
        .expect("set_media_runtime called more than once");
}

pub fn configured() -> Option<&'static Handle> {
    MEDIA_RUNTIME.get()
}

pub fn media_runtime_handle() -> Option<Handle> {
    configured().cloned().or_else(|| Handle::try_current().ok())
}

/// Set the handle used by rustrtc's later socket/sender/receiver spawns.
/// Enter its context only during synchronous construction of companion tasks.
pub(crate) fn bind_peer(config: &mut rustrtc::RtcConfiguration) -> Option<Handle> {
    if config.runtime_handle.is_none() {
        config.runtime_handle = media_runtime_handle();
    }
    config.runtime_handle.clone()
}

pub(crate) fn peer_worker(pc: &rustrtc::PeerConnection) -> Handle {
    pc.config()
        .runtime_handle
        .clone()
        .unwrap_or_else(Handle::current)
}
