use super::prelude::*;
use super::SipSession;
use crate::call::cookie::TransactionCookie;
use crate::proxy::active_call_registry::{ActiveProxyCallEntry, ActiveProxyCallStatus};
use rsipstack::dialog::dialog_layer::DialogLayer;
use rsipstack::transaction::key::TransactionRole;

/// Leave time to return a final NOTIFY before the desktop's 35-second wait expires.
const RELAYED_REFER_TIMEOUT: Duration = Duration::from_secs(30);

/// The attended-transfer pairing confirmed at REFER acceptance, while the
/// replaced dialog is still alive and its ownership provable (vendor review
/// 2026-12-18 2.1: the completion may run only at the final NOTIFY, when a
/// replaced dialog has already been torn down and de-registered). The value
/// belongs to ONE REFER — it names the dialog that REFER replaced — and is
/// consumed by [`SipSession::finish_attended_refer`].
#[derive(Debug, Clone)]
pub(super) struct FrozenAttendedPairing {
    pub main_session_id: String,
    pub consult_session_id: String,
    pub source_agent_id: String,
    /// Call-ID of the replaced dialog this pairing was confirmed for.
    pub replaced_dialog: String,
}

impl SipSession {
    /// Resolve and execute the raw REFER delivered to this session.
    pub(super) async fn handle_received_refer(
        &mut self,
        dialog_id: DialogId,
        request: rsipstack::sip::Request,
        transaction: rsipstack::dialog::dialog::TransactionHandle,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
    ) -> Result<()> {
        let Some(Dialog::Invite(dialog)) = self.server.dialog_layer.get_dialog(&dialog_id)
            .filter(|dialog| dialog.id() == dialog_id) else {
            transaction.reply(StatusCode::CallTransactionDoesNotExist).await?;
            return Ok(());
        };
        let targets: Vec<_> = request.headers.iter().filter_map(|header| match header {
            rsipstack::sip::Header::ReferTo(value) => Some(value.value().to_string()),
            rsipstack::sip::Header::Other(name, value) if name.eq_ignore_ascii_case("Refer-To") => Some(value.clone()),
            _ => None,
        }).collect();
        if targets.len() != 1 {
            transaction.reply(StatusCode::BadRequest).await?;
            return Ok(());
        }
        let refer_to = targets[0].trim().trim_start_matches('<').trim_end_matches('>').to_string();
        let mut refer_to = refer_to;
        if !dialog.state().is_confirmed() || self.leg_id_for_dialog(&dialog_id.to_string()).is_none() {
            transaction.reply(StatusCode::CallTransactionDoesNotExist).await?;
            return Ok(());
        }
        // Preserve an already known agent identity only when this leg refers.
        // This does not classify ordinary dialed legs or query their Contact URIs.
        if let Some(leg_id) = self.leg_id_for_dialog(&dialog_id.to_string()) {
            let selected = self.resolve_transfer_leg();
            let mut agent_id = self.legs.get(&leg_id).and_then(|leg| leg.agent_id.clone());
            if agent_id.is_none() && leg_id == selected {
                agent_id = self.pinned_agent_id().or_else(|| self.session_ext_get("agent_id"));
            }
            if let Some(agent_id) = agent_id {
                if let Some(leg) = self.legs.get_mut(&leg_id) {
                    if leg.agent_id.is_none() { leg.agent_id = Some(agent_id); }
                }
            }
        }
        transaction.reply(StatusCode::Accepted).await?;
        info!(session_id = %self.id, %dialog_id, %refer_to, "Inbound REFER received by session");
        let t_refer = std::time::Instant::now();
        let (target_uri, replaces_header) = Self::parse_refer_to(&refer_to);
        let conference_target = self.server.conference_server.list_conferences_detail().await.into_iter()
            .any(|room| room.focus_uri.as_deref() == Some(target_uri.as_str()));
        if conference_target && replaces_header.is_some() {
            SipSession::notify_refer_bounded(&dialog, StatusCode::NotImplemented, "terminated;reason=noresource").await?;
            return Ok(());
        }
        // P1a: a locally registered target rings directly, bypassing route
        // rules (mirrors the inbound INVITE locator-first order).
        let locator_direct = !conference_target
            && Self::refer_target_locally_registered(&self.server, &target_uri).await;
        // R1: resolve app targets for BOTH refer flavors; an attended REFER
        // to an app runs the in-session hand-off like the blind path.
        let app_target = if !conference_target && !locator_direct {
            match Self::resolve_refer_app_target(
                &self.server, &self.context.session_id, &target_uri, &TransactionCookie::default(),
            ).await {
                Ok(target) => target,
                Err((code, reason)) if replaces_header.is_none() => {
                    warn!(session_id = %self.id, %reason, code, "Failed to resolve REFER target");
                    SipSession::notify_refer_bounded(&dialog, StatusCode::from(code), "terminated;reason=noresource").await?;
                    return Ok(());
                }
                // Attended: on lookup failure fall through to the room path.
                Err((code, reason)) => {
                    warn!(session_id = %self.id, %reason, code, "REFER app target lookup failed; falling back to room path");
                    None
                }
            }
        } else { None };
        info!(session_id = %self.id, elapsed_ms = t_refer.elapsed().as_millis() as u64,
            locator_direct, attended = replaces_header.is_some(),
            app_target = app_target.as_deref().unwrap_or("<direct-sip>"),
            "REFER stage: target resolved");
        if let Some(replaces) = replaces_header.as_deref() {
            // This actor cannot answer a command queued to itself. Reject
            // self-owned Replaces before querying the answered consult party.
            let call_id = replaces.split(';').next().unwrap_or_default().trim();
            if self.server.active_call_registry.get_handle_by_dialog(call_id)
                .is_some_and(|owner| owner.session_id() == self.context.session_id)
            {
                SipSession::notify_refer_bounded(&dialog, StatusCode::NotImplemented, "terminated;reason=noresource").await?;
                return Ok(());
            }
            // Bounded: the sender's contact may be stale; a doomed NOTIFY
            // must not starve the session loop.
            if let Err(error) = SipSession::notify_refer_bounded(&dialog, StatusCode::Trying, "active").await {
                warn!(session_id = %self.id, error = %error, "REFER NOTIFY (Trying) failed; continuing transfer");
            }
            if let Some(app_target) = app_target {
                // The R1 hand-off (the customer enters the app) is only
                // correct while the consult is still INSIDE the application.
                // A queue/IVR consult that has already DISPATCHED to an
                // agent who answered must complete via the RFC 3891 takeover:
                // the hand-off would tear the answered consult (target hung),
                // release the transferor, and re-queue the customer on hold
                // music (production 2026-11-16: complete-transfer to a
                // queue-dispatched consult target dropped both legs).
                match Self::replaced_consult_answered_party(&self.server, replaces).await {
                    Some(party) => {
                        let is_registered_agent = if let Some(registry) = self.server.agent_registry.as_ref() {
                            // Direct await (same pattern as the dial-time
                            // exclusion guard below): a block_on would park
                            // the session actor's thread while the registry
                            // lookup awaits the same runtime.
                            registry.resolve_dial_target_agent(&party.endpoint_user).await.is_some()
                        } else {
                            false
                        };
                        if !is_registered_agent {
                            // Application leg still owns the consult (IVR
                            // prompt playing / queue ringing): the 09-29
                            // hand-off semantics stay.
                            return self.handle_inbound_refer(
                                dialog_id, app_target,
                                Self::refer_application_headers(request.headers.iter()), callee_state_rx,
                            ).await;
                        }
                        info!(
                            session_id = %self.id,
                            party = %party.endpoint_user,
                            %app_target,
                            "attended REFER to app target: consult already answered by a registered agent — Replaces takeover wins over the app hand-off"
                        );
                        // Rewrite the Refer-To onto the real consulted party
                        // (keep host + Replaces query): the relayed REFER,
                        // the transferee's INVITE(Replaces) Request-URI, the
                        // takeover endpoint match and the transferred-call
                        // markers all key off it.
                        refer_to = Self::retarget_refer_to_user(&refer_to, &party.endpoint_user);
                    }
                    None => {
                        return self.handle_inbound_refer(
                            dialog_id, app_target,
                            Self::refer_application_headers(request.headers.iter()), callee_state_rx,
                        ).await;
                    }
                }
            }
            return self
                .handle_refer_replaces(&dialog_id, replaces, &refer_to)
                .await;
        }
        let in_session = replaces_header.is_none()
            && (conference_target || app_target.is_some() || self.server.proxy_config.load().inbound_refer_in_session);
        if in_session {
            return self.handle_inbound_refer(
                dialog_id, app_target.unwrap_or(target_uri),
                Self::refer_application_headers(request.headers.iter()), callee_state_rx,
            ).await;
        }
        let original_handle = self.server.active_call_registry.get_handle(&self.context.session_id)
            .ok_or_else(|| anyhow!("REFER session is no longer registered"))?;
        // The explicitly configured legacy blind-transfer path retains
        // its existing external execution. Blind in-session REFER is owned
        // entirely by SipSession after the event above.
        let dialog_layer = self.server.dialog_layer.clone();
        let refer_to_clone = refer_to.clone();
        let server = self.server.clone();
        let original_session_id = original_handle.session_id().to_string();
        let root_session_id = self.root_session_id_str();
        crate::utils::spawn(async move {
            info!("Spawned inbound REFER background task");

            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

            info!("Sending NOTIFY 100 Trying for REFER");
            match Self::send_refer_notify(&dialog_layer, &dialog_id, 100, "Trying", &refer_to_clone)
                .await
            {
                Ok(_) => info!("Sent NOTIFY 100 Trying for REFER"),
                Err(e) => {
                    warn!(error = %e, "Failed to send NOTIFY 100 Trying");
                    return;
                }
            }

            let (target_uri, _) = Self::parse_refer_to(&refer_to_clone);

            let result = Self::execute_inbound_refer_transfer(
                &server, &original_handle, &original_session_id, &root_session_id,
                &target_uri,
            ).await;

            let (notify_status, notify_reason) = match result {
                Ok(_) => (200, "OK"),
                Err((status, ref reason)) => {
                    warn!(status = status, reason = %reason, "Inbound REFER transfer failed");
                    (status, reason.as_str())
                }
            };

            if let Err(e) = Self::send_refer_notify(
                &dialog_layer,
                &dialog_id,
                notify_status,
                notify_reason,
                &refer_to_clone,
            )
            .await
            {
                warn!(error = %e, "Failed to send final NOTIFY for REFER");
            } else {
                info!(status = notify_status, "Sent final NOTIFY for REFER");
            }

            // Only this legacy blind-transfer path needs an external transfer event.
            // In-session REFER emits its event from the session.
            if notify_status == 200
                && let Some(ref gw) = server.rwi_gateway
            {
                let g = gw.read();
                g.send_to_owner(&crate::rwi::CallTransferred {
                    call_id: original_session_id.clone(),
                    transfer_target: Some(refer_to_clone.clone()),
                    transfer_target_type: crate::call::transfer_target_kind(&refer_to_clone),
                    transfer_source: g
                        .meta_store
                        .get_sync(&original_session_id)
                        .and_then(|m| m.transfer_source),
                    direction: g
                        .meta_store
                        .get_sync(&original_session_id)
                        .and_then(|m| m.direction),
                });
            }
        });

        Ok(())
    }

