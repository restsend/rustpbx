
// ===================================================================
// Hold / unhold and re-INVITE handling for SipSession
// (moved from sip_session/session.rs — the hold-domain cluster:
// hold direction evaluation, hold propagation, re-INVITE send,
// hold transition hooks).
// ===================================================================
//
// Hold-music selection carrier (the C1 standardization): a per-call
// hold-music choice rides RFC 7433 User-to-User as a `hold-music=` parameter
// — the same UUI channel the CC flows already use (`consult-parent=`,
// `commit-root=`, `reentry-root=`). The header alternatives were evaluated
// and rejected on RFC semantics:
// - `Alert-Info` (RFC 3261 §20.2) tells the *UA* which alternative ring tone
//   to play when *alerting*, in provisional responses — wrong direction
//   (UA-side alerting, not PBX playback to a held party) and wrong dialog
//   event (1xx, not re-INVITE);
// - `Call-Info` (RFC 3261 §20.7) describes the call to humans (icon / card /
//   info); its registered purposes carry no playback control.
// No RFC defines hold-music selection, so per the protocol red line the
// standard-protocol escape hatch is UUI. The legacy `X-Hold-Music` header and
// the legacy `X-Hold-Music` extension key are dual-read (with a warning) for
// one release window and then removed.

use super::prelude::*;
use super::session::{DialogSide, SipSession};

/// RFC 7433 UUI parameter carrying the hold-music selection (`hold-music=`).
pub(crate) const HOLD_MUSIC_UUI_PARAM: &str = "hold-music";

/// Legacy wire header (dual-read window; removal planned).
pub(crate) const LEGACY_HOLD_MUSIC_HEADER: &str = "X-Hold-Music";

/// Session-extension key for the hold-music selection (internal, non-wire).
/// The CC addon injects the skill group's `metadata.hold_music` under this
/// key; the legacy `X-Hold-Music` key is dual-read for one window.
pub const HOLD_MUSIC_EXTENSION_KEY: &str = "hold_music";

/// Legacy extension key (dual-read window; removal planned).
pub(crate) const LEGACY_HOLD_MUSIC_EXTENSION_KEY: &str = "X-Hold-Music";

impl SipSession {
    /// Propagate hold to the selected peer: updates leg state, sends a hold re-INVITE
    /// (media bypass) or starts hold music on its peer. `override_music`,
    /// if `Some`, is used instead of the normal header/extension/config chain.
    pub(crate) async fn propagate_hold_to_leg(
        &mut self,
        leg_id: &LegId,
        request_headers: &[rsipstack::sip::Header],
        override_music: Option<crate::call::domain::MediaSource>,
    ) -> Result<()> {
        info!(session_id = %self.id, %leg_id, "Propagating hold");

        self.update_leg_state(leg_id, LegState::Hold);

        let music = override_music.or_else(|| self.resolve_hold_music(request_headers));
        let session_id = self.id.clone();

        if let Some(peer) = self.media_leg(leg_id) {
            if self.media_side_for_leg(peer.id()).is_some() {
                if let Some(mb) = self.bridge_mut() {
                    mb.unbridge().await?;
                }
            }
            peer.pause_rtp_timeout();
            // The held peer legitimately stops sending — suppress stall edges.
            peer.set_ingress_quiet_expected(true);
            if let Some(music) = music {
                let path = match &music {
                    crate::call::domain::MediaSource::File { path } => path.clone(),
                    crate::call::domain::MediaSource::Url { url } => url.clone(),
                    _ => {
                        warn!(session_id = %session_id, "Unsupported hold music source type");
                        peer.set_egress_source(crate::media::egress::EgressSource::Silence)
                            .await?;
                        return Ok(());
                    }
                };
                let resolved = if path.starts_with("http://") || path.starts_with("https://") {
                    path
                } else {
                    Self::resolve_audio_file_path(&path)
                };
                match crate::media::audio_source::FileAudioSource::new(resolved.clone(), true).await
                {
                    Ok(audio) => {
                        peer.play_media(Box::new(audio), true).await?;
                        self.record_play_start(
                            format!("hold-music-{}", leg_id),
                            format!("hold music ({})", leg_id),
                        );
                    }
                    Err(e) => {
                        warn!(session_id = %session_id, %leg_id, path = %resolved, error = %e,
                            "Hold music failed to load, falling back to silence");
                        peer.set_egress_source(crate::media::egress::EgressSource::Silence)
                            .await?;
                    }
                }
            } else {
                peer.set_egress_source(crate::media::egress::EgressSource::Silence)
                    .await?;
            }
        } else {
            let hold_sdp = self.generate_sdp_for_side(leg_id, true)?;
            if leg_id.as_str() == "callee" && self.legs.get_dialog(leg_id).is_none() {
                if let Some(response_sdp) = self.send_reinvite_to_callee_dialogs(&hold_sdp).await? {
                    self.media.callee_answer_sdp = Some(response_sdp);
                }
            } else if let Err(e) = self.send_reinvite_to_leg(leg_id, hold_sdp).await {
                warn!(session_id = %self.context.session_id, %leg_id, error = %e, "Failed to send hold re-INVITE to peer");
            }
        }
        // Keep both parties' live mic audio in the recording while held.
        self.apply_hold_recording_routes();
        Ok(())
    }

