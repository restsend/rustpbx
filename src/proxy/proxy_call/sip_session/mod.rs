//! SIP B2BUA session implementation, split across focused submodules.

pub mod prelude;

pub(crate) mod inbox;
pub(crate) mod session_bridge;
pub(crate) mod session_hold;
pub(crate) mod session_media;
pub(crate) mod session_app;
pub(crate) mod session_recording;
pub(crate) mod t38_relay;
mod builtin_app_factory;
mod realtime_bridge;
pub(crate) mod session;
pub(crate) mod util;

mod conference;
mod live_quality;
mod refer;
mod supervisor;
mod transfer;

pub(crate) use util::{pct_decode_query, route_outbound_leg};

#[cfg(test)]
pub(crate) use transfer::{BridgeTraceContext, ReturnTargetSpec, TransferDisposition};

pub use session::{DialogSide, SessionSnapshot, SipSession, SipSessionHandle};
pub use session::CMD_CHANNEL_CAPACITY;
pub use session::RUSTPBX_COMMAND_CT;
/// Hold-music session-extension key shared with the CC addon (see
/// `session_hold` for the RFC 7433 UUI carrier decision).
pub use session_hold::HOLD_MUSIC_EXTENSION_KEY;
#[allow(unused_imports)]
pub(crate) use session::TransferPartnerBinding;
pub use util::{CalleeError, into_callee_err};