    /// Capabilities belong to the peer being handed the REFER. Only the
    /// original inbound caller can inherit the ingress trunk configuration.
    fn relay_transfer_refer_supported(
        &self,
        peer_leg: &LegId,
        transferee_ua: Option<&str>,
    ) -> bool {
        if transferee_ua.is_some_and(|ua| ua.to_ascii_lowercase().contains("restsend")) {
            return true;
        }
        if peer_leg.as_str() != "caller" {
            return false;
        }
        let Some(peer_ip) = self
            .context
            .cookie
            .get_extension::<crate::call::CallerPeerContext>()
            .and_then(|p| {
                p.0.split(':').next().and_then(|ip| ip.parse::<std::net::IpAddr>().ok())
            })
        else {
            return false;
        };
        let from_user = self
            .meta
            .routed_caller
            .clone()
            .or_else(|| Some(self.context.original_caller.clone()))
            .and_then(|u| {
                u.split('@').next().map(|s| s.trim_start_matches("sip:").to_string())
            });
        let to_user = self
            .context
            .original_callee
            .split('@')
            .next()
            .map(|s| s.trim_start_matches("sip:").to_string());
        let trunk = self.server.data_context.resolve_inbound_trunk_by_ip(
            &peer_ip,
            from_user.as_deref(),
            to_user.as_deref(),
        );
        trunk
            .and_then(|t| self.server.data_context.get_trunk(&t.name))
            .map(|cfg| cfg.refer_replaces)
            .unwrap_or(false)
    }

    /// Relay the attended-transfer REFER to the transferee UA on the source
    /// dialog: `REFER(Refer-To=<target?Replaces=<consult dialog>>)`. The
    /// transferee executes the standard role — dial the Refer-To target with
    /// the Replaces header — and the replacement attaches in-session on this
    /// node as a normal bridge (no conference room).
    async fn relay_transfer_refer(
        &mut self,
        peer_leg: &LegId,
        peer_dialog: &InviteDialog,
        refer_to: &str,
    ) -> Result<()> {
        // The original Refer-To names the transfer target with the Replaces
        // parameter identifying the dialog to be replaced (the consult
        // dialog), and the transferee dials that target itself (RFC 5589
        // auto mode). The host it carries is usually the branded realm — a
        // registrar domain that may have no UDP/TCP SIP route at all
        // (WSS-only deployments). restsend-family engines ride their own
        // registrar transport regardless of the URI host, but a third-party
        // datagram UA (baresip / PSTN-style) dials `host:5060` literally —
        // against a WSS-only realm that destination never reaches us, the
        // REFER relay then times out (~15s) and the transfer dies with a
        // failure NOTIFY.
        //
        // Point the target at the address this node advertised as its
        // Contact ON THIS TRANSFEREE DIALOG (the snapshot's local_contact:
        // NAT/advertise-aware, so a cluster egress domain when configured
        // and the local listener otherwise) — the same address the
        // transferee already targets for in-dialog requests here, so it is
        // provably dialable. Fall back to the cluster advertise address,
        // then leave the target untouched when neither exists. The Replaces
        // identity (Call-ID + tags) is host-agnostic, so the takeover match
        // is unchanged, and the delegated cross-node routing carries the
        // INVITE(Replaces) to the node owning the consult dialog.
        let advertised = peer_dialog
            .snapshot()
            .local_contact
            .map(|uri| uri.host_with_port.to_string());
        let refer_to = match advertised.or_else(|| {
            self.server
                .cluster_self_addr
                .clone()
                .map(|addr| addr.to_string())
        }) {
            Some(host_port) => Self::rewrite_refer_to_host(refer_to, &host_port),
            None => refer_to.to_string(),
        };
        // Stamp the trunk correlation header ([proxy].session_id_default_header
        // / trunk `session_id_header`) with the ROOT session id so the
        // transferee's takeover INVITE re-enters under the SAME logical call.
        // AudioCodes-style SBCs relay unknown in-dialog REFER headers onto the
        // INVITE they generate; the custom header is the only correlation
        // channel when the re-entry carries no Replaces ties (e.g. a transfer
        // back into a queue extension over the trunk). Mirrors the standalone
        // REFER execution branch below.
        let mut relay_headers: Vec<rsipstack::sip::Header> = Vec::new();
        let remote_uri = peer_dialog.snapshot().remote_uri;
        let relay_target = crate::call::Location {
            aor: remote_uri.clone(),
            ..Default::default()
        };
        if let Some(name) = self
            .server
            .outbound_session_id_header(None, &relay_target, &remote_uri)
            .await
            && let Some(root) =
                crate::call::session_id::normalize_custom(&self.context.session_id)
        {
            crate::call::session_id::set_correlation_header(
                &mut relay_headers,
                &name,
                &root,
            );
            info!(
                session_id = %self.context.session_id,
                header = %name,
                "Transfer REFER relay stamped with the trunk correlation header"
            );
        }
        let response = peer_dialog
            .refer(refer_to.clone(), Some(relay_headers), None)
            .await
            .map_err(|e| anyhow!("REFER relay failed: {e}"))?;
        let code = response
            .as_ref()
            .map(|r| u16::from(r.status_code().clone()))
            .unwrap_or(202);
        if !(200..300).contains(&code) {
            return Err(anyhow!("Transferee rejected the REFER with {code}"));
        }
        info!(
            session_id = %self.context.session_id,
            call_id = %peer_dialog.id().call_id,
            leg_id = %peer_leg,
            direction = "pbx_to_transferee",
            refer_to = %refer_to,
            code,
            "Transfer REFER relayed to the transferee UA (REFER-Replaces chain)"
        );
        Ok(())
    }