    pub(crate) async fn propagate_unhold_to_leg(&mut self, leg_id: &LegId) -> Result<()> {
        info!(session_id = %self.id, %leg_id, "Propagating unhold");
        self.update_leg_state(leg_id, LegState::Connected);
        if let Some(peer) = self.media_leg(leg_id) {
            // Restoring the route replaces hold playback with live media.
            // A separate stop could silence a relay that is already active.
            peer.resume_rtp_timeout();
            peer.set_ingress_quiet_expected(false);
            // Same logical-pair recovery as handle_unhold: direct-dialed
            // calls never populate the logical bridge, and an app-exit
            // unhold is an explicit resume request.
            if self.bridge.legs.len() != 2
                && let Some(mb) = self.media.bridge.as_ref()
            {
                let pair: Vec<LegId> = [mb.leg(LegSide::A), mb.leg(LegSide::B)]
                    .into_iter()
                    .flatten()
                    .map(|leg| leg.id().clone())
                    .collect();
                if pair.len() == 2 {
                    info!(
                        session_id = %self.id,
                        leg_a = %pair[0], leg_b = %pair[1],
                        "Propagated unhold: logical bridge pair missing — recovered from media bridge"
                    );
                    self.bridge = BridgeConfig::bridge(pair[0].clone(), pair[1].clone());
                }
            }
            self.update_media_path().await;
        } else {
            let unhold_sdp = self.generate_sdp_for_side(leg_id, false)?;
            if leg_id.as_str() == "callee" && self.legs.get_dialog(leg_id).is_none() {
                if let Some(response_sdp) =
                    self.send_reinvite_to_callee_dialogs(&unhold_sdp).await?
                {
                    self.media.callee_answer_sdp = Some(response_sdp);
                }
            } else if let Err(e) = self.send_reinvite_to_leg(leg_id, unhold_sdp).await {
                warn!(session_id = %self.context.session_id, %leg_id, error = %e, "Failed to send unhold re-INVITE to peer");
            }
        }
        self.restore_recording_routes();
        Ok(())
    }

    /// Route hold/unhold for an attended-transfer room leg to the partner
    /// session. After the transferor departs, the in-session bridged peer is
    /// the retired consult dialog — the real peer leg lives in the partner
    /// session, which applies its own proven propagate path (hold re-INVITE
    /// + hold music) on it. The held side's mixer feed is paused by the
    /// partner's hold handler, so the hold music is the single egress writer
    /// (mixer + hold source on the same track would interleave garbage).
    pub(crate) async fn route_transfer_room_hold(
        &mut self,
        leg_id: &LegId,
        prev: Option<LegState>,
        new_state: LegState,
    ) {
        let Some(partner) = self.transfer_partner.clone() else {
            return;
        };
        if !matches!(
            (prev, new_state),
            (Some(LegState::Connected), LegState::Hold)
                | (Some(LegState::Hold), LegState::Connected)
        ) {
            return;
        }
        let cmd = if new_state == LegState::Hold {
            crate::call::domain::CallCommand::Hold {
                leg_id: partner.their_leg.clone(),
                music: None,
            }
        } else {
            crate::call::domain::CallCommand::Unhold {
                leg_id: partner.their_leg.clone(),
            }
        };
        info!(
            session_id = %self.id,
            leg = leg_id.as_str(),
            partner_session = %partner.partner_session,
            their_leg = %partner.their_leg,
            hold = new_state == LegState::Hold,
            "Transfer-room hold state routed to partner session"
        );
        if let Err(error) = partner.cmd_tx.send(cmd).await {
            warn!(
                session_id = %self.id,
                partner_session = %partner.partner_session,
                %error,
                "Failed to route transfer-room hold state to partner"
            );
        }
    }


