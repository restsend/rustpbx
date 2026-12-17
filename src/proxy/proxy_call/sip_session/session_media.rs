use super::prelude::*;
use super::session::SipSession;
use super::util::{CalleeError, into_callee_err};
use crate::media::MediaNegotiationError;
use crate::proxy::call::parse_allowed_codecs;
use crate::proxy::routing::trunk_dest_host_port;

#[derive(Debug)]
struct DownstreamMediaError(anyhow::Error);

impl std::fmt::Display for DownstreamMediaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for DownstreamMediaError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

fn is_local_media_resource_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| match cause.downcast_ref::<rustrtc::RtcError>() {
        Some(
            rustrtc::RtcError::AddrInUse
            | rustrtc::RtcError::Transport(_)
            | rustrtc::RtcError::Timeout(_),
        ) => true,
        Some(rustrtc::RtcError::InvalidState(msg)) => msg.contains("ICE gathering failed"),
        Some(rustrtc::RtcError::Internal(msg)) => {
            msg.contains("No available even RTP ports")
                || msg.contains("RTP socket bind failed")
                || msg.contains("RTP direct error")
                || msg.contains("ICE error")
                || msg.contains("ICE restart failed")
        }
        _ => false,
    })
}

fn is_media_negotiation_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        if cause.is::<MediaNegotiationError>() || cause.is::<rustrtc::SdpError>() {
            return true;
        }
        match cause.downcast_ref::<rustrtc::RtcError>() {
            Some(
                rustrtc::RtcError::InvalidConfiguration(_)
                | rustrtc::RtcError::Protocol(_)
                | rustrtc::RtcError::NotImplemented(_),
            ) => true,
            Some(rustrtc::RtcError::Internal(msg)) => {
                let lower = msg.to_ascii_lowercase();
                lower.contains("crypto suite")
                    || lower.contains("key params")
                    || lower.contains("invalid base64 key")
                    || lower.contains("invalid key length")
                    || lower.contains("mki")
                    || lower.contains("srtp error")
                    || lower.contains("dtls")
                    || lower.contains("no transceiver found for mid")
            }
            _ => false,
        }
    })
}