    /// Resolve session ownership by bare Call-ID, then validate the SIP dialog
    /// with Replaces tags. The registry key convention is unchanged.
    pub(super) async fn handle_refer_replaces(
        &mut self,
        source_dialog: &DialogId,
        replaces: &str,
        refer_to_raw: &str,
    ) -> Result<()> {
        let result: Result<(), (u16, String)> = async {
            let mut fields = replaces.split(';');
            let call_id = fields.next().unwrap_or_default().trim();
            let mut to_tag = None;
            let mut from_tag = None;
            let mut early_only = false;
            for field in fields {
                let field = field.trim();
                if field.eq_ignore_ascii_case("early-only") { early_only = true; }
                if let Some((name, value)) = field.split_once('=') {
                    if name.eq_ignore_ascii_case("to-tag") { to_tag = Some(value.to_string()); }
                    if name.eq_ignore_ascii_case("from-tag") { from_tag = Some(value.to_string()); }
                }
            }
            let (Some(local_tag), Some(remote_tag)) = (to_tag, from_tag) else {
                return Err((400, "Replaces requires both dialog tags".into()));
            };
            // Confirm the pairing while the replaced dialog is still alive
            // on its home node. Nothing here decides the transfer: a miss,
            // a timeout or an unprovable relationship only leaves the
            // completion without its pairing object (fail-closed).
            self.freeze_attended_pairing(source_dialog, call_id).await;
            // Cross-node: the consult dialog may be homed on a PEER node — the
            // consulting agent REGISTERs through its own node, so the dialog
            // lives there while this REFER arrives on the transferee's home
            // node. That is fine: the REFER is relayed to the transferee and
            // the transferee's INVITE(Replaces) routes to the dialog's home
            // node through normal routing (call.rs delegates when the
            // dialog's local client dialog is present). Production
            // 2026-11-14: 481 here dropped the whole call on the dual-node
            // cluster.
            let owner = self.server.active_call_registry.get_handle_by_dialog(call_id);
            let cross_node = owner.is_none();
            let target_dialog = DialogId { call_id: call_id.into(), local_tag, remote_tag };
            // The dialog-side checks only apply when the consult dialog is
            // homed locally (they would wrongly 481 a peer-homed dialog that
            // this node can still hand off via routing).
            let dialog = self.server.dialog_layer.get_dialog(&target_dialog);
            if let Some(dialog) = &dialog {
                if !dialog.state().is_confirmed() || early_only {
                    tracing::warn!(
                        session_id = %self.context.session_id,
                        state = ?dialog.state(), early_only,
                        "Replaces target dialog not established (diagnostic)"
                    );
                    return Err((486, "Replaces requires an established consultation".into()));
                }
            } else if !cross_node {
                return Err((481, "Replaces tags do not match a local dialog".into()));
            }
            // Queue dispatch and replacement agents use dynamic leg IDs.
            // Accept the caller or the currently selected callee, while keeping
            // consultation and retired dialogs outside this transfer path.
            let transferor = self.resolve_transfer_leg();
            let from_primary_leg = self.caller_dialog.as_ref()
                .is_some_and(|dialog| dialog.id() == *source_dialog)
                || self.legs.get_dialog(&transferor)
                    .is_some_and(|dialog| dialog.id() == *source_dialog);
            if !from_primary_leg {
                return Err((481, "REFER must originate from a party of this call".into()));
            }
            if self.meta.transfer_in_progress || self.conference.is_some()
                || self.pending_relayed_refer.is_some()
            {
                return Err((491, "Call is already transferring or in a conference".into()));
            }
            let source_is_caller = self.caller_dialog.as_ref()
                .is_some_and(|dialog| dialog.id() == *source_dialog);
            let peer_leg = if source_is_caller { transferor } else { LegId::from("caller") };
            let peer_dialog = if source_is_caller {
                self.legs.get_dialog(&peer_leg).and_then(|dialog| match dialog {
                    Dialog::Invite(invite) => Some(invite.clone()),
                    _ => None,
                })
            } else {
                self.caller_dialog.clone()
            };
            let peer_ua = peer_dialog.as_ref().and_then(|dialog| match dialog.role() {
                TransactionRole::Server => get_header_value(&dialog.initial_request().headers, "User-Agent"),
                TransactionRole::Client => match dialog.state() {
                    DialogState::Confirmed(_, response) => get_header_value(&response.headers, "User-Agent"),
                    _ => None,
                },
            });
            // An outbound PSTN customer already has an established media leg.
            // With both sessions here, PBX owns the handoff between existing legs.
            let outbound_trunk = source_is_caller
                && (self.context.dialplan.direction == crate::call::DialDirection::Outbound
                    || self.context.dialplan.extensions.get::<crate::call::OutboundTrunkContext>().is_some());
            let relay_enabled = self.server.proxy_config.load().refer_replaces_relay;
            let relay = relay_enabled && (cross_node || (!outbound_trunk
                && self.relay_transfer_refer_supported(&peer_leg, peer_ua.as_deref())));
            info!(
                session_id = %self.id,
                call_id = %source_dialog.call_id,
                leg_id = %peer_leg,
                direction = "pbx_to_peer",
                cross_node,
                outbound_trunk,
                peer_ua = peer_ua.as_deref().unwrap_or("<none>"),
                relay,
                "Attended REFER path selected"
            );
            // dial-time exclusion: the transfer/consult target agent in break (Away)
            // or after-call work (Wrapup) must not be rung — reject the REFER here
            // (the failed NOTIFY keeps the transferor on the call; the
            // customer never leaves the current agent). Non-agent targets
            // (external numbers, queues, IVRs) are untouched — their
            // admission is the dispatcher's business.
            //
            // dial-time exclusion: the transfer/consult target agent in break (Away)
            // or after-call work (Wrapup) must not be rung — refuse the REFER (the
            // Err -> failure NOTIFY keeps the transferor on the call; the
            // customer never leaves the current agent). Checked here with a
            // direct await inside this async block — a block_on would park
            // the session actor's thread while the registry lookup awaits
            // the same runtime (deadlock; the ACW queue_e2e case hung
            // 30min). Non-agent targets (external numbers, queues, IVRs)
            // are untouched.
            let refer_target_user = rsipstack::sip::Uri::try_from(
                refer_to_raw.split(['?', ';']).next().unwrap_or(""),
            )
            .ok()
            .and_then(|uri| uri.user().map(|u| u.to_string()));
            if let Some(target_user) = refer_target_user
                && let Some(registry) = self.server.agent_registry.as_ref()
                && let Some(target_agent_id) = registry.unavailable_transfer_target(&target_user).await
            {
                warn!(
                    session_id = %self.id,
                    target_user = %target_user,
                    target_agent = %target_agent_id,
                    "REFER target is on break/after-call work — transfer refused (consulted agents must not be dialed)"
                );
                return Err((
                    480,
                    "transfer target is on break or after-call work".into(),
                ));
            }
            if relay && let Some(peer_dialog) = peer_dialog {
                let deadline = tokio::time::Instant::now() + RELAYED_REFER_TIMEOUT;
                self.meta.transfer_in_progress = true;
                self.sync_rtp_timeout_pause();
                let outcome = self.relay_transfer_refer(&peer_leg, &peer_dialog, refer_to_raw).await;
                self.meta.transfer_in_progress = false;
                self.sync_rtp_timeout_pause();
                match outcome {
                    Ok(()) => {
                        self.pending_relayed_refer = Some(super::session::PendingRelayedRefer {
                            source_dialog: source_dialog.clone(),
                            transferee_dialog: peer_dialog.id(),
                            refer_to: refer_to_raw.to_string(),
                            replaces: replaces.to_string(),
                            deadline,
                        });
                        return Ok(());
                    }
                    Err(error) => {
                        warn!(
                            session_id = %self.id,
                            call_id = %source_dialog.call_id,
                            leg_id = %peer_leg,
                            direction = "pbx_to_peer",
                            %error,
                            "REFER relay failed; attempting PBX attended handoff"
                        );
                    }
                }
            }
            self.run_transfer_room_fallback(source_dialog, replaces)
                .await
        }.await;
        let status = match result {
            // A relayed 202 means there is still no result to publish.
            Ok(())
                if self
                    .pending_relayed_refer
                    .as_ref()
                    .is_some_and(|pending| pending.source_dialog == *source_dialog) =>
            {
                return Ok(());
            }
            Ok(()) => 200,
            Err((status, reason)) => {
                warn!(session_id = %self.id, call_id = %source_dialog.call_id,
                    leg = "transferor", direction = "transferor_to_pbx",
                    %reason, status, "Attended REFER failed");
                status
            }
        };
        self.finish_attended_refer(source_dialog, refer_to_raw, status)
            .await;
        Ok(())
    }

