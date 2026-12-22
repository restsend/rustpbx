//! Call pickup: answer a call that is ringing at another phone.
//!
//! Two ways to ask for it:
//! - **Directed pickup feature code**: dial `<pickup_prefix><extension>`
//!   (e.g. `**201`, prefix configured with `[proxy] pickup_prefix`).
//! - **BLF pickup**: an `INVITE` whose `Replaces` header names the early
//!   dialog the PBX holds toward the ringing phone (RFC 3891), which BLF keys
//!   learn from the dialog event package.
//!
//! The ringing session stops dialing (its outgoing legs are CANCELled),
//! answers its caller and joins a two-party room; the picker's own session
//! is answered into the same room. When either side ends, the other one is
//! hung up.

use crate::call::domain::{CallCommand, HangupCommand};
use crate::callrecord::CallRecordHangupReason;
use crate::proxy::active_call_registry::{ActiveProxyCallRegistry, ActiveProxyCallStatus};
use crate::proxy::proxy_call::sip_session::SipSessionHandle;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// How long the ringing session may take to answer the request.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(2);
/// How long both parties may take to reach the room before the picker is
/// released again.
const JOIN_TIMEOUT: Duration = Duration::from_secs(10);

/// What a pickup request names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickupTarget {
    /// Whatever rings at this extension (directed pickup feature code).
    Extension(String),
    /// The session owning this ringing outgoing dialog (BLF pickup).
    Dialog { call_id: String },
}

/// The extension a directed pickup feature code names, if `user` is one.
pub fn directed_extension(prefix: Option<&str>, user: &str) -> Option<String> {
    let prefix = prefix.filter(|prefix| !prefix.is_empty())?;
    let extension = user.strip_prefix(prefix)?;
    (!extension.is_empty()).then(|| extension.to_string())
}

/// Whether the `Replaces` triple names an early dialog the PBX itself dialed
/// (the leg toward a ringing phone), in either tag orientation. A dialog the
/// PBX received (e.g. a transferor's consult call) is not a pickup.
pub fn is_ringing_outgoing_dialog(
    dialog_layer: &rsipstack::dialog::dialog_layer::DialogLayer,
    call_id: &str,
    to_tag: &str,
    from_tag: &str,
) -> bool {
    use rsipstack::dialog::dialog::DialogState;
    [(from_tag, to_tag), (to_tag, from_tag)]
        .iter()
        .filter_map(|(local, remote)| {
            dialog_layer.get_dialog(&rsipstack::dialog::DialogId {
                call_id: call_id.to_string(),
                local_tag: local.to_string(),
                remote_tag: remote.to_string(),
            })
        })
        .any(|dialog| {
            let dialed_by_us = dialog
                .from()
                .tag()
                .is_some_and(|tag| tag.value() == dialog.id().local_tag);
            dialed_by_us
                && matches!(
                    dialog.state(),
                    DialogState::Calling(_) | DialogState::Trying(_) | DialogState::Early(..)
                )
        })
}

/// Ask the session(s) the target names to hand their ringing call to `room`.
/// Returns the session that accepted, or why none did.
pub async fn claim(
    registry: &ActiveProxyCallRegistry,
    target: &PickupTarget,
    room: &str,
) -> Result<SipSessionHandle, String> {
    let (candidates, target_user) = match target {
        PickupTarget::Dialog { call_id } => (
            registry.get_handle_by_dialog(call_id).into_iter().collect(),
            None,
        ),
        PickupTarget::Extension(extension) => {
            // Oldest ringing call first: the one that has waited longest.
            let mut ringing: Vec<_> = registry
                .list_recent(usize::MAX)
                .into_iter()
                .filter(|entry| entry.status == ActiveProxyCallStatus::Ringing)
                .collect();
            ringing.sort_by_key(|entry| entry.started_at);
            let handles: Vec<SipSessionHandle> = ringing
                .iter()
                .filter_map(|entry| registry.get_handle(&entry.session_id))
                .collect();
            (handles, Some(extension.clone()))
        }
    };
    let mut last_error = "no call is ringing there".to_string();
    for handle in candidates {
        let (reply, accepted) = tokio::sync::oneshot::channel();
        if handle
            .send_command(CallCommand::Pickup {
                target_user: target_user.clone(),
                room: room.to_string(),
                reply,
            })
            .is_err()
        {
            continue;
        }
        match tokio::time::timeout(CLAIM_TIMEOUT, accepted).await {
            Ok(Ok(Ok(()))) => return Ok(handle),
            Ok(Ok(Err(error))) => last_error = error,
            Ok(Err(_)) | Err(_) => {}
        }
    }
    Err(last_error)
}

/// Tie the picked-up call and the picker's session together: once both have
/// been in `room`, whichever leaves first gets the other one hung up. When
/// the two never meet (the caller hung up meanwhile, the answer failed),
/// both are released. The task also ends when `cancel` fires (server
/// shutdown).
pub fn couple(
    registry: Arc<ActiveProxyCallRegistry>,
    conferences: Arc<crate::call::runtime::ConferenceServer>,
    ringing: SipSessionHandle,
    picker_session_id: String,
    room: String,
    cancel: CancellationToken,
) {
    crate::utils::spawn(async move {
        let room_id = crate::call::runtime::ConferenceId::from(room.as_str());
        let release_both = |reason: &str| {
            hang_up(&ringing, reason);
            if let Some(picker) = registry.get_handle(&picker_session_id) {
                hang_up(&picker, reason);
            }
        };
        // Phase 1: both parties reach the room (the peak is kept even when
        // one of them leaves again right away).
        let deadline = tokio::time::Instant::now() + JOIN_TIMEOUT;
        loop {
            let met = conferences
                .get_conference(&room_id)
                .await
                .is_some_and(|room| room.max_participants_seen >= 2);
            if met {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                warn!(%room, picker = %picker_session_id, "Pickup: parties never met; releasing both");
                release_both("pickup_failed");
                return;
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
        info!(%room, ringing = %ringing.session_id(), picker = %picker_session_id, "Pickup connected");
        // Phase 2: the first departure ends the call for the other side.
        loop {
            let both_present = conferences
                .get_conference(&room_id)
                .await
                .is_some_and(|room| room.participants.len() >= 2);
            if !both_present {
                break;
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = ringing.closed() => break,
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
        info!(%room, "Pickup: one side left; hanging up the other");
        release_both("pickup_partner_hangup");
        conferences.destroy_conference(&room_id).await.ok();
    });
}

fn hang_up(handle: &SipSessionHandle, reason: &str) {
    let _ = handle.send_command(CallCommand::Hangup(HangupCommand::local(
        reason,
        Some(CallRecordHangupReason::BySystem),
        None,
    )));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directed_extension_needs_a_configured_prefix_and_an_extension() {
        assert_eq!(
            directed_extension(Some("**"), "**201"),
            Some("201".to_string())
        );
        assert_eq!(
            directed_extension(Some("*8"), "*8alice"),
            Some("alice".to_string())
        );
        assert_eq!(directed_extension(Some("**"), "**"), None);
        assert_eq!(directed_extension(Some("**"), "201"), None);
        assert_eq!(directed_extension(Some(""), "201"), None);
        assert_eq!(directed_extension(None, "**201"), None);
    }
}