pub(crate) fn classify_media_setup_error(err: &anyhow::Error) -> CalleeError {
    if is_local_media_resource_error(err) {
        return into_callee_err(
            &StatusCode::ServerInternalError,
            Some(r#"SIP;cause=500;text="Media resource allocation failed""#.to_string()),
        );
    }

    if is_media_negotiation_error(err) {
        if err.chain().any(|cause| cause.is::<DownstreamMediaError>()) {
            return into_callee_err(
                &StatusCode::BadGateway,
                Some(r#"SIP;cause=502;text="Downstream media negotiation failed""#.to_string()),
            );
        }
        return into_callee_err(
            &StatusCode::NotAcceptableHere,
            Some(r#"SIP;cause=488;text="Media negotiation failed""#.to_string()),
        );
    }

    into_callee_err(
        &StatusCode::ServerInternalError,
        Some(r#"SIP;cause=500;text="Media session setup failed""#.to_string()),
    )
}

// ===================================================================
// Media negotiation & SDP handling for SipSession
// (moved from sip_session/session.rs — the media-domain cluster:
// SDP parse/offer/answer/codecs, media legs, early media, video,
// media health monitor, media-path updates).
// ===================================================================

impl SipSession {
    /// Build a `LegConfig` for a MediaBridge leg from the dialplan media
    /// settings. Shared by all leg-creation paths (`ensure_media_leg`,
    /// `ensure_caller_leg`, `create_callee_track`) so transport/codec/port
    /// handling stays consistent.
    /// Whether the media path carries video: only `VideoPolicy::Strip`
    /// disables it (video transcoding is not implemented, so the other
    /// policies all relay at the transport level).
    pub(crate) fn video_relay_enabled(&self) -> bool {
        !matches!(
            self.context.dialplan.media.video_policy,
            Some(crate::proxy::routing::VideoPolicy::Strip)
        )
    }

    /// Mode B fax relay (DEC-6): when the trunk enables `t38_relay`, the
    /// `m=image` UDPTL m-line is terminated on PBX relay sockets and pumped
    /// to the far end (the T.30 session runs end to end). Unset strips the
    /// image m-line from anchored answers (M0 safety — both ends stay on the
    /// negotiated audio codec).
    pub(crate) fn image_relay_enabled(&self) -> bool {
        self.context.dialplan.media.t38_relay == Some(true)
    }

    pub(crate) fn video_caps_from_sdp(&self, sdp: &str) -> Vec<rustrtc::VideoCapability> {
        let proxy_config = self.server.proxy_config.load();
        crate::media::negotiate::MediaNegotiator::video_caps_for_config(
            &crate::media::negotiate::MediaNegotiator::extract_video_codecs(sdp),
            &proxy_config.video_codecs,
        )
    }

    /// Media endpoints outlive bridge membership and are owned by the session.
    pub fn media_leg(&self, id: &LegId) -> Option<crate::media::leg::Leg> {
        self.legs.media_leg(id)
    }

    pub(crate) fn media_side_for_leg(&self, id: &LegId) -> Option<LegSide> {
        self.bridge().and_then(|mb| mb.side_for_leg(id))
    }

    pub(crate) fn check_media_proxy(context: &CallContext, mode: &MediaProxyMode) -> bool {
        if context.dialplan.recording.enabled {
            return true;
        }

        let app_or_queue_flow = matches!(
            context.dialplan.flow,
            crate::call::DialplanFlow::Application { .. } | crate::call::DialplanFlow::Queue { .. }
        );

        match mode {
            MediaProxyMode::All => true,
            // In Auto/NAT mode, keep media anchored for app/queue flows because
            // they require playback/injection capabilities.
            MediaProxyMode::Auto | MediaProxyMode::Nat => app_or_queue_flow,
            MediaProxyMode::None => false,
            _ => false,
        }
    }

    /// True when media bypasses the local bridge entirely (pure B2BUA
    /// passthrough at the signaling layer).
    pub(super) fn bypasses_local_media(&self) -> bool {
        self.media_profile.path == MediaPathMode::Bypass
            && self.media_leg(&LegId::from("caller")).is_none()
    }

    /// Monitor the bridge's media-health snapshots: append a bounded number
    /// of `media_health` trace entries (periodic + at first stall) and fire
    /// `proxy.media_stalled` (CDR error chip + RWI `call_error`) once per
    /// leg that keeps receiving zero inbound RTP while the route is active —
    /// the mid-call signal for firewall / mis-advertised-address black holes.
    /// Ensure the proxy role has an independent media peer, using the codecs
    /// negotiated in `sdp` if needed. Idempotent.
    pub(crate) async fn ensure_media_leg(
        &mut self,
        side: LegSide,
        sdp: &str,
        transport: crate::media::TransportMode,
    ) -> Result<()> {
        let codecs = crate::media::negotiate::MediaNegotiator::extract_codec_params(sdp).audio;
        // Answerer legs need a video transceiver whenever the remote offer
        // carries video (rustrtc's answer builder requires a transceiver per
        // remote section), so the caps are always derived from `sdp`. The video
        // policy (strip) is enforced when the answer SDP is assembled.
        let video_codecs = self.video_caps_from_sdp(sdp);
        let leg_name = match side {
            LegSide::A => "caller",
            LegSide::B => "callee",
        };
        let cfg = self.build_leg_config(&LegId::from(leg_name), transport, codecs, video_codecs);
        if self.media_leg(&LegId::from(leg_name)).is_some() {
            return Ok(());
        }
        let recorder_sender = match side {
            LegSide::A => self.setup_recording_capture(),
            LegSide::B => {
                // The callee leg feeds the SAME recording task so its ingress
                // (the agent mic) can become the recorder's B channel while
                // the call is held. The tap starts fully off -- the caller leg
                // owns both channels while bridged -- and is retargeted by
                // `apply_hold_recording_routes` on hold.
                self.media.recording.capture_sender()
            }
        };
        let route = match side {
            LegSide::A => crate::media::CaptureRoute::Classic,
            LegSide::B => crate::media::CaptureRoute::Deferred,
        };
        let leg = crate::media::create_leg(leg_name, &cfg, recorder_sender, route)?;
        self.attach_media_leg(&LegId::from(leg_name), leg);
        if side == LegSide::A {
            self.spawn_dtmf_forwarder();
        }
        Ok(())
    }

    pub(crate) fn extract_sdp(body: &[u8]) -> Option<String> {
        if body.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(body).to_string())
        }
    }

    pub(crate) fn sdp_headers() -> Vec<rsipstack::sip::Header> {
        vec![rsipstack::sip::Header::ContentType(
            "application/sdp".into(),
        )]
    }

    /// Negotiate a video m-line with the opposite anchored leg before
    /// answering a re-INVITE that adds video. The outgoing SDP is generated by
    /// that leg's own PeerConnection, so it advertises RustPBX's transport
    /// addresses rather than leaking the source endpoint's addresses through
    /// the B2BUA.
    pub(crate) async fn negotiate_added_video_with_peer(
        &mut self,
        source_leg_id: &LegId,
        target_leg_id: &LegId,
        method: rsipstack::sip::Method,
        offered_caps: &[rustrtc::VideoCapability],
    ) -> Result<Vec<rustrtc::VideoCapability>> {
        if offered_caps.is_empty() {
            return Ok(Vec::new());
        }
        let target_leg = self
            .media_leg(target_leg_id)
            .ok_or_else(|| anyhow!("opposite media leg is unavailable for video re-INVITE"))?;

        // A SIP peer can accept BUNDLE even on a plain RTP or SDES leg.
        // Keep the new video formats distinct from the existing audio formats.
        let audio_profile = target_leg.negotiated();
        let configured_audio = target_leg
            .pc()
            .config()
            .media_capabilities
            .as_ref()
            .into_iter()
            .flat_map(|capabilities| capabilities.audio.iter().map(|cap| cap.payload_type));
        let negotiated_audio = audio_profile.iter().flat_map(|profile| {
            profile
                .audio
                .iter()
                .map(|codec| codec.payload_type)
                .chain(profile.dtmf_pts.iter().copied())
        });
        let previous_remote_video: Vec<_> = target_leg
            .pc()
            .remote_description()
            .map(|desc| MediaNegotiator::extract_video_codecs(&desc.to_sdp_string()))
            .unwrap_or_default();
        let existing_video: Vec<_> = audio_profile
            .iter()
            .flat_map(|profile| profile.video.iter().cloned())
            .chain(previous_remote_video)
            .collect();
        let target_video_caps = allocate_target_video_payload_types(
            offered_caps,
            configured_audio.chain(negotiated_audio),
            &existing_video,
        )?;
        let source_target_video_caps: Vec<_> = offered_caps
            .iter()
            .cloned()
            .zip(target_video_caps.iter().cloned())
            .collect();

        target_leg.pc().set_video_capabilities(target_video_caps.clone());
        crate::media::leg::ensure_video_sender_for_pc(target_leg.pc(), &target_video_caps[0])?;
        if let Some(transceiver) = target_leg
            .pc()
            .get_transceivers()
            .into_iter()
            .find(|transceiver| transceiver.kind() == rustrtc::MediaKind::Video)
        {
            transceiver.set_direction(rustrtc::TransceiverDirection::SendRecv);
        }
        let generated_offer = target_leg.prepare_offer().await?;
        let mut target_offer_sdp = MediaNegotiator::rewrite_video_capabilities(
            rustrtc::SdpType::Offer,
            &generated_offer.to_sdp_string(),
            &target_video_caps,
        )
        .map_err(|error| anyhow!("failed to build opposite-leg video offer: {error}"))?;

        // A video-only change must not reorder or expand the already selected
        // audio codec. Keep the target leg's current audio and DTMF entries.
        if let Some(profile) = audio_profile {
            let mut selected_audio = Vec::new();
            if let Some(audio) = profile.audio {
                selected_audio.push(audio.to_codec_info());
            }
            if let Some(dtmf) = profile.dtmf {
                selected_audio.push(dtmf.to_codec_info());
            }
            if !selected_audio.is_empty()
                && let Some(rewritten) =
                    crate::media::negotiate::MediaNegotiator::rewrite_sdp_codec_list(
                        &target_offer_sdp,
                        &selected_audio,
                    )
            {
                target_offer_sdp = rewritten;
            }
        }

        let target_offer = Self::parse_sdp(
            rustrtc::SdpType::Offer,
            &target_offer_sdp,
            "opposite-leg video re-INVITE offer",
        )?;
        let offered_codec_names: Vec<_> = offered_caps
            .iter()
            .map(|cap| cap.codec_name.as_str())
            .collect();
        info!(
            session_id = %self.id,
            %source_leg_id,
            %target_leg_id,
            codecs = ?offered_codec_names,
            "propagating added video to opposite anchored leg"
        );
        let response = self
            .send_mid_dialog_request_to_leg(
                target_leg_id,
                method,
                Self::sdp_headers(),
                Some(target_offer_sdp.as_bytes().to_vec()),
            )
            .await?
            .ok_or_else(|| anyhow!("opposite-leg video re-INVITE timed out"))?;

        if response.status_code.kind() != rsipstack::sip::status_code::StatusCodeKind::Successful {
            warn!(
                session_id = %self.id,
                %target_leg_id,
                status = %response.status_code,
                "opposite leg rejected video re-INVITE"
            );
            return Ok(Vec::new());
        }
        let peer_answer_sdp = Self::extract_sdp(response.body())
            .ok_or_else(|| anyhow!("opposite-leg video re-INVITE returned no SDP"))?;
        // The peer answers the target-leg offer and therefore echoes the
        // target-leg PT. Return the paired source capability when building the
        // source-leg answer, so a non-BUNDLE PT such as 96 remains 96 even when
        // the WebRTC target had to advertise it as 97.
        let peer_accepted_video = MediaNegotiator::extract_video_codecs(&peer_answer_sdp);
        let accepted_caps: Vec<_> = source_target_video_caps
            .iter()
            .filter_map(|(source_cap, target_cap)| {
                let accepted_cap = peer_accepted_video.iter().find(|accepted_cap| {
                    accepted_cap.payload_type == target_cap.payload_type
                        && accepted_cap.matches_relay_capability(target_cap)
                })?;
                let mut cap = source_cap.clone();
                cap.fmtp = accepted_cap.fmtp.clone();
                if accepted_cap.rtx_payload_type != target_cap.rtx_payload_type
                    || accepted_cap.rtx_payload_type.is_none()
                {
                    cap.rtx_payload_type = None;
                }
                Some(cap)
            })
            .collect();
        let accepted_codec_names: Vec<_> = accepted_caps
            .iter()
            .map(|cap| cap.codec_name.as_str())
            .collect();
        info!(
            session_id = %self.id,
            %target_leg_id,
            codecs = ?accepted_codec_names,
            "opposite anchored leg answered added-video negotiation"
        );

        // Commit the prepared local offer only after the peer accepted it. A
        // rejection therefore leaves rustrtc in Stable instead of requiring a
        // rollback (which it does not support).
        target_leg
            .pc()
            .set_local_description(target_offer)
            .map_err(|error| anyhow!("failed to commit opposite-leg video offer: {error}"))?;
        target_leg
            .apply_remote_sdp(&peer_answer_sdp, rustrtc::SdpType::Answer)
            .await?;
        target_leg.refresh_observer();

        self.legs
            .set_answer(target_leg_id.clone(), peer_answer_sdp.clone());
        match target_leg_id.as_str() {
            "caller" => {
                self.media.caller_offer = Some(peer_answer_sdp);
                self.media.answer = Some(target_offer_sdp);
            }
            "callee" => {
                self.media.callee_offer = Some(target_offer_sdp);
                self.media.callee_answer_sdp = Some(peer_answer_sdp);
            }
            _ => {}
        }

        Ok(accepted_caps)
    }

    pub(crate) fn parse_sdp(
        sdp_type: rustrtc::SdpType,
        sdp: &str,
        context: &str,
    ) -> anyhow::Result<rustrtc::SessionDescription> {
        rustrtc::SessionDescription::parse(sdp_type, sdp)
            .map_err(|e| anyhow::anyhow!("Failed to parse {} SDP: {}", context, e))
    }

    /// Send 183 Session Progress with early media audio played to the caller.
    /// Supports file paths and `tone://frequency,duration_ms` format. The ring
    /// tone loops until the callee answers; the caller-side handle is dropped.
    pub(crate) async fn send_early_media_tone(&mut self, audio_path: &str) -> Result<()> {
        let loop_playback = !audio_path.starts_with("tone://");
        self.send_early_media(audio_path, loop_playback)
            .await
            .map(|_| ())
    }

    /// Play a one-shot early-media cue (e.g. a failure/beep tone) through the
    /// caller media peer.
    pub(crate) async fn send_early_media_cue(
        &mut self,
        audio_path: &str,
    ) -> Result<Option<crate::media::media_bridge::PlaybackHandle>> {
        let loop_playback = !audio_path.starts_with("tone://");
        self.send_early_media(audio_path, loop_playback).await
    }

    /// Prepare the caller media peer, send 183 Session Progress,
    /// and play `audio_path` as early media (ringback tone or short cue).
    /// Returns the playback handle when audio actually started.
    pub(crate) async fn send_early_media(
        &mut self,
        audio_path: &str,
        loop_playback: bool,
    ) -> Result<Option<crate::media::media_bridge::PlaybackHandle>> {
        // Ensure caller media exists before sending early audio.
        if let Err(e) = self.ensure_caller_leg().await {
            warn!(session_id = %self.id,
                session_id = %self.context.session_id,
                error = %e,
                "Failed to ensure caller leg for 183 early media"
            );
            return Ok(None);
        }

        let peer = self
            .media_leg(&LegId::from("caller"))
            .ok_or_else(|| anyhow!("No caller media peer"))?;
        if !self.media.early_media_sent {
            let answer_sdp = if peer.pc().signaling_state() == rustrtc::SignalingState::HaveRemoteOffer {
                let draft = self.media.answer.as_deref().ok_or_else(|| anyhow!("No caller SDP for early media"))?;
                peer.commit_local_answer(draft, rustrtc::SdpType::Pranswer).await?
            } else if let Some(local) = peer.pc().local_description() {
                local.to_sdp_string()
            } else {
                warn!(session_id = %self.id, "Cannot send 183: no local SDP available on caller leg");
                return Ok(None);
            };

            self.media.answer = Some(answer_sdp.clone());
            self.media.early_media_sent = true;

            // Send 183 Session Progress with SDP
            let ringing_result: anyhow::Result<()> = match self.caller_dialog.as_ref() {
                Some(dialog) => dialog
                    .ringing(Some(Self::sdp_headers()), Some(answer_sdp.into_bytes()))
                    .map_err(|e| anyhow!("{}", e)),
                None => Ok(()),
            };
            if let Err(e) = ringing_result {
                warn!(session_id = %self.context.session_id, error = %e, "Failed to send 183 Session Progress");
            } else {
                info!(session_id = %self.context.session_id, "Sent 183 Session Progress with early media");
            }
        }

        let audio: Box<dyn crate::media::audio_source::AudioSource> =
            if let Some(spec) = audio_path.strip_prefix("tone://") {
                let (frequency, duration) = spec
                    .split_once(',')
                    .ok_or_else(|| anyhow!("Invalid tone spec: {}", spec))?;
                Box::new(crate::media::audio_source::ToneAudioSource::new(
                    frequency.trim().parse()?,
                    Duration::from_millis(
                        duration
                            .trim()
                            .parse::<u64>()?
                            .max(Self::MIN_TONE_DURATION_MS),
                    ),
                    8000,
                )?)
            } else {
                Box::new(
                    crate::media::audio_source::FileAudioSource::new(
                        Self::resolve_audio_file_path(audio_path),
                        loop_playback,
                    )
                    .await?,
                )
            };
        if let Some(mb) = self.bridge_mut() {
            mb.unbridge().await?;
        }
        let handle = peer.play_media(audio, loop_playback).await?;
        self.record_play_start("progress-media", "ringback");
        Ok(Some(handle))
    }

    /// Final audio codec normalization for answers generated by PeerConnection.
    /// This keeps answer audio as an offer subset, ordered by the peer answer
    /// when available, while preserving the caller-offered payload types.
    pub(crate) fn rewrite_answer_to_selected_audio_codecs(
        &self,
        answer_sdp: &str,
        offer_sdp: &str,
        preferred_peer_sdp: Option<&str>,
        previous_negotiated_codec: Option<CodecType>,
        context: &str,
    ) -> String {
        let allow_codecs = self.resolve_effective_codecs();
        let Some(selected_audio_codecs) = MediaNegotiator::select_answer_codecs(
            offer_sdp,
            preferred_peer_sdp,
            previous_negotiated_codec,
            &allow_codecs,
        ) else {
            warn!(session_id = %self.id,
                session_id = %self.context.session_id,
                context,
                "No compatible audio codec selected for SDP answer"
            );
            return answer_sdp.to_string();
        };
        debug!(
            session_id = %self.context.session_id,
            context,
            previous_negotiated_codec = ?previous_negotiated_codec,
            selected_audio_codecs = ?selected_audio_codecs.iter().map(|c| (c.payload_type, &c.codec, c.clock_rate)).collect::<Vec<_>>(),
            "SDP answer codec selection before rewrite"
        );

        MediaNegotiator::rewrite_sdp_codec_list(answer_sdp, &selected_audio_codecs).unwrap_or_else(
            || {
                warn!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    context,
                    "Failed to rewrite SDP answer to selected audio codec"
                );
                answer_sdp.to_string()
            },
        )
    }

    /// Custom (non-standard) SDP `a=` attribute pass-through gate for the
    /// active trunk path — source and destination trunks AND'd together
    /// during routing; `true` (the default) when no trunk gate applies.
    pub(crate) fn custom_sdp_attrs_passthrough_enabled(&self) -> bool {
        self.context.dialplan.passthrough_custom_sdp_attrs
    }

    /// Applies the per-trunk custom-SDP-attribute policy to the outbound
    /// callee offer. Anchored offers are generated by the local
    /// PeerConnection, so the caller's original custom attributes must be
    /// copied in explicitly (pass-through, the default); strip removes them
    /// when a trunk opts out. Pass-through offers already carry the caller's
    /// attributes — the copy dedupes to a no-op for them.
    pub(crate) fn apply_custom_sdp_attr_policy_to_offer(&self, offer: String) -> String {
        if !self.custom_sdp_attrs_passthrough_enabled() {
            return crate::media::sdp_attrs::strip_custom_attrs_sdp(
                &offer,
                rustrtc::SdpType::Offer,
            );
        }
        let Some(raw_offer) = self.media.raw_caller_offer.as_deref() else {
            return offer;
        };
        if raw_offer == offer {
            return offer;
        }
        let (Ok(mut target), Ok(source)) = (
            rustrtc::SessionDescription::parse(rustrtc::SdpType::Offer, &offer),
            rustrtc::SessionDescription::parse(rustrtc::SdpType::Offer, raw_offer),
        ) else {
            return offer;
        };
        crate::media::sdp_attrs::passthrough_custom_attrs(&source, &mut target);
        target.to_sdp_string()
    }

    /// Applies the per-trunk custom-SDP-attribute policy to the caller-facing
    /// answer. Anchored answers are rebuilt by the local PeerConnection, so
    /// the callee's custom attributes must be copied in explicitly
    /// (`peer_sdp` = the callee answer; pass-through, the default). Strip
    /// removes them when a trunk opts out — `peer_sdp` is then unused.
    /// Bypass answers carry the peer attributes already (`peer_sdp` = None).
    pub(crate) fn apply_custom_sdp_attr_policy_to_answer(
        &self,
        answer: Option<String>,
        peer_sdp: Option<&str>,
    ) -> Option<String> {
        let Some(answer) = answer else {
            return None;
        };
        if !self.custom_sdp_attrs_passthrough_enabled() {
            return Some(crate::media::sdp_attrs::strip_custom_attrs_sdp(
                &answer,
                rustrtc::SdpType::Answer,
            ));
        }
        let Some(peer_sdp) = peer_sdp else {
            return Some(answer);
        };
        let (Ok(mut target), Ok(source)) = (
            rustrtc::SessionDescription::parse(rustrtc::SdpType::Answer, &answer),
            rustrtc::SessionDescription::parse(rustrtc::SdpType::Answer, peer_sdp),
        ) else {
            return Some(answer);
        };
        crate::media::sdp_attrs::passthrough_custom_attrs(&source, &mut target);
        Some(target.to_sdp_string())
    }

    pub(crate) async fn prepare_callee_media_offer(
        &mut self,
        target: &crate::call::Location,
    ) -> Result<Option<Vec<u8>>> {
        let callee_is_webrtc = Self::callee_supports_webrtc(target);

        // Transport-aware parallel-fork caching. When multiple fork
        // targets share the same transport type, reuse the cached offer so all
        // forks promise the same bound port. Regenerate when transport differs
        // (e.g. one WebRTC fork and one RTP fork).
        if let Some(cached) = &self.media.callee_offer {
            if self.media.callee_offer_cached_webrtc == Some(callee_is_webrtc) {
                return Ok(Some(cached.clone().into_bytes()));
            }
        }
        self.media.callee_offer_cached_webrtc = Some(callee_is_webrtc);

        let caller_is_webrtc = self.is_caller_webrtc();
        let callee_sdp = if self.bypasses_local_media() && caller_is_webrtc == callee_is_webrtc {
            let allow_codecs = self.resolve_effective_codecs();
            if !allow_codecs.is_empty() {
                if let Some(ref caller_offer) = self.media.caller_offer {
                    let selected_codecs =
                        MediaNegotiator::build_codec_list_from_offer(caller_offer, &allow_codecs);
                    if selected_codecs.is_empty() {
                        warn!(session_id = %self.id,
                            session_id = %self.context.session_id,
                            context = "bypass callee offer",
                            "No compatible audio codec selected for pass-through SDP offer"
                        );
                        Some(caller_offer.clone())
                    } else {
                        Some(MediaNegotiator::rewrite_sdp_codec_list(
                            caller_offer,
                            &selected_codecs,
                        )
                        .unwrap_or_else(|| {
                            warn!(session_id = %self.id,
                                session_id = %self.context.session_id,
                                context = "bypass callee offer",
                                "Failed to rewrite pass-through SDP offer to selected audio codec list"
                            );
                            caller_offer.clone()
                        }))
                    }
                } else {
                    self.media.caller_offer.clone()
                }
            } else {
                self.media.caller_offer.clone()
            }
        } else {
            Some(self.create_callee_track(callee_is_webrtc).await?)
        };
        // Custom-SDP-attribute gate: copy the caller's original custom attrs
        // into a regenerated (anchored) offer, or strip them from the
        // pass-through offer when a trunk opted out. Runs before the offer is
        // cached so every fork of this target sees the same SDP.
        let callee_sdp = callee_sdp.map(|sdp| self.apply_custom_sdp_attr_policy_to_offer(sdp));
        // Mode B (DEC-6): the bypass callee offer carries the image m-line
        // rewritten to the CALLEE relay socket, so the far end's UDPTL
        // datagrams land on the PBX pump.
        let callee_sdp = if self.image_relay_enabled() {
            // The relay bind is async (UDP socket): acquire outside the SDP map.
            let relay = crate::proxy::proxy_call::sip_session::t38_relay::T38Relay::acquire(
                &mut self.media.t38_relay,
                self.cancel_token.child_token(),
                self.context.dialplan.media.bind_ip.as_deref(),
            )
            .await;
            callee_sdp.map(|sdp| match relay {
                Ok(relay) => {
                    let ip = sdp
                        .lines()
                        .find(|line| line.starts_with("c=IN IP4 "))
                        .and_then(|line| line.split("IN IP4 ").nth(1).map(str::to_string))
                        .unwrap_or_else(|| "0.0.0.0".to_string());
                    crate::media::negotiate::MediaNegotiator::rewrite_image_relay(
                        &sdp,
                        &ip,
                        relay.callee_port(),
                    )
                    .unwrap_or(sdp)
                }
                Err(error) => {
                    warn!(session_id = %self.id, %error, "t38 relay bind failed; offer verbatim");
                    sdp
                }
            })
        } else {
            callee_sdp
        };
        self.media.callee_offer = callee_sdp.clone();
        Ok(callee_sdp.map(|s| s.into_bytes()))
    }

    /// Create an INDEPENDENT media peer for a parallel-fork leg.
    ///
    /// Unlike [`Self::prepare_callee_media_offer`], this does NOT use the
    /// shared "callee" leg or its offer cache: each fork device needs its own
    /// UDP port so the symmetric-RTP latch can bind to that specific fork's
    /// RTP source (the shared leg's latch races between forks and can stick
    /// to the loser's address, killing the winner's audio).
    pub(crate) async fn create_fork_media_offer(
        &mut self,
        target: &crate::call::Location,
        leg_id: &str,
    ) -> Result<Option<Vec<u8>>> {
        let callee_is_webrtc = Self::callee_supports_webrtc(target);
        let mode = self.callee_transport_mode(callee_is_webrtc);
        let leg_id = crate::call::domain::LegId::from(leg_id);

        let (peer, offer) = self.create_leg_peer(&leg_id, mode).await?;
        // Ensure the logical leg entry exists before setting the media peer —
        // set_media_leg/get_mut silently drops when the entry is absent, and
        // build_target_invite_option's set_transport also no-ops on missing
        // entries, so fork-{idx} legs must be explicitly inserted here.
        if self.legs.get(&leg_id).is_none() {
            self.legs.insert(
                leg_id.clone(),
                crate::call::domain::Leg::new(leg_id.clone()),
            );
        }
        self.attach_media_leg(&leg_id, peer);
        // Custom-SDP-attribute gate for fork legs: same treatment as the
        // shared callee offer (copy caller attrs into the fresh offer).
        let offer = self.apply_custom_sdp_attr_policy_to_offer(offer);
        Ok(Some(offer.into_bytes()))
    }

    pub(crate) async fn prepare_caller_answer_from_callee_sdp(
        &mut self,
        callee_sdp: Option<String>,
        force_regenerate: bool,
        callee_sdp_type: rustrtc::SdpType,
    ) -> Result<Option<String>> {
        // Apply the callee answer and prepare the caller SDP without committing it.
        if let Some(callee_sdp_value) = callee_sdp.as_ref() {
            let has_callee_leg = self.media_leg(&LegId::from("callee")).is_some();

            let has_bridge =
                self.media_profile.path == MediaPathMode::Anchored || self.media.bridge.is_some();
            tracing::debug!(
                session_id = %self.id,
                has_bridge,
                has_callee_leg,
                "prepare_caller_answer_from_callee_sdp: checking MediaBridge path"
            );

            if has_bridge && has_callee_leg {
                let caller = self
                    .media_leg(&LegId::from("caller"))
                    .ok_or_else(|| anyhow!("Missing caller media peer"))?;
                let callee = self
                    .media_leg(&LegId::from("callee"))
                    .ok_or_else(|| anyhow!("Missing callee media peer"))?;
                // Once the callee answers, normalize caller audio to the
                // selected audio codec and answer caller video with only the
                // video capabilities accepted by the callee.
                let caller_pending = caller.pc().signaling_state() == rustrtc::SignalingState::HaveRemoteOffer;
                let caller_answer = if !caller_pending {
                    caller.negotiated_local_sdp().map(|sdp| sdp.to_sdp_string())
                } else {
                    match (
                        self.media.answer.as_deref(),
                        self.media.caller_offer.as_deref(),
                    ) {
                        (Some(answer), Some(caller_offer)) => {
                            let answer = self.rewrite_answer_to_selected_audio_codecs(
                                answer,
                                caller_offer,
                                Some(callee_sdp_value),
                                None,
                                "MediaBridge caller answer",
                            );
                            let caller_video_caps = self.video_caps_from_sdp(caller_offer);
                            let callee_offer = callee.pc().local_description();
                            let accepted_video_caps = MediaNegotiator::accepted_video_capabilities(
                                &caller_video_caps,
                                callee_sdp_value,
                                callee_offer.as_ref(),
                            );
                            let answer = MediaNegotiator::rewrite_video_capabilities(
                                rustrtc::SdpType::Answer,
                                &answer,
                                &accepted_video_caps,
                            )
                            .map_err(|error| {
                                anyhow!("failed to build MediaBridge caller video answer: {error}")
                            })?;
                            Some(answer)
                        }
                        _ => self.media.answer.clone(),
                    }
                };
                // Custom-SDP-attribute gate: the anchored caller answer is
                // rebuilt locally, so the callee's custom attributes must be
                // copied in (pass-through, the default) or stripped when a
                // trunk opted out.
                let caller_answer = if caller_pending {
                    self.apply_custom_sdp_attr_policy_to_answer(caller_answer, Some(callee_sdp_value))
                } else {
                    caller_answer
                };
                callee
                    .apply_remote_sdp(callee_sdp_value, callee_sdp_type)
                    .await
                    .map_err(DownstreamMediaError)?;

                self.media.answer = caller_answer.clone();

                self.media.callee_answer_sdp = Some(callee_sdp_value.clone());
                return Ok(caller_answer);
            }
        }

        let Some(callee_sdp_value) = callee_sdp else {
            if callee_sdp_type == rustrtc::SdpType::Answer && self.media.early_media_sent {
                debug!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    "Final 200 OK has no SDP; promoting the callee early-media description to Answer"
                );

                let callee_pc = self.media_leg(&LegId::from("callee"))
                    .map(|peer| peer.pc().clone());

                if let Some(callee_pc) = callee_pc
                    && let Some(mut answer) = callee_pc.remote_description()
                    && answer.sdp_type == rustrtc::SdpType::Pranswer
                {
                    answer.sdp_type = rustrtc::SdpType::Answer;
                    if let Err(error) = callee_pc.set_remote_description(answer).await {
                        warn!(session_id = %self.id,
                            session_id = %self.context.session_id,
                            error = %error,
                            "Failed to promote callee remote pranswer"
                        );
                    }
                }
            }

            return Ok(if self.media.early_media_sent {
                self.media.answer.clone()
            } else {
                None
            });
        };

        let sdp_changed =
            self.media.callee_answer_sdp.as_deref() != Some(callee_sdp_value.as_str());

        if self
            .caller_dialog
            .as_ref()
            .is_some_and(|d| d.state().is_confirmed())
            && self.media.answer.is_some()
            && !sdp_changed
            && !force_regenerate
        {
            return Ok(self.media.answer.clone());
        }

        if self.media.callee_answer_sdp.is_some() && sdp_changed {
            debug!(session_id = %self.id,
                session_id = %self.context.session_id,
                "Callee SDP changed after early media; updating the existing media transport"
            );
        }

        let caller_answer = if self.media_profile.path == MediaPathMode::Anchored {
            if let Some(peer) = self.media_leg(&LegId::from("callee")) {
                peer.apply_remote_sdp(&callee_sdp_value, callee_sdp_type)
                    .await
                    .map_err(DownstreamMediaError)?;
            }
            self.ensure_caller_leg().await?;
            // Mode B (DEC-6): the answer's image m-line is rewritten to the
            // CALLER relay socket before it goes back to the fax machine.
            if self.image_relay_enabled() {
                let relay = crate::proxy::proxy_call::sip_session::t38_relay::T38Relay::acquire(
                    &mut self.media.t38_relay,
                    self.cancel_token.child_token(),
                    self.context.dialplan.media.bind_ip.as_deref(),
                )
                .await;

            }
            self.media.answer.clone()
        } else {
            // Pass-through answer: it already carries the callee's custom
            // attributes; the gate only strips them when a trunk opted out.
            // Mode B (DEC-6): rewrite the image m-line to the CALLER relay
            // socket so the fax machine's UDPTL datagrams land on the pump.
            let caller_answer =
                self.apply_custom_sdp_attr_policy_to_answer(Some(callee_sdp_value.clone()), None);
            if self.image_relay_enabled() {
                let relay = crate::proxy::proxy_call::sip_session::t38_relay::T38Relay::acquire(
                    &mut self.media.t38_relay,
                    self.cancel_token.child_token(),
                    self.context.dialplan.media.bind_ip.as_deref(),
                )
                .await;
                match relay {
                    Ok(relay) => {
                        let caller_answer = caller_answer
                            .and_then(|sdp| {
                                let ip = sdp
                                    .lines()
                                    .find(|line| line.starts_with("c=IN IP4 "))
                                    .and_then(|line| {
                                        line.split("IN IP4 ").nth(1).map(str::to_string)
                                    })
                                    .unwrap_or_else(|| "0.0.0.0".to_string());
                                crate::media::negotiate::MediaNegotiator::rewrite_image_relay(
                                    &sdp,
                                    &ip,
                                    relay.caller_port(),
                                )
                                .or(Some(sdp))
                            });
                        return Ok(caller_answer);
                    }
                    Err(error) => {
                        warn!(session_id = %self.id, %error, "t38 relay bind failed; answer verbatim");
                        return Ok(caller_answer);
                    }
                }
            }
            caller_answer.clone()
        };

        self.media.callee_answer_sdp = Some(callee_sdp_value);
        self.media.answer = caller_answer.clone();

        Ok(caller_answer)
    }

    /// Activate the callee route after committing the caller response SDP.
    pub(crate) async fn activate_callee_media(&mut self, is_early_media: bool) -> Result<()> {
        let (Some(caller), Some(callee)) = (
            self.media_leg(&LegId::from("caller")),
            self.media_leg(&LegId::from("callee")),
        ) else {
            return Ok(());
        };
        let rtp_timeout = self.rtp_timeout_config();
        if self.media.bridge.is_none() {
            self.media.bridge = Some(MediaBridge::new_with_quality_stats(
                self.id.to_string(),
                self.context.dialplan.media.quality_stats.clone(),
            ));
        }
        self.bridge_mut()
            .unwrap()
            .select_pair(caller, callee)
            .await?;
        // Direct dialing owns this selection; later media resume restores it.
        self.bridge = BridgeConfig::bridge(LegId::from("caller"), LegId::from("callee"));
        let cmd_tx = self.cmd_tx.clone();
        let session_id = self.context.session_id.clone();
        // One-shot: only the first answer path (app answer or callee
        // answer) arms the relay-arm-failure monitor — a second
        // spawn would double the warn and the fallback command.
        let arm_relay_monitor = !self.meta.relay_arm_monitor_spawned;
        if arm_relay_monitor {
            self.meta.relay_arm_monitor_spawned = true;
        }
        // Same one-shot rule for the media-health monitor: the answer
        // path can run more than once per session, and a second
        // watcher on the same bridge would duplicate every periodic
        // media_health trace and every proxy.media_stalled error.
        let arm_health_monitor = !self.meta.media_health_monitor_spawned;
        if arm_health_monitor {
            self.meta.media_health_monitor_spawned = true;
        }
        let stall_detect_secs = self.context.dialplan.media.stall_detect_secs;
        let trace_interval_secs = self.context.dialplan.media.media_trace_interval_secs;
        let mb = self.bridge_mut().ok_or_else(|| anyhow!("No MediaBridge"))?;
        mb.accept(LegSide::B).await;
        mb.accept(LegSide::A).await;
        if !is_early_media {
            Self::arm_bridged_rtp_timeouts(mb, rtp_timeout, cmd_tx.clone(), &session_id);
        }
        if arm_health_monitor {
            mb.spawn_health_monitor(
                stall_detect_secs,
                trace_interval_secs,
                Self::forward_media_health_event(cmd_tx.clone(), session_id.clone()),
            );
        }
        if arm_relay_monitor {
            mb.spawn_relay_arm_monitor(Self::forward_relay_arm_failure(
                cmd_tx,
                session_id.clone(),
            ));
        }

        // A real callee answered — any in-progress transfer is over.
        self.meta.transfer_in_progress = false;
        self.sync_rtp_timeout_pause();

        Ok(())
    }

    /// Classify a peer's media transport from its SDP:
    /// - `WebRtc` when it carries ICE + DTLS (`a=ice-ufrag` + `a=fingerprint`),
    /// - `Srtp` for SDES-SRTP (`RTP/SAVP` profile or an `a=crypto` line) without DTLS,
    /// - `Rtp` otherwise (plain `RTP/AVP`).
    pub(crate) fn sdp_transport_mode(sdp: &str) -> crate::media::TransportMode {
        if sdp.contains("a=ice-ufrag") && sdp.contains("a=fingerprint") {
            crate::media::TransportMode::WebRtc
        } else if sdp.contains("RTP/SAVP") || sdp.contains("a=crypto") {
            crate::media::TransportMode::Srtp
        } else {
            crate::media::TransportMode::Rtp
        }
    }

    pub(crate) fn resolve_effective_codecs(&self) -> Vec<CodecType> {
        if !self.context.dialplan.allow_codecs.is_empty() {
            return self.context.dialplan.allow_codecs.clone();
        }

        if let Some(codecs) = self.match_destination_trunk_codecs() {
            return codecs;
        }

        if let Some(ref codecs) = self.server.proxy_config.load().audio_codecs {
            let parsed = parse_allowed_codecs(codecs);
            if !parsed.is_empty() {
                return parsed;
            }
        }

        vec![]
    }

    /// Try to find codecs by matching the callee URI host:port against trunk destinations.
    /// This covers both regular file-based trunks and DB-based (wholesale) trunks.
    pub(crate) fn match_destination_trunk_codecs(&self) -> Option<Vec<CodecType>> {
        let callee_uri = &self.context.dialplan.original.uri;
        let callee_host: String = callee_uri.host().to_string().to_lowercase();
        let callee_port: u16 = callee_uri.host_with_port.port.map(|p| p.0).unwrap_or(5060);

        let trunks = self.server.data_context.trunks_snapshot();
        for (_name, trunk) in trunks.iter() {
            if trunk.codec.is_empty() {
                continue;
            }
            if let Some((trunk_host, trunk_port)) = trunk_dest_host_port(&trunk.dest) {
                if trunk_host.to_lowercase() == callee_host && trunk_port == callee_port {
                    let parsed = parse_allowed_codecs(&trunk.codec);
                    if !parsed.is_empty() {
                        return Some(parsed);
                    }
                }
            }
        }
        None
    }

    pub(crate) async fn ensure_caller_answer_sdp(&mut self) -> Option<String> {
        if let Some(answer) = self.media.answer.clone() {
            return Some(answer);
        }
        if self.bypasses_local_media() {
            if let Some(answer) = self.media.callee_answer_sdp.clone() {
                self.media.answer = Some(answer.clone());
                return Some(answer);
            }
        }
        if let Err(error) = self.ensure_caller_leg().await {
            warn!(session_id = %self.id, %error, "Failed to prepare caller media");
            return None;
        }
        self.media.answer.clone()
    }

    /// Generate hold (sendonly) / unhold (sendrecv) SDP for a side, reusing
    /// that side's last negotiated SDP (answer, else offer).
    pub(crate) fn generate_sdp_for_side(&self, side: &LegId, sendonly: bool) -> Result<String> {
        let direction = if sendonly { "sendonly" } else { "sendrecv" };
        self.sdp_for_side_with_direction(side, direction)
    }

    /// The side's last negotiated SDP (answer, else offer) rewritten to
    /// `direction`. Used when a relayed re-INVITE offer's transport style
    /// (RTP vs WebRTC) doesn't match what the target leg originally
    /// negotiated — the leg's own SDP is the only style it can process.
    pub(crate) fn sdp_for_side_with_direction(
        &self,
        side: &LegId,
        direction: &str,
    ) -> Result<String> {
        if let Some(peer) = self.media_leg(side)
            && let Some(local) = peer.negotiated_local_sdp()
        {
            return Ok(self.pin_sdp_to_negotiated_codec(
                side,
                rustrtc::modify_sdp_direction(&local.to_sdp_string(), direction),
            ));
        }
        // Signaling-only calls use the descriptions kept on their SIP dialog.
        let base_sdp = match side.as_str() {
            "caller" => self.media.answer.as_deref().or(self.media.caller_offer.as_deref()),
            "callee" => self.media.callee_answer_sdp.as_deref().or(self.media.callee_offer.as_deref()),
            _ => None,
        }
        .ok_or_else(|| anyhow!("No SDP available for {} hold/unhold", side.0))?;
        Ok(self.pin_sdp_to_negotiated_codec(
            side,
            rustrtc::modify_sdp_direction(base_sdp, direction),
        ))
    }

    /// Pin an outgoing hold/unhold offer to the codec the leg already
    /// negotiated.
    ///
    /// A hold/resume re-INVITE is a direction change, not a renegotiation:
    /// re-offering the full codec list lets the peer answer with a different
    /// codec, while the anchored media path (conference-room bridge encoder,
    /// transcoder profile) keeps the codec it armed at join/bridge time. The
    /// leg's egress sender then stamps the NEW payload type on the OLD
    /// codec's bytes and the peer decodes a foreign payload as its new codec
    /// — audible broadband noise right after hold/resume (production
    /// 2026-11-14, transfer-room cross-platform calls over TURN).
    ///
    /// RFC 3264 §8 permits re-offering a subset of the negotiated codecs, so
    /// pinning is protocol-clean. Falls back to the untouched SDP when the
    /// leg has no live profile or the rewrite fails.
    fn pin_sdp_to_negotiated_codec(&self, side: &LegId, sdp: String) -> String {
        let codec = self
            .legs
            .media_leg(side)
            .and_then(|leg| leg.negotiated())
            .and_then(|profile| profile.audio)
            .map(|audio| audio.codec);
        let pinned = pin_sdp_codec(sdp, codec);
        if let Some(codec) = codec {
            debug!(
                session_id = %self.id,
                %side,
                ?codec,
                "Hold/unhold offer pinned to the already-negotiated codec"
            );
        }
        pinned
    }

    /// Keep only the explicitly requested pair.
    /// Additional legs wait for explicit selection; only mixer APIs create a
    /// conference.
    pub(super) async fn update_media_path(&mut self) {
        if self.conference_bridge.conf_id.is_some() {
            return;
        }
        let requested = self.bridge.legs.clone();
        let requested_summary: Vec<String> = requested
            .iter()
            .map(|id| {
                format!(
                    "{}({})",
                    id,
                    self.legs
                        .get(id)
                        .map(|leg| leg.state.to_string())
                        .unwrap_or_else(|| "MISSING".to_string())
                )
            })
            .collect();
        if requested.len() == 2
            && requested.iter().all(|id| {
                self.legs
                    .get(id)
                    .is_some_and(|leg| !matches!(leg.state, LegState::Ending | LegState::Ended))
            })
        {
            // Hold changes audio output, not the selected conversation partner.
            // A playback completion or unmute while held must neither reconnect
            // media nor discard the pair needed by the subsequent unhold.
            if requested.iter().any(|id| {
                self.legs
                    .get(id)
                    .is_some_and(|leg| leg.state == LegState::Hold)
            }) {
                debug!(
                    session_id = %self.id,
                    requested = ?requested_summary,
                    "update_media_path: pair contains a held leg — skipping re-bridge"
                );
                return;
            }
            self.setup_bridge(requested[0].clone(), requested[1].clone())
                .await;
            return;
        }
        // Diagnosability (hold_unhold flake forensics 2026-12): a requested
        // pair referencing legs that are no longer in the registry (e.g. a
        // parallel-fork winner whose media peer kept its `fork-N` id while
        // the logical leg was renamed `callee`) previously fell through here
        // SILENTLY, leaving a held leg on hold music forever.
        debug!(
            session_id = %self.id,
            requested = ?requested_summary,
            bridge_active = self.bridge.active,
            "update_media_path: requested pair not bridgeable — no route change"
        );
        if self.bridge.active {
            self.clear_bridge().await;
        }
    }
}