    pub(super) async fn finish_attended_refer(
        &mut self,
        source_dialog: &DialogId,
        refer_to: &str,
        status: u16,
    ) {
        if (200..300).contains(&status) {
            let target_uri = refer_to.split('?').next().unwrap_or(refer_to).to_string();
            let transferor_leg = self.leg_id_for_dialog(&source_dialog.to_string());
            let source = if let Some(leg) = transferor_leg.as_ref() {
                self.transfer_source_snapshot(leg).await
            } else {
                None
            };
            // An agent-home child owns only the departing seat. The
            // dispatcher retains the customer's independent hangup reason.
            let owns_departing_seat = self.meta.child_leg_role.as_deref() == Some("agent")
                && transferor_leg
                    .as_ref()
                    .is_some_and(|leg| leg.as_str() == "callee");
            if owns_departing_seat {
                self.meta
                    .hangup_reason
                    .get_or_insert(crate::callrecord::CallRecordHangupReason::ByRefer);
            }
            self.stash_transfer_source(source.clone());
            self.mark_transferred_with(Some(serde_json::json!({"target": target_uri, "kind": "sip"})));
            // Attended-transfer completion publishes the pairing confirmed at
            // REFER acceptance (M, Q, A) — and only the one that belongs to
            // THIS REFER: a value naming another replaced dialog is dropped.
            // No pairing was confirmed → the plain callback, never a guess.
            let attended_transfer = self.take_frozen_pairing(refer_to).map(|frozen| {
                crate::rwi::event::AttendedTransfer {
                    operation_id: uuid::Uuid::new_v4(),
                    main_session_id: frozen.main_session_id,
                    consult_session_id: frozen.consult_session_id,
                    source_agent_id: frozen.source_agent_id,
                    committed_at: chrono::Utc::now(),
                }
            });
            let transfer = crate::rwi::CallTransferred {
                call_id: self.context.session_id.clone(),
                transfer_target: Some(target_uri),
                transfer_target_type: Some("sip".into()),
                transfer_source: source,
                direction: self.transfer_event_direction(),
            };
            if let Some(gateway) = self.server.rwi_gateway.as_ref() {
                let mut event = crate::rwi::RwiEvent::from_spec(&transfer, None);
                // Advertise the fallback only when this actor still owns the
                // departing seat's corresponding REFER hangup.
                if owns_departing_seat
                    && matches!(self.meta.hangup_reason, Some(crate::callrecord::CallRecordHangupReason::ByRefer))
                    && !self.child_role_hangup_reported.load(std::sync::atomic::Ordering::Relaxed)
                    && transfer.transfer_source.as_ref().is_some_and(|source| {
                        source.source_type == "agent" && source.agent_id.is_some()
                    })
                {
                    event.payload["release_companion"] = serde_json::Value::Bool(true);
                }
                if let Some(attended_transfer) = attended_transfer {
                    event.payload["attended_transfer"] = serde_json::json!(attended_transfer);
                }
                gateway.read().send_flat_to_owner(&event);
            }
        }
        if let Some(Dialog::Invite(dialog)) = self.server.dialog_layer.get_dialog(source_dialog) {
            if let Err(error) = Self::notify_refer_bounded(
                &dialog,
                StatusCode::from(status),
                "terminated;reason=noresource",
            )
            .await
            {
                warn!(session_id = %self.id, call_id = %source_dialog.call_id,
                    leg = "transferor", direction = "pbx_to_transferor", %error, status,
                    "Failed to send final attended REFER NOTIFY");
            } else {
                info!(session_id = %self.id, call_id = %source_dialog.call_id,
                    leg = "transferor", direction = "pbx_to_transferor",
                    status, "Sent final attended REFER NOTIFY");
            }
        }
    }

    /// Take the pairing confirmed for the REFER described by `refer_to`, if
    /// any: the value is consumed once, and only when it names the dialog
    /// this REFER replaced.
    fn take_frozen_pairing(&mut self, refer_to: &str) -> Option<FrozenAttendedPairing> {
        let (_, replaces) = Self::parse_refer_to(refer_to);
        let replaces_call_id = replaces?
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_string();
        let frozen = self
            .extensions
            .write()
            .remove::<FrozenAttendedPairing>()?;
        (frozen.replaced_dialog == replaces_call_id).then_some(frozen)
    }