    pub(crate) async fn apply_reinvite_hold_transition(
        &mut self,
        side: DialogSide,
        leg_id: &LegId,
        offer: &rustrtc::SessionDescription,
        request_headers: &[rsipstack::sip::Header],
    ) {
        let has_audio = offer
            .media_sections
            .iter()
            .any(|s| s.kind == rustrtc::MediaKind::Audio);
        if !has_audio {
            return;
        }

        let offer_direction = offer
            .media_sections
            .iter()
            .find(|s| s.kind == rustrtc::MediaKind::Audio)
            .map(|s| s.direction);

        let new_state =
            if MediaNegotiator::signals_hold(offer_direction.unwrap_or_default(), Some(offer)) {
            LegState::Hold
        } else {
            LegState::Connected
        };

        let prev = self.leg_prev_state(&leg_id);
        self.update_leg_state(&leg_id, new_state);
        self.fire_hold_transition_hooks(&leg_id, prev, new_state)
            .await;

        // Only B's inbound consultation re-INVITE means a private-talk switch.
        // Initialization, C's offers and PBX/API media changes are not switches.
        // Once attached to a room (including attended transfer), stop inference.
        if matches!(side, DialogSide::Caller)
            && leg_id.as_str() == "caller"
            && self.meta.answer_time.is_some()
            && self
                .legs
                .get(&self.resolve_transfer_leg())
                .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))
            && self.conference.is_none()
            && !self.meta.transferred
            && !self.meta.transfer_in_progress
            && self.pending_refers.is_empty()
            && matches!(
                (prev, new_state),
                (Some(LegState::Connected), LegState::Hold)
                    | (Some(LegState::Hold), LegState::Connected)
            )
        {
            let consultation = self
                .meta
                .root_session_id
                .as_deref()
                .is_some_and(|root| root != self.context.session_id)
                && self
                    .legs
                    .get(&leg_id)
                    .is_some_and(|leg| leg.agent_id.is_some())
                && self.pinned_agent_id().is_some();
            if consultation {
                self.emit_typed_rwi_event(&crate::rwi::ConsultSwitched {
                    call_id: self.root_session_id_str(),
                    transfer_id: self.context.session_id.clone(),
                    talking_to: if new_state == LegState::Hold {
                        "customer"
                    } else {
                        "consult"
                    }
                    .into(),
                });
            }
        }

        // Cross-leg hold propagation only applies when the proxy anchors media
        // (a MediaBridge is present). In bypass mode the peer already received
        // the relayed offer — this hold UPDATE was forwarded to the callee
        // as-is and answered there — so propagating hold with a separate
        // re-INVITE would push a redundant/conflicting offer to the peer and
        // wait for an answer that may never come, hanging the dialog.
        if self.bypasses_local_media() {
            return;
        }

        // Own-side media restore: when this leg unholds while the bridge is
        // down, the media path must be rebuilt or hold music loops forever.
        if new_state == LegState::Connected
            && self.bridge.legs.len() == 2
            && !self.bridge().is_some_and(|mb| mb.is_bridged())
        {
            self.update_media_path().await;
        }

        let Some(peer_leg_id) = self.bridged_peer_leg_id(leg_id) else {
            return;
        };
        let peer_transition = match (self.leg_prev_state(&peer_leg_id), new_state) {
            (Some(LegState::Hold), LegState::Connected) => Some(false),
            (Some(LegState::Connected), LegState::Hold) => Some(true),
            _ => None,
        };
        if let Some(is_hold) = peer_transition {
            let result = if is_hold {
                self.propagate_hold_to_leg(&peer_leg_id, request_headers, None)
                    .await
            } else {
                self.propagate_unhold_to_leg(&peer_leg_id).await
            };
            if let Err(error) = result {
                warn!(session_id = %self.id, %peer_leg_id, %error, "Failed to propagate hold state to bridged peer");
            }
        }
    }

    /// Resolve hold music source by priority:
    /// 1. RFC 7433 UUI `hold-music=` parameter in the re-INVITE (see the
    ///    module doc for why the standard carrier is UUI)
    /// 2. Legacy `X-Hold-Music` header in the re-INVITE (dual-read window;
    ///    warns)
    /// 3. `hold_music` session extension (set by the CC addon's skill-group
    ///    `metadata.hold_music` injection)
    /// 4. Legacy `X-Hold-Music` extension key (dual-read window; warns)
    /// 5. PBX default from ProxyConfig (`[proxy].hold_music`)
    /// 6. Built-in default hold audio (sounds/phone-calling.wav)
    pub(crate) fn resolve_hold_music(
        &self,
        request_headers: &[rsipstack::sip::Header],
    ) -> Option<crate::call::domain::MediaSource> {
        // 1. re-INVITE UUI `hold-music=` parameter (standard carrier).
        if let Some(val) = crate::call::uui::uui_param_from_headers(
            request_headers.iter(),
            HOLD_MUSIC_UUI_PARAM,
        ) {
            return Some(Self::parse_hold_music_value(&val));
        }
        // 2. Legacy X-Hold-Music header (one release window, then removed).
        if let Some(val) = request_headers
            .iter()
            .find(|h| h.name().eq_ignore_ascii_case(LEGACY_HOLD_MUSIC_HEADER))
            .map(|h| h.value().to_string())
        {
            tracing::warn!(
                "Legacy X-Hold-Music header received; send RFC 7433 UUI hold-music= instead (removal planned)"
            );
            return Some(Self::parse_hold_music_value(&val));
        }
        // 3. Session extension under the standard (non-X) key.
        if let Some(val) = self.session_ext_get(HOLD_MUSIC_EXTENSION_KEY) {
            return Some(Self::parse_hold_music_value(&val));
        }
        // 4. Legacy extension key (mixed-version cluster window).
        if let Some(val) = self.session_ext_get(LEGACY_HOLD_MUSIC_EXTENSION_KEY) {
            tracing::warn!(
                "Legacy X-Hold-Music extension key read; the CC addon now injects hold_music (removal planned)"
            );
            return Some(Self::parse_hold_music_value(&val));
        }
        // 5. PBX default
        if let Some(path) = &self.server.proxy_config.load().hold_music {
            return Some(crate::call::domain::MediaSource::File { path: path.clone() });
        }
        // 6. Built-in default so the held party always hears hold audio
        Some(crate::call::domain::MediaSource::File {
            path: crate::call::DEFAULT_HOLD_AUDIO.to_string(),
        })
    }

    pub(crate) fn parse_hold_music_value(value: &str) -> crate::call::domain::MediaSource {
        let trimmed = value.trim().to_string();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            crate::call::domain::MediaSource::Url { url: trimmed }
        } else {
            crate::call::domain::MediaSource::File { path: trimmed }
        }
    }

    pub(crate) async fn send_reinvite_to_callee_dialogs(&mut self, sdp: &str) -> Result<Option<String>> {
        let dialog_layer = self.server.dialog_layer.clone();
        let headers = Self::sdp_headers();
        let body = sdp.as_bytes().to_vec();

        let callee_ids: Vec<DialogId> = self
            .callee_dialogs
            .iter()
            .filter(|entry| {
                self.leg_id_for_dialog(&entry.key().to_string())
                    .is_some_and(|id| self.is_caller_peer(&id))
            })
            .map(|entry| entry.key().clone())
            .collect();

        let mut answer: Option<String> = None;
        for callee_dialog_id in callee_ids {
            if let Some(mut dialog) = dialog_layer.get_dialog(&callee_dialog_id) {
                let resp = match &mut dialog {
                    rsipstack::dialog::dialog::Dialog::Invite(d) => d
                        .reinvite(Some(headers.clone()), Some(body.clone()))
                        .await
                        .map_err(|e| anyhow!("re-INVITE to callee failed: {}", e))?,
                    _ => continue,
                };
                if let Some(response) = resp
                    && !response.body().is_empty()
                {
                    answer = Some(String::from_utf8_lossy(response.body()).to_string());
                }
            }
        }
        Ok(answer)
    }

    pub async fn handle_reinvite(
        &mut self,
        method: rsipstack::sip::Method,
        sdp: Option<String>,
    ) -> Result<Option<String>> {
        debug!(session_id = %self.id,
            ?method,
            sdp_present = sdp.is_some(),
            "Handling re-INVITE in B2BUA mode"
        );

        if method != rsipstack::sip::Method::Invite {
            return Err(anyhow!("Expected INVITE method, got {:?}", method));
        }

        let offer_sdp = match sdp {
            Some(s) => s,
            None => {
                return Ok(self.media.answer.clone());
            }
        };
        if !self.bypasses_local_media() {
            self.media.caller_offer = Some(offer_sdp.clone());
        }

        let callee_dialogs: Vec<DialogId> = self
            .callee_dialogs
            .iter()
            .map(|entry| entry.key().clone())
            .collect();

        if callee_dialogs.is_empty() {
            return Err(anyhow!("No callee dialogs available for B2BUA forwarding"));
        }

        let mut final_answer: Option<String> = None;
        let dialog_layer = self.server.dialog_layer.clone();

        for callee_dialog_id in callee_dialogs {
            if let Some(mut dialog) = dialog_layer.get_dialog(&callee_dialog_id) {
                let body = offer_sdp.clone().into_bytes();
                let headers = Self::sdp_headers();

                let resp: Option<rsipstack::sip::Response> = match &mut dialog {
                    Dialog::Invite(d) => d
                        .reinvite(Some(headers), Some(body))
                        .await
                        .map_err(|e| anyhow!("re-INVITE to callee failed: {}", e))?,
                    _ => continue,
                };

                if let Some(response) = resp
                    && !response.body().is_empty()
                {
                    let answer_sdp = String::from_utf8_lossy(response.body()).to_string();
                    // Keep the per-leg snapshots in sync with the forwarded
                    // re-INVITE so session refreshes reuse the latest
                    // negotiated SDP (same rationale as the bypass relay).
                    self.media.callee_offer = Some(offer_sdp.clone());
                    self.media.callee_answer_sdp = Some(answer_sdp.clone());
                    if self.media_profile.path == MediaPathMode::Anchored
                        || self.media.bridge.is_some()
                    {
                        final_answer = self
                            .prepare_caller_answer_from_callee_sdp(
                                Some(answer_sdp),
                                true,
                                rustrtc::SdpType::Answer,
                            )
                            .await?;
                    } else {
                        final_answer = Some(answer_sdp.clone());
                    }
                }
            }
        }

        if let (Some(peer), Some(draft)) = (
            self.media_leg(&LegId::from("caller")),
            final_answer.as_deref(),
        ) && peer.pc().signaling_state() == rustrtc::SignalingState::HaveRemoteOffer {
            final_answer = Some(peer.commit_local_answer(draft, rustrtc::SdpType::Answer).await?);
            self.media.answer = final_answer.clone();
        }
        if final_answer.is_some() {
            self.activate_callee_media(false).await?;
        }

        if let Some(ref answer_sdp) = final_answer {
            let mut headers = Self::sdp_headers();
            let caller_dialog_id = self.caller_dialog_id();
            if let Some(timer_headers) = self.successful_refresh_response_headers(&caller_dialog_id)
            {
                headers.extend(timer_headers);
            }
            if let Some(dialog) = self.caller_dialog.as_ref() {
                dialog
                    .accept(Some(headers), Some(answer_sdp.clone().into_bytes()))
                    .map_err(|e| anyhow!("Failed to send 200 OK for re-INVITE: {}", e))?;
            }
        }

        Ok(final_answer)
    }

    pub(crate) fn should_fallback_to_reinvite(status: StatusCode) -> bool {
        matches!(
            status,
            StatusCode::MethodNotAllowed | StatusCode::NotImplemented
        )
    }

    /// Fire `on_call_held` / `on_call_unheld` session hooks and emit the core
    /// `call_held` / `call_unheld` events when a leg transitions to/from
    /// [`LegState::Hold`].
    ///
    /// This centralizes hold detection so it works regardless of whether the
    /// transition is caused by an explicit `CallCommand::Hold/Unhold` or by an
    /// inbound re-INVITE carrying `sendonly`/`inactive` (or back to
    /// `sendrecv`). No-op when there is no transition.
    pub(crate) async fn fire_hold_transition_hooks(
        &mut self,
        leg_id: &LegId,
        prev: Option<LegState>,
        new: LegState,
    ) {
        let entered_hold = !matches!(prev, Some(LegState::Hold)) && new == LegState::Hold;
        let left_hold = matches!(prev, Some(LegState::Hold)) && new != LegState::Hold;
        if !entered_hold && !left_hold {
            return;
        }
        if entered_hold {
            self.record_trace(
                crate::call_errors::TraceEvent::new(
                    crate::call_errors::TraceKind::Hold,
                    format!("Leg {} placed on hold", leg_id),
                )
                .severity(crate::call_errors::ErrSeverity::Info),
            );
        } else {
            self.record_trace(
                crate::call_errors::TraceEvent::new(
                    crate::call_errors::TraceKind::Resume,
                    format!("Leg {} resumed from hold", leg_id),
                )
                .severity(crate::call_errors::ErrSeverity::Info),
            );
        }
        // Mirror legs: the local controlling socket sees the transition, the
        // registration node keeps the hooks and the webhook.
        if self.notify_mirror_hold_owner(&leg_id, entered_hold) {
            return;
        }
        let ctx = self.session_hook_ctx();
        let leg_id_str = leg_id.to_string();
        for hook in self.server.session_hooks.iter() {
            if entered_hold {
                hook.on_call_held(&ctx, &leg_id_str).await;
            } else {
                hook.on_call_unheld(&ctx, &leg_id_str).await;
            }
        }
        // Core hold/unheld events (agent attribution comes from the meta
        // already published at ringing/connected time). Child-leg session:
        // the callee slot (the agent dialog) carries the declared role on
        // hold/unheld; the dispatcher-hop caller leg keeps its positional
        // role (same scoping as answered/hangup).
        if entered_hold {
            self.emit_typed_rwi_event(&crate::rwi::CallHeld {
                leg_role: self.leg_role_of(&leg_id_str),
                call_id: ctx.session_id.clone(),
                leg_id: leg_id_str,
            });
        } else {
            self.emit_typed_rwi_event(&crate::rwi::CallUnheld {
                leg_role: self.leg_role_of(&leg_id_str),
                call_id: ctx.session_id.clone(),
                leg_id: leg_id_str,
            });
        }
    }

    pub(crate) async fn handle_reinvite_command(&mut self, leg_id: LegId, sdp: String) -> Result<()> {
        info!(session_id = %self.id, %leg_id, "Handling re-INVITE command");

        self.require_leg(&leg_id)?;

        self.handle_reinvite(rsipstack::sip::Method::Invite, Some(sdp))
            .await?;

        info!(session_id = %self.id, %leg_id, "Re-INVITE command handled");
        Ok(())
    }

    pub(crate) async fn handle_hold(
        &mut self,
        leg_id: LegId,
        music: Option<crate::call::domain::MediaSource>,
    ) -> Result<()> {
        info!(session_id = %self.id, %leg_id, ?music, "Handling hold with SDP renegotiation");

        self.require_leg(&leg_id)?;

        // Fall back through the standard hold-music chain (X-Hold-Music
        // header/extension -> [proxy].hold_music -> built-in default) so the
        // held party always hears hold audio instead of silence.
        let music = music.or_else(|| self.resolve_hold_music(&[]));

        // Transfer-room held leg: the hold music flows through the
        // conference bridge's hold gate (the mixer feed is substituted in
        // place) — no leg-level hold source, and the room lifecycle is
        // untouched. Scoped to the transfer room (partner bound); real
        // conference holds keep the pre-existing behavior.
        let room_hold = self.transfer_partner.is_some()
            && self.legs.conference_bridge_handle(&leg_id).is_some();
        if room_hold {
            if let Some(handle) = self.legs.conference_bridge_handle(&leg_id) {
                handle.set_hold(true);
                info!(
                    session_id = %self.id,
                    %leg_id,
                    "Transfer-room hold gate engaged — hold music replaces the mixer feed"
                );
            }
        }

        let hold_sdp = self.generate_sdp_for_side(&leg_id, true)?;

        match self.send_reinvite_to_leg(&leg_id, hold_sdp).await {
            Ok(_) => {
                self.update_leg_state(&leg_id, LegState::Hold);
                info!(session_id = %self.id, %leg_id, "Hold re-INVITE sent successfully");

                // Home-proxy mirror legs stay silent (see the unified
                // hold-transition reporter): the registration node's session
                // owns this dialog's hold reporting.
                if !self
                    .legs
                    .get(&leg_id)
                    .is_some_and(|leg| leg.remote_registered)
                {
                    if !self.server.session_hooks.is_empty() {
                        let ctx = self.session_hook_ctx();
                        let leg_id_str = leg_id.to_string();
                        for hook in self.server.session_hooks.iter() {
                            hook.on_call_held(&ctx, &leg_id_str).await;
                        }
                    }

                    // Core hold event — agent attribution (agent_id / agent_name /
                    // queue_id) is injected from the RWI call meta published at
                    // ringing/connected time (replaces the former `cc_held`).
                    self.emit_typed_rwi_event(&crate::rwi::CallHeld {
                        leg_role: self.leg_role_of(leg_id.as_str()),
                        call_id: self.context.session_id.clone(),
                        leg_id: leg_id.to_string(),
                    });
                }

                // Switch the held leg's media egress to hold music (looping) or
                // CNG/silence. Mirrors propagate_hold_to_callee / _to_caller: without
                // this the leg stays on EgressSource::RewriteRelay, which parks the
                // ptime-paced egress loop and emits nothing to the held party.
                // Transfer-room legs instead hold through the conference
                // bridge's hold gate — the gate replaces the mixer feed with
                // hold music in place, so a leg-level hold source would only
                // fight it.
                if !room_hold {
                    self.apply_hold_media(&leg_id, music).await?;
                }
                Ok(())
            }
            Err(e) => {
                warn!(session_id = %self.id, %leg_id, error = %e, "Failed to send hold re-INVITE");
                Err(e)
            }
        }
    }

    /// Media-only hold: switch egress to hold music / CNG without a
    /// re-INVITE (shared by hold and the attended-REFER rollback).
    pub(super) async fn apply_hold_media(
        &mut self,
        leg_id: &LegId,
        music: Option<crate::call::domain::MediaSource>,
    ) -> Result<()> {
        let Some(peer) = self.media_leg(leg_id) else {
            return Ok(());
        };
        // Detach the active route when the held leg is one of its sides. The
        // side lookup must use the MEDIA peer's id (mirrors
        // `propagate_hold_to_leg`): a parallel-fork winner's peer keeps its
        // `fork-N` id after the logical leg is renamed `callee`, so matching
        // by the logical id alone misses the bridge. Hold then left the route
        // armed while switching the held leg's egress to hold music, and the
        // subsequent unhold re-arm short-circuited as an idempotent no-op
        // (`select_pair` ptr_eq + `bridge()` route_active/last_bridged guard,
        // both silent) — the held party stayed on hold music forever
        // (tier3 hold_unhold flake, 2026-12 forensics: media.route never
        // re-selected after unhold, final `egress_mode="pcm_pacing"`).
        let held_side = self.bridge().and_then(|mb| {
            mb.side_for_leg(peer.id()).or_else(|| mb.side_for_leg(leg_id))
        });
        if held_side.is_some() {
            if let Some(mb) = self.bridge_mut() {
                mb.unbridge().await?;
            }
        }
        peer.pause_rtp_timeout();
        // The held peer legitimately stops sending — suppress stall edges.
        peer.set_ingress_quiet_expected(true);
        let music = music.or_else(|| self.resolve_hold_music(&[]));
        let source = match &music {
            Some(crate::call::domain::MediaSource::File { path })
            | Some(crate::call::domain::MediaSource::Url { url: path }) => {
                let resolved = if path.starts_with("http://") || path.starts_with("https://") {
                    path.clone()
                } else {
                    Self::resolve_audio_file_path(path)
                };
                match crate::media::audio_source::FileAudioSource::new(resolved, true).await {
                    Ok(audio) => crate::media::egress::EgressSource::Media {
                        audio: Box::new(audio),
                        loop_playback: true,
                        on_end: None,
                    },
                    Err(error) => {
                        warn!(session_id = %self.id, %leg_id, %error, "Hold music failed; using silence");
                        crate::media::egress::EgressSource::Silence
                    }
                }
            }
            _ => crate::media::egress::EgressSource::Silence,
        };
        match source {
            crate::media::egress::EgressSource::Media {
                audio,
                loop_playback,
                ..
            } => {
                peer.play_media(audio, loop_playback).await?;
            }
            source => peer.set_egress_source(source).await?,
        }
        // The bridge is down: retarget the recorder so the hold window keeps
        // both parties' live mic audio instead of going silent.
        self.apply_hold_recording_routes();
        Ok(())
    }

    /// While held, the recording keeps only the hold music (xlsx 表(2) P13,
    /// Q2.A 口径「保持期录音只留保持音」): both parties' live mics stay out
    /// of the hold window — speech during hold is not call content — and the
    /// held party's own lane continues with what they actually hear (the MOH
    /// egress). This replaces the earlier keep-live-mics tradeoff: the held
    /// window previously recorded both mics, which surfaced the far party's
    /// voice in the agent's recording while they were supposed to be on hold.
    /// Consult/private legs keep their (None, None) routes — the privacy
    /// property of `hold_recording_*_without_private_speech` is preserved.
    pub(crate) fn apply_hold_recording_routes(&self) {
        let caller_id = LegId::from("caller");
        // After an attended handoff the retained room leg IS the recorded
        // peer — its hold lane must survive (the customer listens to MOH
        // through it) instead of being muted like an ordinary held leg.
        let retained_leg = self
            .conference
            .as_ref()
            .filter(|_| self.transfer_partner.is_some())
            .map(|room| &room.leg_id);
        for (id, leg) in self.legs.iter() {
            let Some(media) = self.media_leg(id) else {
                continue;
            };
            if leg.state == LegState::Hold && retained_leg.is_none_or(|retained| retained == id) {
                // Held party: drop their mic (ingress), keep the music they
                // hear (egress) on their own lane so the recording timeline
                // mirrors their experience (voice → MOH → voice).
                let lane = if *id == caller_id {
                    crate::media::media_recorder::CaptureChannel::Caller
                } else {
                    crate::media::media_recorder::CaptureChannel::Callee
                };
                media.ingress_tap().set_capture_route(None, Some(lane));
            } else {
                media.ingress_tap().set_capture_route(None, None);
            }
        }
    }

    pub(crate) async fn handle_unhold(&mut self, leg_id: LegId) -> Result<()> {
        info!(session_id = %self.id, %leg_id, "Handling unhold with SDP renegotiation");

        self.require_leg(&leg_id)?;

        let Some(leg) = self.legs.get(&leg_id) else {
            warn!(session_id = %self.id, %leg_id, "Leg disappeared between require_leg and access");
            return Err(anyhow::anyhow!("Leg not found: {}", leg_id));
        };
        if leg.state != LegState::Hold {
            // Leg state may have drifted from the media config; when the pair
            // exists but the route is down, unhold must still restore it.
            let media_bridge_paired = self
                .media
                .bridge
                .as_ref()
                .is_some_and(|mb| mb.leg(LegSide::A).is_some() && mb.leg(LegSide::B).is_some());
            let held_media_config = self.conference_bridge.conf_id.is_none()
                && !self.bridge().is_some_and(|mb| mb.is_bridged())
                && (self.bridge.legs.len() == 2 || media_bridge_paired);
            if !held_media_config {
                info!(session_id = %self.id, %leg_id, state = ?leg.state, "Leg is not on hold, skipping unhold");
                return Ok(());
            }
            info!(session_id = %self.id, %leg_id, state = ?leg.state,
                "Unhold: leg state drifted from media config — restoring media path without re-INVITE");
            self.update_leg_state(&leg_id, LegState::Connected);
            if self.bridge.legs.len() != 2
                && let Some(mb) = self.media.bridge.as_ref()
            {
                let pair: Vec<LegId> = [mb.leg(LegSide::A), mb.leg(LegSide::B)]
                    .into_iter()
                    .flatten()
                    .map(|leg| leg.id().clone())
                    .collect();
                if pair.len() == 2 {
                    self.bridge = BridgeConfig::bridge(pair[0].clone(), pair[1].clone());
                }
            }
            if self.conference_bridge.conf_id.is_none() {
                self.update_media_path().await;
            }
            if let Some(peer) = self.media_leg(&leg_id) {
                peer.resume_rtp_timeout();
                peer.set_ingress_quiet_expected(false);
            }
            return Ok(());
        }

        // Transfer-room held leg: release the hold gate — the forward loop
        // switches back to the mixer feed in place (no re-join, no leg-level
        // source swap; the room lifecycle is untouched).
        if self.transfer_partner.is_some()
            && let Some(handle) = self.legs.conference_bridge_handle(&leg_id)
        {
            handle.set_hold(false);
            info!(
                session_id = %self.id,
                %leg_id,
                "Transfer-room hold gate released — mixer feed restored"
            );
        }

        let unhold_sdp = self.generate_sdp_for_side(&leg_id, false)?;
        self.send_reinvite_to_leg(&leg_id, unhold_sdp).await?;

        // Joining Charlie already selected mixer output. Resume direct A/B
        // only when consultation was cancelled and the mixer was left.
        self.update_leg_state(&leg_id, LegState::Connected);
        // Direct-dialed calls select the media pair directly and never
        // populate the logical bridge (see the ResumeMedia recovery).
        // Unhold is an explicit request to resume audio — recover the pair
        // from the live media bridge so the route actually comes back.
        if self.bridge.legs.len() != 2
            && let Some(mb) = self.media.bridge.as_ref()
        {
            let pair: Vec<LegId> = [mb.leg(LegSide::A), mb.leg(LegSide::B)]
                .into_iter()
                .flatten()
                .map(|leg| leg.id().clone())
                .collect();
            if pair.len() == 2 {
                info!(
                    session_id = %self.id,
                    leg_a = %pair[0], leg_b = %pair[1],
                    "Unhold: logical bridge pair missing — recovered from media bridge"
                );
                self.bridge = BridgeConfig::bridge(pair[0].clone(), pair[1].clone());
            } else {
                // Diagnosability: the media bridge has no complete side pair —
                // the logical bridge stays as-is and update_media_path below
                // will report why it cannot re-arm.
                debug!(
                    session_id = %self.id,
                    "Unhold: media bridge sides incomplete — logical pair left unrestored"
                );
            }
        }
        if self.conference_bridge.conf_id.is_none() {
            // Diagnostics for the unhold-restore forensics: which pair is
            // requested and does the callee slot still resolve to a media peer
            // (parallel-fork winner renames the logical leg to `callee` while
            // the media peer keeps its `fork-N` id).
            let callee_peer = self
                .media_leg(&leg_id)
                .map(|p| p.id().to_string())
                .unwrap_or_else(|| "NONE".to_string());
            debug!(
                session_id = %self.id,
                %leg_id,
                logical_bridge = ?self.bridge.legs,
                media_peer = %callee_peer,
                media_bridge_sides = ?self.media.bridge.as_ref().map(|mb| [
                    mb.leg(LegSide::A).map(|l| l.id().to_string()),
                    mb.leg(LegSide::B).map(|l| l.id().to_string()),
                ]),
                "Unhold: restoring media path"
            );
            self.update_media_path().await;
        }
        if let Some(peer) = self.media_leg(&leg_id) {
            peer.resume_rtp_timeout();
            peer.set_ingress_quiet_expected(false);
        }
        self.update_leg_state(&leg_id, LegState::Connected);
        // Home-proxy mirror legs stay silent (see the unified hold-transition
        // reporter): the registration node's session owns this dialog's hold
        // reporting.
        if !self
            .legs
            .get(&leg_id)
            .is_some_and(|leg| leg.remote_registered)
        {
            if !self.server.session_hooks.is_empty() {
                let ctx = self.session_hook_ctx();
                let leg_id_str = leg_id.to_string();
                for hook in self.server.session_hooks.iter() {
                    hook.on_call_unheld(&ctx, &leg_id_str).await;
                }
            }
            // Core unhold event (replaces the former `cc_unheld`).
            self.emit_typed_rwi_event(&crate::rwi::CallUnheld {
                leg_role: self.leg_role_of(leg_id.as_str()),
                call_id: self.context.session_id.clone(),
                leg_id: leg_id.to_string(),
            });
        }
        self.restore_recording_routes();
        Ok(())
    }

    pub(super) async fn apply_reinvite_answer(
        &mut self,
        leg_id: &LegId,
        offer: &str,
        response: &rsipstack::sip::Response,
    ) -> Result<()> {
        if let Some(peer) = self.media_leg(leg_id)
            && let Some(answer) = Self::extract_sdp(response.body())
        {
            // Commit only after SIP accepts the offer. A rejection keeps the previous media state.
            let offer = Self::parse_sdp(rustrtc::SdpType::Offer, offer, "local re-INVITE")?;
            Self::parse_sdp(rustrtc::SdpType::Answer, &answer, "re-INVITE answer")?;
            peer.pc().set_local_description(offer)?;
            peer.apply_remote_sdp(&answer, rustrtc::SdpType::Answer).await?;
            peer.refresh_observer();
            self.legs.set_answer(leg_id.clone(), answer);
        }
        Ok(())
    }

    /// Send a re-INVITE (e.g. hold/unhold SDP) to the dialog of the target leg
    /// ("caller" → the primary caller dialog; "callee" → the callee dialog).
    pub(crate) async fn send_reinvite_to_leg(&mut self, leg_id: &LegId, sdp: String) -> Result<()> {
        let has_dialog = if leg_id.as_str() == "caller" {
            self.caller_dialog.is_some()
        } else {
            matches!(
                self.legs.get_dialog(leg_id),
                Some(rsipstack::dialog::dialog::Dialog::Invite(_))
            )
        };
        if !has_dialog {
            debug!(session_id = %self.id, %leg_id, "No dialog to re-INVITE for leg");
            return Ok(());
        }
        let headers = Self::sdp_headers();
        match self
            .send_mid_dialog_request_to_leg(
                leg_id,
                rsipstack::sip::Method::Invite,
                headers,
                Some(sdp.as_bytes().to_vec()),
            )
            .await?
        {
            Some(response) => {
                let status = response.status_code.code();
                if StatusCode::from(status).kind() == rsipstack::sip::StatusCodeKind::Successful {
                    self.apply_reinvite_answer(leg_id, &sdp, &response).await?;
                    info!(session_id = %self.id, status = %status, "re-INVITE accepted");
                    Ok(())
                } else {
                    Err(anyhow!("re-INVITE rejected with status {}", status))
                }
            }
            None => Err(anyhow!("re-INVITE timed out")),
        }
    }
}