/// Restrict an outgoing SDP's audio codec list to `codec` (keeping the
/// telephone-event PT), so a hold/unhold re-INVITE cannot re-open codec
/// negotiation.
///
/// RFC 3264 §8 allows re-offering a subset of the already-negotiated codecs.
/// Holding/resuming must not silently switch codecs: the anchored media path
/// (conference-room bridge encoder, transcoder profile, recorder) keeps the
/// codec armed when the leg joined/bridged, while the leg's egress sender
/// stamps the freshly negotiated payload type on those bytes — the peer then
/// decodes a foreign payload as its new codec (audible broadband noise after
/// hold/resume; production 2026-11-14 transfer-room calls over TURN).
///
/// Returns the SDP untouched when there is nothing to pin or the rewrite is
/// not applicable.
pub(super) fn pin_sdp_codec(sdp: String, codec: Option<audio_codec::CodecType>) -> String {
    use crate::media::negotiate::MediaNegotiator;

    let Some(codec) = codec else {
        return sdp;
    };
    let codecs = MediaNegotiator::build_codec_list_from_offer(&sdp, &[codec]);
    MediaNegotiator::rewrite_sdp_codec_list(&sdp, &codecs).unwrap_or(sdp)
}

/// Keep existing target-leg payload types bound to their formats on re-INVITE.
fn allocate_target_video_payload_types(
    offered_caps: &[rustrtc::VideoCapability],
    occupied_audio_pts: impl IntoIterator<Item = u8>,
    existing_video: &[crate::media::negotiate::NegotiatedVideoCodec],
) -> Result<Vec<rustrtc::VideoCapability>> {
    let mut claimed: std::collections::HashSet<u8> = occupied_audio_pts.into_iter().collect();
    let mut reserved = claimed.clone();
    for existing in existing_video {
        reserved.insert(existing.payload_type);
        reserved.extend(existing.rtx_payload_type);
    }

    // Claim all reusable primary PTs before handling new formats or RTX.
    let reused: Vec<_> = offered_caps
        .iter()
        .map(|cap| {
            existing_video.iter().find(|existing| {
                existing.matches_relay_capability(cap) && claimed.insert(existing.payload_type)
            })
        })
        .collect();

    let mut allocate = |preferred| {
        if reserved.insert(preferred) {
            return Ok(preferred);
        }
        (96..=127)
            .find(|pt| reserved.insert(*pt))
            .ok_or(MediaNegotiationError::NoFreeVideoPayloadType)
    };

    let mut target_caps = offered_caps.to_vec();
    for (cap, existing) in target_caps.iter_mut().zip(&reused) {
        cap.payload_type = match existing {
            Some(existing) => existing.payload_type,
            None => allocate(cap.payload_type)?,
        };
    }
    for (cap, existing) in target_caps.iter_mut().zip(reused) {
        if let Some(preferred) = cap.rtx_payload_type {
            let reusable_rtx = existing
                .and_then(|codec| codec.rtx_payload_type)
                .filter(|pt| claimed.insert(*pt));
            cap.rtx_payload_type = Some(match reusable_rtx {
                Some(pt) => pt,
                None => allocate(preferred)?,
            });
        }
    }
    Ok(target_caps)
}