    /// Confirm the pairing at REFER acceptance, while the replaced dialog is
    /// still alive and its ownership provable — locally, else through the
    /// consult link its home node published to the shared registry at dialog
    /// creation (one bounded read). Every acceptance starts clean: the
    /// previous REFER's value never outlives it, and an unconfirmable
    /// relationship confirms nothing.
    pub(super) async fn freeze_attended_pairing(
        &mut self,
        source_dialog: &DialogId,
        replaces_call_id: &str,
    ) -> Option<FrozenAttendedPairing> {
        self.extensions
            .write()
            .remove::<FrozenAttendedPairing>();
        let transferor_leg = self.leg_id_for_dialog(&source_dialog.to_string())?;
        let source = self.transfer_source_snapshot(&transferor_leg).await;
        let agent_id = source
            .as_ref()?
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())?
            .to_string();
        let (main_session_id, consult_session_id) =
            self.resolve_attended_roles(replaces_call_id).await?;
        let frozen = FrozenAttendedPairing {
            main_session_id,
            consult_session_id,
            source_agent_id: agent_id,
            replaced_dialog: replaces_call_id.to_string(),
        };
        self.extensions.write().insert(frozen.clone());
        Some(frozen)
    }

    /// Resolve the roles of an attended REFER whose Replaces names
    /// `replaces_call_id`. Both directions rest on one recorded fact — which
    /// main call the replaced dialog's session consults on — so the roles
    /// never depend on which side sent the REFER:
    ///
    /// - main-side REFER (arriving on M): the replaced dialog's session must
    ///   be a consult of THIS main (its recorded parent is this main's
    ///   logical root); Q is that session;
    /// - consult-side REFER (arriving on Q): the replaced dialog IS the main;
    ///   its logical root must equal the parent Q recorded.
    ///
    /// No recorded parent means the roles cannot be proven and nothing is
    /// paired — never a guess, never a swapped M/Q. `main_session_id` is
    /// always the logical root the consult side recorded, and
    /// `consult_session_id` the session id its own events report.
    async fn resolve_attended_roles(
        &self,
        replaces_call_id: &str,
    ) -> Option<(String, String)> {
        let self_logical = self.logical_root_of_session(&self.context.session_id);
        let recorded_parent = self.meta.consult_parent_session_id.as_deref();
        let consult_side = recorded_parent
            .is_some_and(|parent| parent != self.context.session_id.as_str());
        // The replaced dialog's session and the consult parent it recorded.
        // A dialog not homed here is read from the shared registry — ONE
        // bounded primary-key read, and never from another node. Which row
        // answers depends on the side: the consult link the consult's node
        // published for its caller dialog (main-side), or the main dialog's
        // own row (consult-side — a main call publishes no link).
        let lookup_key = if consult_side {
            replaces_call_id.to_string()
        } else {
            crate::call::runtime::SessionInfo::consult_link_key(replaces_call_id)
        };
        let (replaced_session, replaced_parent) = match self
            .server
            .active_call_registry
            .get_handle_by_dialog(replaces_call_id)
            .map(|handle| handle.session_id().to_string())
        {
            Some(session_id) => {
                let parent = self
                    .server
                    .rwi_gateway
                    .as_ref()
                    .and_then(|gateway| gateway.read().meta_store.get_sync(&session_id))
                    .and_then(|meta| meta.consult_parent_session_id);
                (session_id, parent)
            }
            None => {
                let lookup = self.server.session_registry.lookup_checked(&lookup_key);
                match tokio::time::timeout(Self::SHARED_REGISTRY_LOOKUP_BUDGET, lookup).await {
                    Ok(Ok(Some(info))) => (
                        info.canonical_session_id().to_string(),
                        info.consult_parent().map(str::to_string),
                    ),
                    _ => return None,
                }
            }
        };
        if consult_side {
            // The shared row names the main's session id — the value the
            // consult side recorded whenever the main is a root or an
            // adopted leg; anything else does not match and stays unpaired.
            let main = self.logical_root_of_session(&replaced_session);
            return (recorded_parent == Some(main.as_str()))
                .then_some((main, self.context.session_id.clone()));
        }
        (replaced_parent.as_deref() == Some(self_logical.as_str()))
            .then_some((self_logical, replaced_session))
    }

    /// Execute the transfer-room fallback for an attended REFER: merge the
    /// customer (the source dialog's peer leg) and the consult target (the
    /// replaced session's dialog leg) into a temporary room, bind the
    /// cross-session hold path, and roll back atomically on any failure.
    /// Shared by the non-relayed REFER path and the relayed REFER's failure
    /// cascade (the transferee declined or the replacement never answered).
    pub(super) async fn run_transfer_room_fallback(
        &mut self,
        source_dialog: &DialogId,
        replaces: &str,
    ) -> Result<(), (u16, String)> {
        let mut fields = replaces.split(';');
        let call_id = fields.next().unwrap_or_default().trim().to_string();
        let mut to_tag = None;
        let mut from_tag = None;
        for field in fields {
            let field = field.trim();
            if let Some((name, value)) = field.split_once('=') {
                if name.eq_ignore_ascii_case("to-tag") {
                    to_tag = Some(value.to_string());
                }
                if name.eq_ignore_ascii_case("from-tag") {
                    from_tag = Some(value.to_string());
                }
            }
        }
        let (Some(local_tag), Some(remote_tag)) = (to_tag, from_tag) else {
            return Err((400, "Replaces requires both dialog tags".into()));
        };
        let target_dialog = DialogId { call_id, local_tag, remote_tag };
        let Some(owner) = self
            .server
            .active_call_registry
            .get_handle_by_dialog(&target_dialog.call_id)
        else {
            // Cross-node: the room fallback needs the consult dialog's
            // session locally; a peer-homed dialog can only complete via
            // the relay (which already failed above). Fail loud.
            return Err((
                503,
                "consult dialog homed on a peer node and REFER relay failed".into(),
            ));
        };
        let room = crate::call::runtime::ConferenceId::from(format!("transfer-{}", uuid::Uuid::new_v4()));
        let manager = self.server.conference_server.manager_raw().clone();
        manager.create_conference(room.clone(), Some(2)).await.map_err(|e| (500, e.to_string()))?;
        self.meta.transfer_in_progress = true;
        self.sync_rtp_timeout_pause();
        let binding_deadline = tokio::time::Instant::now() + RELAYED_REFER_TIMEOUT;
        let mut room_committed = false;
        let result: Result<()> = async {
            let local_leg = self.handle_join_conference_peer(room.0.clone(), source_dialog.clone()).await?;
            let (reply, completed) = tokio::sync::oneshot::channel();
            owner.send_command(crate::call::domain::CallCommand::JoinConferencePeer {
                conference_id: room.0.clone(), dialog_id: target_dialog, reply,
            })?;
            let remote_leg = tokio::time::timeout(std::time::Duration::from_secs(10), completed)
                .await.map_err(|_| anyhow!("Consultation session did not complete the attachment"))??
                .map_err(|error| anyhow!(error))?;
            if self.caller_dialog.as_ref().is_none_or(|dialog| dialog.state().is_terminated()) {
                return Err(anyhow!("Caller left before transfer completed"));
            }
            let remote_participant = LegId::from(format!("{}-{}", owner.session_id(), remote_leg));
            // Bind the cross-session hold path: after the transferor
            // departs, each session's in-session bridged peer is the
            // retired consult dialog — hold/unhold for the room peer must
            // route to the partner session (its own proven propagate
            // path applies the hold re-INVITE + hold music on the leg).
            let cmd_tx = self
                .cmd_tx
                .clone()
                .ok_or_else(|| anyhow!("Session command queue is closed"))?;
            let partner_commands = owner.command_sender();
            let transferor_agent = match self.leg_id_for_dialog(&source_dialog.to_string()) {
                Some(leg) => self.transfer_source_snapshot(&leg).await.and_then(|source| source.agent_id),
                None => None,
            };
            let root_session_id = self.root_session_id_str();
            let original_parties = self.server.rwi_gateway.as_ref().and_then(|gateway| {
                let meta = gateway.read().meta_store.get_sync(&self.context.session_id)?;
                let root = meta.root.unwrap_or_default();
                Some(crate::rwi::RootCallInfo {
                    call_id: Some(root_session_id.clone()),
                    caller_name: root.caller_name.or(meta.caller_name),
                    callee_name: root.callee_name.or(meta.callee_name),
                    ..Default::default()
                })
            });
            // Do not commit teardown ownership if the peer cannot accept
            // the binding. No fallible send remains after the commit.
            let permit = partner_commands
                .clone()
                .try_reserve_owned()
                .map_err(|e| anyhow!("Failed to reserve transfer partner command: {e}"))?;
            let local_participant = self.participant_leg(&local_leg);
            manager.bind_transfer_owner(&room, &local_participant, &remote_participant)?;
            room_committed = true;
            // Which session's room leg is the retained (consult target) leg?
            // The two rooms legs are `opposite(REFER dialog)` (ours) and
            // `opposite(Replaces dialog)` (the owner's). When the REFER rode
            // the consult dialog — this session IS the consult session
            // (`dial_leg_role = consult`, stamped from the device's UUI
            // `leg=consult`) — our room leg is the retained one and the
            // commit duty runs HERE; the owner only binds the hold path.
            // Otherwise (REFER on the original dialog, Replaces naming the
            // consult dialog) the owner's room leg is the retained one and
            // the owner keeps the duty (the established behavior).
            // Production 2026-11-26: the duty rode the binding blindly and
            // died on the customer-side leg, so CCF never saw the handoff
            // fact and the consult target never received its talk edge.
            let consult_side = self.meta.dial_leg_role.as_deref() == Some("consult");
            let (completion, bound) = tokio::sync::oneshot::channel();
            permit.send(crate::call::domain::CallCommand::BindTransferPartner {
                cmd_tx,
                partner_session: self.id.to_string(),
                root_session_id: root_session_id.clone(),
                direction: self.context.dialplan.direction,
                transferor_agent: transferor_agent.clone(),
                original_parties: original_parties.clone(),
                their_leg: local_leg.clone(),
                execute_commit: !consult_side,
                completion: Some(completion),
            });
            self.bind_transfer_partner(
                partner_commands,
                owner.session_id().to_string(),
                remote_leg.clone(),
            );
            if consult_side {
                self.run_retained_commit(
                    &local_leg, root_session_id, self.context.dialplan.direction,
                    transferor_agent, original_parties,
                );
            }
            match tokio::time::timeout_at(binding_deadline, bound).await {
                Ok(result) => {
                    result?.map_err(|error| anyhow!(error))?;
                    info!(session_id = %self.id, peer_session = %owner.session_id(),
                        %local_leg, %remote_leg, "Transfer partner bound — hold/unhold routes cross-session");
                }
                Err(_) => {
                    // The conference manager owns the media commit. A delayed
                    // local command still runs if both committed legs remain.
                    let still_connected = manager.get_conference(&room).await.is_some_and(|state| {
                        state.is_host(&local_participant)
                            && state.participants.contains_key(&local_participant)
                            && state.participants.contains_key(&remote_participant)
                    });
                    if !still_connected {
                        return Err(anyhow!("Local transfer partner binding did not complete"));
                    }
                    warn!(session_id = %self.id, peer_session = %owner.session_id(), room = %room.0,
                        "Attended transfer room committed with local partner binding pending");
                }
            }
            info!(session_id = %self.id, peer_session = %owner.session_id(), %local_leg, %remote_leg,
                room = %room.0, "Attended REFER connected existing participants across sessions");
            Ok(())
        }.await;
        self.meta.transfer_in_progress = false;
        self.sync_rtp_timeout_pause();
        if let Err(error) = &result {
            if room_committed {
                // The local room already owns teardown. A binding error
                // cannot safely roll that ownership back.
                warn!(session_id = %self.id, room = %room.0, %error,
                    "Attended transfer local partner binding failed");
                return Err((504, error.to_string()));
            }
            // R2: roll back atomically — customer restored held with the
            // agent, both sessions stay up, no zombie room.
            if let Err(error) = manager.destroy_conference(&room).await {
                warn!(session_id = %self.id, %error, "Failed to destroy incomplete transfer room");
            }
            self.rollback_attended_room(&room).await;
            warn!(session_id = %self.id, %error, "Transfer room fallback failed");
            return Err((500, error.to_string()));
        }
        Ok(())
    }

    /// True when the REFER target has a live registration — dial it directly
    /// instead of route-table resolution. The shared locator is cluster-wide
    /// (a peer node's registration counts; `handle_add_leg` dials the full
    /// Location so cross-node home_proxy routing is preserved). Fails open
    /// on locator errors.
    async fn refer_target_locally_registered(server: &SipServerRef, target_uri: &str) -> bool {
        let Ok(parsed) = rsipstack::sip::Uri::try_from(target_uri) else {
            return false;
        };
        if !server.is_same_realm(parsed.host().to_string().as_str()).await {
            return false;
        }
        match server.locator.lookup(&parsed).await {
            Ok(locations) => !locations.is_empty(),
            Err(error) => {
                warn!(error = %error, target = %target_uri, "REFER locator fast-path lookup failed; falling back to route resolution");
                false
            }
        }
    }

    /// Resolve REFER feature codes and application routes without executing a transfer.
    pub(crate) async fn resolve_refer_app_target(
        server: &SipServerRef,
        original_session_id: &str,
        target_uri: &str,
        cookie: &crate::call::cookie::TransactionCookie,
    ) -> Result<Option<String>, (u16, String)> {
        if let Some(resolver) = server.quick_route_resolver.as_ref() {
            let parsed = rsipstack::sip::Uri::try_from(target_uri).ok();
            let user = parsed.as_ref().and_then(|u| u.user().map(|u| u.to_string()));
            if let Some(user) = user
                && let Some(target) = resolver.resolve_quick_target(&user).await
            {
                info!(
                    user = %user,
                    target = %target,
                    "REFER hand-off via quick-route feature code"
                );
                return Ok(Some(target));
            }
        }
        // REFER application handoffs resolve local routes independently of
        // the switch for routing API/app-originated SIP calls.
        // Route matching keys off the request-URI user part — a bare number.
        let Ok(parsed) = rsipstack::sip::Uri::try_from(target_uri) else {
            return Ok(None);
        };
        let Some(user) = parsed.user().map(|u| u.to_string()) else {
            return Ok(None);
        };
        // Route matching uses the original caller. Application destinations
        // must also resolve on servers without an RWI gateway.
        let Some(caller_str) = server.rwi_gateway.as_ref().and_then(|gw| {
            gw.read()
                .meta_store
                .get_sync(original_session_id)
                .and_then(|m| m.caller)
        }).or_else(|| server.active_call_registry.get(original_session_id).and_then(|call| call.caller)) else {
            return Err((500, "REFER route lookup has no original caller identity".to_string()));
        };
        let caller_uri = rsipstack::sip::Uri::try_from(caller_str.as_str())
            .map_err(|_| (500, "REFER route lookup has invalid original caller identity".to_string()))?;
        let routed = crate::proxy::proxy_call::sip_session::route_outbound_leg(
            server,
            &parsed,
            &caller_uri,
            &caller_uri,
            None,
            cookie.clone(),
        )
        .await
        .map_err(|e| (500, format!("route lookup failed: {}", e)))?;

        // Map queue/application routes onto the in-session transfer targets
        // (`handle_blind_transfer_inner` vocabulary). Everything else —
        // Forward / NotHandled / None — remains a SIP transfer destination.
        // The original REFER number rides along as a `refer_to` query param:
        // the queue/IVR parsers ignore it, while the in-session hand-off's
        // `call_transferred` event carries the target string verbatim —
        // keeping the dialed number visible to consumers (docs contract:
        // "original number kept in transfer_target").
        let handoff_target = match routed {
            Some(crate::config::RouteResult::Queue { queue, .. }) => {
                format!(
                    "queue:{}?refer_to={}",
                    queue.queue_name,
                    urlencoding::encode(&user)
                )
            }
            Some(crate::config::RouteResult::Application { app_params, .. }) => {
                // P1b: an application-routed number that is a known cc agent
                // hands off straight via queue:agent:<ext>.
                match Self::refer_target_cc_agent(server, &user).await {
                    Some(ext) => {
                        let mut target =
                            format!("queue:agent:{ext}?refer_to={}", urlencoding::encode(&user));
                        if let Some(ivr) = app_params
                            .as_ref()
                            .and_then(|p| p.get("file"))
                            .and_then(|f| f.as_str())
                            .and_then(Self::ivr_display_name)
                        {
                            target.push_str(&format!(
                                "&return_app=ivr&return_target={}",
                                urlencoding::encode(&ivr)
                            ));
                        }
                        target
                    }
                    None => format!("toivr:{}?refer_to={}", user, urlencoding::encode(&user)),
                }
            }
            _ => return Ok(None),
        };

        info!(session_id = %original_session_id, %target_uri, %handoff_target,
            "Resolved REFER application handoff");
        Ok(Some(handoff_target))
    }

    /// Side-effect-free probe: is this dialled user a known cc agent extension?
    pub(super) async fn refer_target_cc_agent(server: &SipServerRef, user: &str) -> Option<String> {
        let registry = server.agent_registry.as_ref()?;
        let target = format!("agent:{user}");
        registry
            .has_target(&target)
            .await
            .then(|| user.to_string())
    }

    /// The party that already ANSWERED the replaced (consult) session named
    /// by the Replaces header, if any. `None` while the consult is still
    /// inside the application (IVR prompt playing / target still ringing —
    /// nobody picked up yet).
    async fn replaced_consult_answered_party(
        server: &SipServerRef,
        replaces: &str,
    ) -> Option<crate::call::domain::AnsweredConsultTarget> {
        let call_id = replaces.split(';').next().unwrap_or_default().trim();
        if call_id.is_empty() {
            return None;
        }
        let owner = server.active_call_registry.get_handle_by_dialog(call_id)?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        owner
            .send_command(crate::call::domain::CallCommand::QueryAnsweredConsultTarget {
                reply: reply_tx,
            })
            .ok()?;
        reply_rx.await.ok().flatten()
    }

    /// Rewrite only the USER part of a Refer-To value (`sip:<user>@<host>`,
    /// or a bare user token), preserving host/port and any `?query` (the
    /// pct-encoded Replaces). The rewritten URI stays routable the same way
    /// the original feature code was — same host, real consulted party.
    fn retarget_refer_to_user(refer_to: &str, new_user: &str) -> String {
        let (base, query) = match refer_to.split_once('?') {
            Some((b, q)) => (b, Some(q)),
            None => (refer_to, None),
        };
        let new_base = match base.split_once('@') {
            Some((old_user, host)) => {
                let scheme = if old_user.starts_with("sips:") {
                    "sips:"
                } else if old_user.starts_with("sip:") {
                    "sip:"
                } else {
                    ""
                };
                format!("{scheme}{new_user}@{host}")
            }
            None => new_user.to_string(),
        };
        match query {
            Some(q) => format!("{new_base}?{q}"),
            None => new_base,
        }
    }

    /// `app_params.file` → IVR display name
    /// ("config/ivr/x.toml" → "x", "db://ivr/x.generated.toml" → "x").
    pub(super) fn ivr_display_name(file: &str) -> Option<String> {
        let base = file.rsplit('/').next()?.trim();
        let base = base.strip_suffix(".toml").unwrap_or(base);
        let base = base.strip_suffix(".generated").unwrap_or(base);
        (!base.is_empty()).then(|| base.to_string())
    }

    /// Parse Refer-To URI, extracting the base target and optional Replaces header.
    fn parse_refer_to(refer_to: &str) -> (String, Option<String>) {
        if let Some(pos) = refer_to.find("?Replaces=") {
            let base = &refer_to[..pos];
            let encoded = &refer_to[pos + 10..];
            let decoded = urlencoding::decode(encoded).unwrap_or_else(|_| encoded.into());
            (base.to_string(), Some(decoded.into_owned()))
        } else if let Some(pos) = refer_to.find("&Replaces=") {
            let base = &refer_to[..pos];
            let encoded = &refer_to[pos + 10..];
            let decoded = urlencoding::decode(encoded).unwrap_or_else(|_| encoded.into());
            (base.to_string(), Some(decoded.into_owned()))
        } else {
            (refer_to.to_string(), None)
        }
    }

    /// Rewrites the host[:port] of the Refer-To target URI to `host_port`,
    /// preserving the user part and every `?…` parameter (the Replaces
    /// identity) verbatim. Angle brackets are not re-added: the relayed
    /// header form matches the bare-URI shape the REFER carries here.
    fn rewrite_refer_to_host(refer_to: &str, host_port: &str) -> String {
        let trimmed = refer_to.trim().trim_start_matches('<').trim_end_matches('>');
        let (target, params) = match trimmed.split_once('?') {
            Some((t, p)) => (t, Some(p)),
            None => (trimmed, None),
        };
        let routed = match target.split_once('@') {
            Some((user, _old_host)) => format!("{user}@{host_port}"),
            None => format!("sip:{host_port}"),
        };
        match params {
            Some(p) => format!("{routed}?{p}"),
            None => routed,
        }
    }

    fn refer_application_headers<'a>(
        headers: impl IntoIterator<Item = &'a rsipstack::sip::Header>,
    ) -> HashMap<String, String> {
        let mut carried = HashMap::new();
        let mut seen = std::collections::HashSet::new();
        for header in headers {
            let rsipstack::sip::Header::Other(name, value) = header else {
                continue;
            };
            if !name
                .get(..2)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("X-"))
            {
                continue;
            }
            if !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            carried.insert(name.clone(), value.clone());
        }
        carried
    }

    /// Execute the actual transfer for an inbound REFER.
    ///
    /// This originates a new call to the target and bridges it with the original session.
    /// Returns Ok(()) on success, or Err((sip_status, reason)) on failure so the caller
    /// can send an accurate NOTIFY sipfrag.
    async fn execute_inbound_refer_transfer(
        server: &SipServerRef,
        original_handle: &crate::proxy::proxy_call::sip_session::SipSessionHandle,
        original_session_id: &str,
        root_session_id: &str,
        target_uri: &str,
    ) -> Result<(), (u16, String)> {
        info!(target_uri, "Starting inbound REFER transfer execution");

        let destination_uri: rsipstack::sip::Uri = rsipstack::sip::Uri::try_from(target_uri)
            .map_err(|e| (400, format!("Invalid transfer target URI: {:?}", e)))?;

        let proxy_config = server.proxy_config.load();
        let realm = proxy_config
            .realms
            .as_ref()
            .and_then(|v| v.first().cloned())
            .unwrap_or_else(|| proxy_config.addr.clone());
        let caller_uri_str = format!("sip:transfer@{}", realm);
        let caller_uri: rsipstack::sip::Uri =
            rsipstack::sip::Uri::try_from(caller_uri_str.as_str())
                .map_err(|e| (500, format!("Invalid caller URI: {:?}", e)))?;

        let mut headers = vec![rsipstack::sip::Header::Other(
            "Max-Forwards".into(),
            "70".into(),
        )];
        // Wire form of the root session id for the INVITE below: native short
        // ids ride a raw Session-ID header (rsipstack's InviteOption.session_id
        // validation only accepts 32 hex chars).
        let transfer_session_id =
            crate::call::session_id::build_wire_header(Some(root_session_id));
        if let Some(header) = transfer_session_id.1.clone() {
            headers.push(header);
        }
        // Carry the root session id to the transfer target via UUI so an
        // external network leg can re-attach on the way back in, and declare
        // the leg intent: a cluster peer that terminates the INVITE as its
        // own session then knows this is a child leg of the logical call,
        // not a new call (no duplicate call_created / call_answered
        // lifecycle there). A REGISTERED agent target declares `leg=agent`
        // — its home node runs the child dialog with the agent attribution
        // (the dial-time "transfer" intent must not survive into events);
        // anything else keeps `leg=transfer`.
        let refer_role = match Self::uri_user_part(target_uri) {
            Some(user) if Self::refer_target_cc_agent(server, &user).await.is_some() => "agent",
            _ => "transfer",
        };
        headers.push(crate::call::uui::build_uui_header(
            root_session_id,
            None,
            None,
            None,
            Some(refer_role),
        ));
        // Legacy standalone REFER execution bypasses the route table, so the
        // target trunk is resolved from its next-hop host:port. When the
        // transfer target is a configured trunk (durable external transfer,
        // e.g. the G system), stamp the trunk's correlation header with the
        // original logical-call root id.
        let refer_target = crate::call::Location {
            aor: destination_uri.clone(),
            ..Default::default()
        };
        if let Some(name) = server.outbound_session_id_header(None, &refer_target, &destination_uri).await
            && let Some(root) = crate::call::session_id::normalize_custom(root_session_id)
        {
            crate::call::session_id::set_correlation_header(&mut headers, &name, &root);
        }
        let media = server.default_media_config();
        let external_ip = media
            .external_ip
            .clone()
            .unwrap_or_else(|| "127.0.0.1".to_string());

        let new_call_id = uuid::Uuid::new_v4().to_string();
        let media_track =
            crate::media::RtpTrackBuilder::new(format!("inbound-refer-{}", new_call_id))
                .with_cancel_token(tokio_util::sync::CancellationToken::new())
                .with_enable_latching(media.enable_latching)
                .with_probation_max_packets(media.probation_max_packets)
                .with_external_ip(external_ip)
                // Plain-RTP builder (default mode): honor the global ICE-lite
                // knob; WebRTC is not involved on this path.
                .with_ice_lite(media.ice_lite)
                .with_cname(server.rtc_cname.clone());
        let media_track = if let Some(bind_ip) = media.bind_ip.clone() {
            media_track.with_bind_ip(bind_ip)
        } else {
            media_track
        }
        .build();

        let sdp_offer = media_track
            .local_description()
            .await
            .map_err(|e| (500, format!("Failed to generate SDP: {}", e)))?;

        let invite_option = rsipstack::dialog::invitation::InviteOption {
            callee: destination_uri.clone(),
            caller: caller_uri.clone(),
            contact: caller_uri,
            content_type: Some("application/sdp".to_string()),
            offer: Some(sdp_offer.into_bytes()),
            destination: None,
            credential: None,
            headers: Some(headers),
            call_id: Some(new_call_id.clone()),
            // RFC 7989: carry the root session id when it is id-shaped so
            // the transfer target correlates the logical call. Legacy root
            // ids (raw Call-IDs) keep relying on the UUI header above.
            session_id: transfer_session_id.0,
            ..Default::default()
        };

        info!(%new_call_id, callee = %destination_uri, "Sending INVITE for inbound REFER transfer");

        let dialog_layer = server.dialog_layer.clone();
        let registry = server.active_call_registry.clone();
        let original_session_id = original_session_id.to_string();
        let target_for_log = target_uri.to_string();

        let (state_tx, mut state_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut invitation = dialog_layer.do_invite(invite_option, state_tx).boxed();

        let id = SessionId::from(new_call_id.clone());
        let (new_handle, mut _cmd_rx) = SipSession::with_handle(id);

        let entry = ActiveProxyCallEntry {
            session_id: new_call_id.clone(),
            caller: Some("transfer".to_string()),
            callee: Some(target_for_log),
            direction: "outbound".to_string(),
            started_at: chrono::Utc::now(),
            answered_at: None,
            status: ActiveProxyCallStatus::Ringing,
        };
        registry.upsert(entry, new_handle.clone());

        let (watch_tx, watch_rx) = tokio::sync::watch::channel(None);
        let timeout_secs = 60u64;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            async {
                loop {
                    tokio::select! {
                        res = &mut invitation => break res,
                        state = state_rx.recv() => {
                            let _ = watch_tx.send(state.clone());
                            if let Some(ref state) = state {
                                let state_str = match state {
                                    rsipstack::dialog::dialog::DialogState::Calling(_) => "Calling",
                                    rsipstack::dialog::dialog::DialogState::Early(_, _) => "Early",
                                    rsipstack::dialog::dialog::DialogState::Confirmed(_, _) => "Confirmed",
                                    rsipstack::dialog::dialog::DialogState::Terminated(_, _) => "Terminated",
                                    rsipstack::dialog::dialog::DialogState::Updated(_, _, _) => "Updated",
                                    rsipstack::dialog::dialog::DialogState::Refer(_, _, _) => "Refer",
                                    _ => "Other",
                                };
                                info!(state = state_str, "Inbound REFER transfer invitation state update");
                            }
                        }
                    }
                }
            },
        )
        .await;

        match result {
            Ok(Ok((dialog, Some(resp))))
                if resp.status_code().kind()
                    == rsipstack::sip::status_code::StatusCodeKind::Successful =>
            {
                crate::call::sip::spawn_client_dialog_guard(
                    dialog_layer.clone(),
                    dialog.id(),
                    watch_rx,
                );
                info!(%new_call_id, "Inbound REFER transfer target answered");

                registry.update(&new_call_id, |entry| {
                    entry.answered_at = Some(chrono::Utc::now());
                    entry.status = ActiveProxyCallStatus::Talking;
                });

                // Inherit the root session id on the transfer-target leg so
                // its events/CDR stay correlated with the logical call
                // (root = original session's root).
                if let Some(ref gw) = server.rwi_gateway {
                    let gw = gw.read();
                    let mut meta = gw.meta_store.get_sync(&new_call_id).unwrap_or_default();
                    meta.session_id = Some(root_session_id.to_owned());
                    // Carry the transferring agent onto the target leg so its
                    // events (call_answered, call_hangup, ...) keep the agent
                    // context — this leg never emits a `call_created` of its
                    // own. `queue_id` is deliberately NOT inherited (the leg
                    // has left queue service).
                    if meta.agent_id.is_none()
                        && let Some(original_meta) = gw.meta_store.get_sync(&original_session_id)
                    {
                        meta.agent_id = original_meta.agent_id;
                        meta.agent_name = original_meta.agent_name;
                    }
                    gw.meta_store.insert(new_call_id.clone(), meta);
                }

                let leg_a = crate::call::domain::LegId::new(&original_session_id);
                let leg_b = crate::call::domain::LegId::new(&new_call_id);

                // Mark the surviving caller session as transferred so
                // post-call hooks (CSAT) suppress the survey on this leg.
                original_handle
                    .send_command(crate::call::domain::CallCommand::MarkTransferred)
                    .map_err(|e| (500, format!("Failed to mark transferred: {}", e)))?;

                original_handle
                    .send_command(crate::call::domain::CallCommand::Bridge {
                        leg_a,
                        leg_b,
                        mode: crate::call::domain::P2PMode::Audio,
                    })
                    .map_err(|e| (500, format!("Failed to bridge calls: {}", e)))?;

                info!(%original_session_id, %new_call_id, "Bridged original and transfer target calls");
                Ok(())
            }
            Ok(Ok((_, Some(resp)))) => {
                let code = resp.status_code().code();
                warn!(%new_call_id, status = %code, "Inbound REFER transfer target rejected");
                registry.remove(&new_call_id);
                Err((code, format!("Transfer target rejected with {}", code)))
            }
            Ok(Err(e)) => {
                warn!(%new_call_id, error = %e, "Inbound REFER transfer error");
                registry.remove(&new_call_id);
                Err((500, format!("Invite failed: {}", e)))
            }
            Err(_) => {
                warn!(%new_call_id, "Inbound REFER transfer timeout");
                registry.remove(&new_call_id);
                Err((408, "Transfer target timeout".to_string()))
            }
            _ => {
                registry.remove(&new_call_id);
                Err((500, "Unexpected invite result".to_string()))
            }
        }
    }

    /// Send NOTIFY for REFER subscription
    ///
    /// Uses `ServerInviteDialog::notify_refer` which follows RFC 3515 and
    /// automatically builds the correct `message/sipfrag` body and
    /// `Subscription-State` header.
    async fn send_refer_notify(
        dialog_layer: &Arc<DialogLayer>,
        dialog_id: &DialogId,
        status_code: u16,
        _reason_phrase: &str,
        _refer_to: &str,
    ) -> Result<()> {
        let status = rsipstack::sip::StatusCode::from(status_code);
        let sub_state = if status_code >= 200 {
            "terminated;reason=noresource"
        } else {
            "active"
        };

        if let Some(dialog) = dialog_layer.get_dialog(dialog_id) {
            match dialog {
                Dialog::Invite(d) => match d.notify_refer(status, sub_state).await {
                    Ok(Some(response)) => {
                        info!(
                            status = %response.status_code(),
                            "NOTIFY sent successfully"
                        );
                        Ok(())
                    }
                    Ok(None) => {
                        warn!("No response received for NOTIFY");
                        Ok(())
                    }
                    Err(e) => Err(anyhow!("Failed to send NOTIFY: {}", e)),
                },                _ => {
                    warn!("Dialog is not a server invite dialog, cannot send NOTIFY");
                    Ok(())
                }
            }
        } else {
            Err(anyhow!("Dialog not found: {}", dialog_id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_refer_to_host_repoints_the_target_and_keeps_replaces() {
        // WSS-only branded realm + percent-encoded Replaces — the baresip
        // third-party transferee form (10:27 incident): the relay must hand
        // the transferee a host it can actually dial while the Replaces
        // identity stays verbatim.
        assert_eq!(
            SipSession::rewrite_refer_to_host(
                "sip:1001@pbx.ruzhila.cn?Replaces=pcc1698c38380d4d%3Bto-tag%3DgatElhVN%3Bfrom-tag%3DFeIIkSQl",
                "192.168.3.211:35060",
            ),
            "sip:1001@192.168.3.211:35060?Replaces=pcc1698c38380d4d%3Bto-tag%3DgatElhVN%3Bfrom-tag%3DFeIIkSQl",
        );
    }

    #[test]
    fn rewrite_refer_to_host_covers_bracketed_and_bare_forms() {
        assert_eq!(
            SipSession::rewrite_refer_to_host(
                "<sip:1001@realm.example.com;transport=udp>",
                "10.0.0.5:35060",
            ),
            "sip:1001@10.0.0.5:35060",
        );
        assert_eq!(
            SipSession::rewrite_refer_to_host("1001@realm.example.com", "10.0.0.5:35060"),
            "1001@10.0.0.5:35060",
        );
        // No user part at all — synthesize the scheme around the new host.
        assert_eq!(
            SipSession::rewrite_refer_to_host("realm.example.com", "10.0.0.5:35060"),
            "sip:10.0.0.5:35060",
        );
        // Plain blind-target form without query params stays intact.
        assert_eq!(
            SipSession::rewrite_refer_to_host("sip:1002@realm.example.com", "10.0.0.5:35060"),
            "sip:1002@10.0.0.5:35060",
        );
    }

    #[test]
    fn refer_application_headers_preserve_extension_headers() {
        let headers = vec![
            rsipstack::sip::Header::Other("X-Route-Metadata".into(), "workflow=feedback".into()),
            rsipstack::sip::Header::Other("X-Trace-Context".into(), "trace-test".into()),
            rsipstack::sip::Header::Other(
                "X-User-Data".into(),
                "form=feedback;template=three-option".into(),
            ),
            rsipstack::sip::Header::Other("Authorization".into(), "secret".into()),
        ];

        assert_eq!(
            SipSession::refer_application_headers(&headers),
            std::collections::HashMap::from([
                (
                    "X-Route-Metadata".to_string(),
                    "workflow=feedback".to_string(),
                ),
                ("X-Trace-Context".to_string(), "trace-test".to_string()),
                (
                    "X-User-Data".to_string(),
                    "form=feedback;template=three-option".to_string(),
                ),
            ])
        );
    }

    #[test]
    fn refer_application_headers_keep_first_case_insensitive_value() {
        let headers = vec![
            rsipstack::sip::Header::Other("X-Route-Metadata".into(), "   ".into()),
            rsipstack::sip::Header::Other("x-ROUTE-metadata".into(), "second".into()),
            rsipstack::sip::Header::Other("X-Trace-Context".into(), "trace-test".into()),
        ];

        let carried = SipSession::refer_application_headers(&headers);
        assert_eq!(
            carried.get("X-Route-Metadata").map(String::as_str),
            Some("   ")
        );
        assert_eq!(
            carried.get("X-Trace-Context").map(String::as_str),
            Some("trace-test")
        );
        assert_eq!(carried.len(), 2);
    }

    #[test]
    fn test_parse_refer_to_with_replaces() {
        let refer_to = "sip:charlie@example.com?Replaces=call-id%3Bto-tag%3Dtt%3Bfrom-tag%3Dft";
        let (base, replaces) = SipSession::parse_refer_to(refer_to);
        assert_eq!(base, "sip:charlie@example.com");
        assert_eq!(replaces, Some("call-id;to-tag=tt;from-tag=ft".to_string()));
    }

    #[test]
    fn test_parse_refer_to_without_replaces() {
        let refer_to = "sip:charlie@example.com";
        let (base, replaces) = SipSession::parse_refer_to(refer_to);
        assert_eq!(base, "sip:charlie@example.com");
        assert_eq!(replaces, None);
    }

}

#[cfg(test)]
mod correlation_tests {
    use super::*;

    #[tokio::test]
    async fn standalone_refer_wire_carries_the_root_with_only_a_global_header() {
        use crate::call::session_id::{SessionIdSettings, init_settings, settings};
        use crate::proxy::tests::common::create_test_server;
        let _serial = crate::call::session_id::settings_test_lock();
        struct Restore(SessionIdSettings);
        impl Drop for Restore {
            fn drop(&mut self) {
                init_settings(
                    self.0.length,
                    self.0.header_mode,
                    self.0.inherit_callid,
                    self.0.source_header.clone(),
                );
            }
        }
        let _restore = Restore(settings());
        let (server, _) = create_test_server().await;
        server.data_context.trunks.clear();
        server.data_context.trunks.insert(
            "fromsbc".into(),
            crate::proxy::routing::TrunkConfig::default(),
        );
        let s = settings();
        init_settings(
            s.length,
            s.header_mode,
            s.inherit_callid,
            Some("X-RustPBX-SessionID".into()),
        );
        let endpoint = server.endpoint.inner.clone();
        endpoint
            .transport_layer
            .del_transport(&rsipstack::transport::SipAddr {
                r#type: Some(rsipstack::sip::Transport::Udp),
                addr: "127.0.0.1:5060".try_into().unwrap(),
            });
        let transport = rsipstack::transport::udp::UdpConnection::create_connection(
            "127.0.0.1:0".parse().unwrap(),
            None,
            None,
        )
        .await
        .unwrap();
        endpoint.transport_layer.add_transport(transport.into());
        let serving = crate::utils::spawn(async move {
            let _ = endpoint.serve().await;
        });
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = format!("sip:9001@{}", socket.local_addr().unwrap());
        const ROOT: &str = "708fed201de7cbb4";
        let (handle, _commands) = SipSession::with_handle(SessionId::from(ROOT));
        let transfer = SipSession::execute_inbound_refer_transfer(&server, &handle, ROOT, ROOT, &target);
        tokio::pin!(transfer);
        let mut buffer = [0u8; 8192];
        tokio::select! {
            result = &mut transfer => panic!("transfer ended before emitting INVITE: {result:?}"),
            packet = tokio::time::timeout(Duration::from_secs(3), socket.recv_from(&mut buffer)) => {
                let (size, _) = packet.expect("REFER INVITE must reach its external target").unwrap();
                let invite = String::from_utf8_lossy(&buffer[..size]).to_ascii_lowercase();
                assert!(invite.contains(&format!("\r\nx-rustpbx-sessionid: {ROOT}")), "{invite}");
            }
        }
        serving.abort();
    }
}