#[cfg(test)]
mod video_pt_allocation_tests {
    use super::*;
    use crate::media::negotiate::NegotiatedVideoCodec;

    #[test]
    fn existing_compatible_pt_is_reserved_independent_of_offer_order() {
        let existing = vec![
            NegotiatedVideoCodec {
                name: "VP8".into(),
                payload_type: 96,
                clock_rate: 90_000,
                fmtp: None,
                rtcp_fbs: Vec::new(),
                rtx_payload_type: Some(97),
            },
            NegotiatedVideoCodec {
                name: "H264".into(),
                payload_type: 102,
                clock_rate: 90_000,
                fmtp: Some("packetization-mode=1;profile-level-id=42001f".into()),
                rtcp_fbs: Vec::new(),
                rtx_payload_type: Some(103),
            },
            NegotiatedVideoCodec {
                name: "H264".into(),
                payload_type: 104,
                clock_rate: 90_000,
                fmtp: Some("packetization-mode=0;profile-level-id=42001f".into()),
                rtcp_fbs: Vec::new(),
                rtx_payload_type: Some(107),
            },
        ];
        // Offer puts an incompatible codec (VP9) requesting PT 104 BEFORE
        // H264 mode=0 (requesting PT 102). H264 mode=0 must still keep PT 104
        // while VP9 gets a fresh unused PT (not 96, 97, 102, 103, 104, 107).
        let offered = vec![
            rustrtc::VideoCapability {
                payload_type: 104,
                codec_name: "VP9".into(),
                clock_rate: 90_000,
                fmtp: None,
                rtcp_fbs: Vec::new(),
                rtx_payload_type: None,
            },
            rustrtc::VideoCapability {
                payload_type: 102,
                codec_name: "H264".into(),
                clock_rate: 90_000,
                fmtp: Some("profile-level-id=42801F".into()),
                rtcp_fbs: Vec::new(),
                rtx_payload_type: Some(105),
            },
        ];

        let allocated =
            allocate_target_video_payload_types(&offered, [111, 126], &existing).unwrap();
        assert_eq!(allocated[0].codec_name, "VP9");
        assert_eq!(allocated[1].codec_name, "H264");
        assert_eq!(allocated[1].payload_type, 104);
        assert_eq!(allocated[1].rtx_payload_type, Some(107));
        let mut without_previous_rtx = existing.clone();
        without_previous_rtx[2].rtx_payload_type = None;
        let allocated_without_previous_rtx =
            allocate_target_video_payload_types(&offered, [111, 126], &without_previous_rtx).unwrap();
        assert_eq!(allocated_without_previous_rtx[1].payload_type, 104);
        assert_eq!(allocated_without_previous_rtx[1].rtx_payload_type, Some(105));
        assert!(
            ![96, 97, 102, 103, 104, 107, 111, 126].contains(&allocated[0].payload_type),
            "incompatible codec must not steal existing PTs, got {}",
            allocated[0].payload_type
        );
    }
}
