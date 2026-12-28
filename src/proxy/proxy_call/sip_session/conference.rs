use super::SipSession;
use super::session::ConferenceAttachment;
use crate::call::domain::LegId;
use anyhow::{Result, anyhow};
use tracing::{debug, info, warn};

/// Depth of the leg egress inject channel for conference participants. The
/// egress task drains to live each tick (plays the newest frame, sheds older
/// ones), so a deep queue would only turn a scheduling stall into sustained
/// downlink lag. Bounded to 60ms — see rustpbx-media conference_mixer
/// MIXED_OUT_FRAMES and egress Inject drain-to-live.
const INJECT_CHANNEL_FRAMES: usize = 3;

impl SipSession {
    /// Join all active legs into the given conference room.
    /// Creates the room if it does not already exist.
    pub(super) async fn join_conference_mixer(&mut self, conf_id_str: &str) {
        let conf_id = crate::call::runtime::ConferenceId::from(conf_id_str);

        if self
            .server
            .conference_server
            .get_conference(&conf_id)
            .await
            .is_none()
        {
            if let Err(e) = self
                .server
                .conference_server
                .create_conference(conf_id.clone(), None)
                .await
            {
                warn!(session_id = %self.id, error = %e, "Failed to create conference");
                return;
            }
            info!(session_id = %self.id, conf_id = %conf_id_str, "Conference created");
        }

        let mut active_legs: Vec<LegId> = self
            .legs
            .iter()
            .filter(|(_, leg)| leg.is_active())
            .map(|(id, _)| id.clone())
            .collect();

        // Room dial-in (app=conference): join_conference_mixer runs right
        // after the app's ctrl.answer() is INITIATED — the caller leg is
        // typically still negotiating (not yet Connected), so the is_active()
        // filter alone yields an empty list and the participant never joins.
        // The caller leg IS the participant for dial-in: always include it.
        {
            let caller_leg = LegId::from("caller");
            if self.legs.get(&caller_leg).is_some() && !active_legs.contains(&caller_leg) {
                active_legs.insert(0, caller_leg);
            }
        }

        for leg_id in active_legs {
            let join_leg = self.participant_leg(&leg_id);
            let joined = self
                .handle_join_mixer_leg(conf_id_str.to_string(), leg_id.clone())
                .await;
            match joined {
                Ok(()) => {
                    info!(session_id = %self.id, %join_leg, conf_id = %conf_id_str, "Leg joined conference");
                    self.emit_typed_rwi_event(&crate::rwi::ConferenceJoined {
                        conf_id: conf_id_str.to_string(),
                        call_id: self.context.session_id.to_string(),
                        leg_id: join_leg.0.clone(),
                        leg_role: self.leg_role_of(leg_id.as_str()),
                    });
                }
                Err(e) => {
                    warn!(session_id = %self.id, %leg_id, "Failed to start conference media bridge: {}", e);
                }
            }
        }
    }

    pub(super) async fn start_conference_media_bridge(
        &mut self,
        conf_id: &str,
        leg_id: &LegId,
    ) -> Result<crate::call::runtime::ConferenceBridgeHandle> {
        let prefix = format!("{}-", self.id);
        let local_leg = LegId::from(
            leg_id
                .as_str()
                .strip_prefix(&prefix)
                .unwrap_or(leg_id.as_str()),
        );
        if let Some(peer) = self.media_leg(&local_leg) {
            let audio = crate::media::app_ingress::LegPcmStream::attach(
                peer.pc(), peer.negotiated().ok_or_else(|| anyhow!("Leg is not negotiated"))?,
                local_leg.clone(), self.cancel_token.child_token(),
            )?;
            let (tx, rx) = tokio::sync::mpsc::channel(INJECT_CHANNEL_FRAMES);
            peer.set_egress_source(crate::media::egress::EgressSource::Inject {
                rx: parking_lot::Mutex::new(rx),
            }).await?;
            let bridge = crate::call::runtime::ConferenceMediaBridge::new(
                self.server.conference_server.manager_raw().clone(),
            );
            // Hold gate: the room leg's hold music flows through the
            // bridge's forward loop (the mixer feed is substituted in place),
            // so a held room leg never depends on leg-level hold sources or
            // on the room staying alive.
            let hold_gate = match self.resolve_hold_music(&[]) {
                Some(crate::call::domain::MediaSource::File { path })
                | Some(crate::call::domain::MediaSource::Url { url: path }) => {
                    let resolved = if path.starts_with("http://") || path.starts_with("https://") {
                        path.clone()
                    } else {
                        Self::resolve_audio_file_path(&path)
                    };
                    // The forward loop paces hold music at the ENCODER's PCM
                    // rate (G.722: 16 kHz, RTP clock is 8 kHz), so the WAV
                    // must be pre-resampled to that rate — not the clock rate,
                    // which played G.722 hold music at double pitch.
                    crate::call::runtime::hold_gate_from_wav(
                        &resolved,
                        self.leg_negotiated_codec(leg_id).samplerate(),
                    )
                }
                _ => None,
            };
            return bridge.start_bridge_full_duplex(
                conf_id, leg_id, tx, Box::new(MediaBridgeLegAudioReceiver::new(audio)),
                self.leg_negotiated_codec(leg_id),
                hold_gate,
            ).await;
        }
        Err(anyhow!("Missing media endpoint for {}", local_leg))
    }

    pub(super) fn leg_negotiated_codec(&self, leg_id: &LegId) -> audio_codec::CodecType {
        use crate::media::negotiate::MediaNegotiator;

        let prefix = format!("{}-", self.id);
        let local_leg = LegId::from(
            leg_id
                .as_str()
                .strip_prefix(&prefix)
                .unwrap_or(leg_id.as_str()),
        );
        let leg_id = &local_leg;
        // Prefer the leg's LIVE negotiated profile: that is the codec the
        // RTP path actually decodes/encodes with (and whose payload type the
        // leg's egress sender stamps). The stored SDP answer can list a
        // different codec order — building the room encoder from it made the
        // bridge emit one codec's bytes under another codec's payload type
        // after a re-negotiation (audible wideband noise, production
        // 2026-11-14: transfer-room hold/resume).
        if let Some(codec) = self
            .legs
            .media_leg(leg_id)
            .and_then(|leg| leg.negotiated())
            .and_then(|profile| profile.audio)
            .map(|audio| audio.codec)
        {
            debug!(session_id = %self.id,
                leg_id = %leg_id,
                codec = ?codec,
                "Resolved per-leg codec from the live media profile"
            );
            return codec;
        }
        let sdp = self.legs.get_answer(leg_id).or_else(|| {
            if leg_id.as_str() == "caller" {
                self.media.answer.as_deref()
            } else if leg_id.as_str() == "callee" {
                self.media.callee_answer_sdp.as_deref()
            } else {
                None
            }
        });

        match sdp.and_then(|s| MediaNegotiator::extract_leg_profile(s).audio) {
            Some(audio) => {
                info!(session_id = %self.id,
                    leg_id = %leg_id,
                    codec = ?audio.codec,
                    "Resolved per-leg codec from SDP"
                );
                audio.codec
            }
            None => {
                debug!(session_id = %self.id,
                    leg_id = %leg_id,
                    "No negotiated codec found, defaulting to PCMU"
                );
                audio_codec::CodecType::PCMU
            }
        }
    }

    pub(super) async fn handle_join_mixer(
        &mut self,
        mixer_id: String,
        muted: bool,
        hide_from: Option<Vec<LegId>>,
    ) -> Result<()> {
        info!(session_id = %self.id, %mixer_id, muted, "Joining mixer/conference");

        let conf_id_obj = crate::call::runtime::ConferenceId::from(mixer_id.as_str());

        if self
            .server
            .conference_server
            .get_conference(&conf_id_obj)
            .await
            .is_none()
        {
            return Err(anyhow!("Conference {} not found", mixer_id));
        }

        // Prefer `"callee"` when present with a live media endpoint (2-leg bridged
        // session), otherwise fall back to `"caller"` (single-leg inbound `app=rwi`
        // or RWI `call.originate` supervisor session).
        let local_leg = if self.media_leg(&LegId::from("callee")).is_some() {
            LegId::from("callee")
        } else {
            LegId::from("caller")
        };
        let participant_leg = self.participant_leg(&local_leg);
        self.try_start_and_store_bridge(
            &mixer_id,
            &participant_leg,
            "supervisor conference media bridge",
        )
        .await?;
        // Apply the uplink state unconditionally: `muted: false` must also
        // lift a prior listen mute (listen → barge upgrade reuses the room).
        let manager = self.server.conference_server.manager_raw();
        if muted {
            manager
                .mute_participant(&conf_id_obj, &participant_leg)
                .await?;
        } else {
            manager
                .unmute_participant(&conf_id_obj, &participant_leg)
                .await?;
        }
        // Whisper isolation vs. fully-audible join: `hide_from` blocks this
        // participant's uplink toward the listed legs; `None` restores the
        // default all-audible mix (barge clearing a prior whisper).
        match hide_from {
            Some(listeners) => {
                for listener in listeners {
                    manager
                        .set_route_gain(&conf_id_obj, &participant_leg, &listener, 0.0)
                        .await?;
                }
            }
            None => {
                manager
                    .clear_route_gains_from(&conf_id_obj, &participant_leg)
                    .await?;
            }
        }
        Ok(())
    }

    /// Join a specific leg of this session into a conference mixer.
    ///
    /// Mirrors `handle_join_mixer` but bridges a chosen leg (caller/callee)
    /// instead of the hard-coded `{session}-callee`. Used by the consult-
    /// transfer merge flow (`ConsultTransferManager::merge_to_conference`)
    /// to put session_a's customer leg (A) and session_b's expert leg (C)
    /// into the same mixer so they continue talking after B exits.
    ///
    /// `start_bridge_full_duplex` registers the participant exactly once
    /// with the composite leg id `{session}-{leg}` returned by
    /// `participant_leg()`, so the caller must NOT pre-register via
    /// `add_participant` (would create orphan/duplicate entries).
    pub(super) async fn handle_join_mixer_leg(
        &mut self,
        mixer_id: String,
        leg_id: LegId,
    ) -> Result<()> {
        info!(session_id = %self.id, %mixer_id, %leg_id, "Joining mixer/conference (specific leg)");

        let conf_id_obj = crate::call::runtime::ConferenceId::from(mixer_id.as_str());
        let room = self.server.conference_server.get_conference(&conf_id_obj).await
            .ok_or_else(|| anyhow!("Conference {} not found", mixer_id))?;

        if room.focus_uri.is_some() && self.conference.as_ref().is_some_and(|conference|
            conference.leg_id != leg_id || conference.conference_id != room.id)
        {
            return Err(anyhow!("Session already has a conference participant"));
        }
        self.require_leg(&leg_id)?;
        self.try_start_and_store_bridge(&mixer_id, &leg_id, "consult-transfer 3-way merge")
            .await?;
        // Facts about the room before this leg registers in it: a focus
        // makes it a conference outright, and the participant count is the
        // other parties (an empty room means this session creates the
        // conference's population).
        let room_has_focus = room.focus_uri.is_some();
        let other_participants = room.participant_count();
        let room_id = room.id.clone();
        if room.focus_uri.is_some() {
            let commands = self.cmd_tx.clone().ok_or_else(|| anyhow!("Session command queue is closed"))?;
            self.server.conference_server.manager_raw().bind_participant_session(
                &room.id, &self.participant_leg(&leg_id), commands,
            )?;
            self.conference = Some(ConferenceAttachment {
                leg_id: leg_id.clone(), conference_id: room.id,
                pre_transfer_state: None,
            });
        }
        // Recording: joining a conference — a room with a focus, or a mixer
        // that holds three parties once this leg is in — applies the
        // `three_way` scope rule to this session's own recording. The session
        // whose recording stands for the conference is the first to join that
        // has a recording of its own; it need not be the one that created the
        // room (a dial-in session bypasses the recording policy and has none).
        if room_has_focus || other_participants + 1 >= 3 {
            let owns_recording = self.context.dialplan.recording.enabled
                && self
                    .server
                    .conference_server
                    .manager_raw()
                    .claim_recording_session(&room_id, &self.id.0);
            self.conference_recording_owner = owns_recording;
            self.apply_conference_recording_scope(owns_recording).await;
        }
        if self
            .legs
            .get(&leg_id)
            .is_some_and(|leg| leg.state == crate::call::domain::LegState::Hold)
        {
            self.handle_unhold(leg_id).await?;
        }
        Ok(())
    }

    /// Detach media only; the SIP dialog remains owned by this session.
    /// `hangup_reason` (attended transfer) rides onto the surviving leg when
    /// this departure tears the room down.
    pub(super) async fn leave_conference_leg(
        &mut self,
        leg: &LegId,
        hangup_reason: Option<crate::callrecord::CallRecordHangupReason>,
    ) -> Result<()> {
        if self.conference.as_ref().is_some_and(|conference| &conference.leg_id == leg) {
            self.conference = None;
        }
        drop(self.legs.remove_conference_bridge_handle(leg));
        if let Some(room) = self.server.conference_server.get_conference_id_for_leg(&self.participant_leg(leg)).await {
            self.server
                .conference_server
                .manager_raw()
                .remove_participant_with_hangup(&room, &self.participant_leg(leg), hangup_reason)
                .await?;
        }
        if self.conference.is_none() {
            self.conference_bridge.conf_id = None;
            // Fully out of the room: a broadcast (e.g. a looping prompt)
            // would otherwise keep feeding audio to the remaining members.
            self.stop_conference_broadcast();
        }
        Ok(())
    }

    /// A member leaving never disconnects the other conference participants.
    pub(super) async fn detach_ended_conference_leg(
        &mut self,
        leg: &LegId,
        hangup_reason: Option<crate::callrecord::CallRecordHangupReason>,
    ) -> bool {
        if self.conference.as_ref().is_some_and(|conference| &conference.leg_id == leg) {
            // Latch the participant's agent before the detach removes the
            // leg: the terminal callback must still name the serving agent.
            self.remember_ended_conference_agent();
            if let Err(error) = self.leave_conference_leg(leg, hangup_reason).await {
                warn!(session_id = %self.id, %leg, %error, "Failed to detach conference participant");
            }
            if self.conference.is_none() { self.cancel_token.cancel(); }
        }
        self.conference.is_some()
    }

    pub(super) async fn handle_leave_mixer(&mut self) -> Result<()> {
        info!(session_id = %self.id, "Leaving mixer/conference");
        self.conference = None;

        // The takeover flag deliberately suppressed the B-leg-disconnect
        // cascade while the customer was parked in the takeover conference.
        // Leaving the mixer ends that state: if the flag stayed set it would
        // permanently disable the cascade and strand the caller on a dead
        // call, so it must expire here.
        if self.meta.supervisor_takeover_active {
            self.meta.supervisor_takeover_active = false;
            info!(session_id = %self.id, "Left takeover mixer; disconnect cascade re-enabled");
        }

        if let Some(conf_id) = self.conference_bridge.conf_id.take() {
            let conf_id = crate::call::runtime::ConferenceId::from(conf_id.as_str());
            for leg in self.legs.keys() {
                let _ = self
                    .server
                    .conference_server
                    .remove_participant(&conf_id, &self.participant_leg(leg))
                    .await;
            }
        }
        self.legs.stop_all_conference_bridge_handles();
        // The session-level handle is still used by the separate direct
        // cross-session bridge path; conference participants live on legs.
        self.conference_bridge.stop_bridge();
        self.stop_conference_broadcast();
        Ok(())
    }

    // ── Conference broadcast playback (media_play into the room) ─────────

    /// Route a media play into the session's conference room as a **broadcast
    /// input**: a mixer-level pseudo participant every room member hears,
    /// including legs merged in from other sessions (consult-transfer 3-way).
    ///
    /// Why not a direct leg play: a room member's egress is owned by the room
    /// (`EgressSource::Inject` fed from the mixer's output for that leg).
    /// `play_media` would switch the egress to the play source — the mixer's
    /// output would pile up with nobody reading it ("drain path stalled"
    /// backlog drops) and the audio would never reach the room's other
    /// members at all (observed 2026-12: merged-call C heard digital silence
    /// while a 620 Hz prompt played to the customer leg). Entering the mix
    /// graph keeps every member on the room feed, which now carries the play.
    ///
    /// Completion matches a leg play: natural EOF is `interrupted: false`;
    /// stop / replacement / room teardown is `true`.
    pub(super) async fn start_conference_broadcast_play(
        &mut self,
        source: Box<dyn crate::media::audio_source::AudioSource>,
        track_id: &str,
    ) -> Result<crate::media::media_bridge::PlaybackHandle> {
        let conf_id_str = self
            .conference_bridge
            .conf_id
            .clone()
            .ok_or_else(|| anyhow!("Session is not in a conference"))?;
        let conf_id = crate::call::runtime::ConferenceId::from(conf_id_str.as_str());
        let manager = self.server.conference_server.manager_raw().clone();
        let mixer_rate = manager
            .conference_sample_rate(&conf_id)
            .unwrap_or(crate::call::runtime::CONFERENCE_MIXER_SAMPLE_RATE);

        // A new broadcast replaces an in-flight one, mirroring how a leg play
        // replaces the egress source and interrupts the previous track.
        self.stop_conference_broadcast();

        // Pseudo participant id: must never collide with a real
        // `{session}-{leg}` member (unique per track), so a replacement play
        // can arm before the previous feed's removal lands.
        let source_id = LegId::new(format!(
            "{}-playback-{}",
            self.id,
            track_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(8)
                .collect::<String>()
        ));
        let (input_tx, mut output_rx) = manager
            .add_broadcast_input(&conf_id, source_id.clone())
            .await?;

        // The mix addressed TO the broadcast source has no consumer (a pseudo
        // participant is not wired to any leg): keep draining it so the
        // mixer's bounded output window never trips its drain-stall warnings.
        // The task ends when the feed below removes the participant (or the
        // room is destroyed) and the mixer closes the channel.
        crate::utils::spawn(async move {
            while output_rx.recv().await.is_some() {}
        });

        let cancel = tokio_util::sync::CancellationToken::new();
        let (handle, done_tx) = crate::media::media_bridge::PlaybackHandle::channel();
        let feed_cancel = cancel.clone();
        let feed_conf = conf_id_str.clone();
        let remove_manager = manager.clone();
        let feed_source_id = source_id.clone();
        crate::utils::spawn(async move {
            let interrupted = broadcast_feed_loop(source, input_tx, feed_cancel, mixer_rate).await;
            // Remove the pseudo participant on EVERY exit path (EOF, cancel,
            // room gone): the drain task above ends when the mixer closes the
            // channel, and a second broadcast may reuse the room right after.
            let _ = remove_manager
                .remove_broadcast_input(&conf_id, &feed_source_id)
                .await;
            let _ = done_tx.send(crate::media::media_bridge::PlaybackResult { interrupted });
            debug!(conf_id = %feed_conf, "Conference broadcast play feed ended");
        });
        self.conference_broadcast = Some(cancel);
        info!(
            session_id = %self.id,
            conf_id = %conf_id_str,
            source_leg = %source_id,
            "media.play entered the conference room as a broadcast"
        );
        Ok(handle)
    }

    /// Stop the active room broadcast, if any. The feed task reports the play
    /// as interrupted and unregisters its pseudo participant.
    pub(super) fn stop_conference_broadcast(&mut self) {
        if let Some(cancel) = self.conference_broadcast.take() {
            cancel.cancel();
        }
    }
}

/// `AudioReceiver` backed by a MediaBridge leg's decoded PCM stream —
/// keeps the conference / supervisor mixer's data source on the same
/// MediaBridge leg that carries the call's media.
struct MediaBridgeLegAudioReceiver {
    stream: crate::media::app_ingress::LegPcmStream,
}

impl MediaBridgeLegAudioReceiver {
    fn new(stream: crate::media::app_ingress::LegPcmStream) -> Self {
        Self { stream }
    }
}

impl crate::call::runtime::conference_media_bridge::AudioReceiver for MediaBridgeLegAudioReceiver {
    fn recv(
        &mut self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Option<crate::call::runtime::conference_media_bridge::PcmAudioFrame>,
                > + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            loop {
                let frame = self.stream.recv().await?;
                if frame.silence {
                    continue;
                }
                // Preserve the tap's timeline so the mixer can place this
                // frame by time (R3: gaps/packetisation must not shift audio).
                let mut pcm = crate::call::runtime::conference_media_bridge::PcmAudioFrame::new(
                    frame.frame.samples,
                    frame.frame.sample_rate,
                );
                pcm.timestamp = frame.frame.timestamp;
                return Some(pcm);
            }
        })
    }
}

/// Pace a play source into the room's mixing graph as a broadcast input.
///
/// The mixer consumes exactly one 20 ms frame per mix tick, so an `await`ed
/// send into the bounded input channel throttles the feed to the room's
/// real-time cadence — the channel itself is the pacing clock (a read is a
/// memcpy from the pre-decoded cache, so no timer is needed and none can
/// drift against the room's own tick). Frames are unstamped: the mixer maps
/// consecutive frames onto consecutive slots of its room clock.
///
/// Returns `true` when the feed was interrupted (cancel / room gone) and
/// `false` on natural EOF.
async fn broadcast_feed_loop(
    mut source: Box<dyn crate::media::audio_source::AudioSource>,
    input_tx: tokio::sync::mpsc::Sender<
        crate::call::runtime::conference_media_bridge::PcmAudioFrame,
    >,
    cancel: tokio_util::sync::CancellationToken,
    mixer_rate: u32,
) -> bool {
    let source_rate = source.sample_rate();
    if source_rate == 0 || mixer_rate == 0 {
        warn!("Conference broadcast play: invalid sample rate, dropping the feed");
        return false;
    }
    let chunk = ((source_rate as usize * 20) / 1000).max(1);
    // Anti-aliased, stateful resampling into the room's mix bus rate — same
    // contract as the reverse loop (see `resample_fir_into`).
    let mut resampler: Option<(u32, u32, audio_codec::BoxedResampler)> = None;
    let mut out = Vec::new();
    // Wall-clock pacing. The mixing loop services its inputs arm between
    // ticks, so a producer at wire speed is drained instantly and the room's
    // bounded deque just drop-oldest spot-samples the tone — rendered as a
    // drifting ~1/4-speed alias (observed 2026-12-06: 620 Hz played as a
    // wandering 146-184 Hz, 1.99M frames pushed in 8 s, overflow_frames
    // 1.99M). One 20 ms chunk per interval tick IS the real-time cadence the
    // room clock consumes; SKIP keeps a late tick from bursting a backlog.
    let period_ms = (chunk as u64 * 1000) / source_rate as u64;
    let mut pacer = tokio::time::interval(std::time::Duration::from_millis(period_ms.max(1)));
    pacer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let started = std::time::Instant::now();
    let mut sent_frames = 0usize;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                info!(
                    frames = sent_frames,
                    secs = started.elapsed().as_secs_f32(),
                    "Conference broadcast feed cancelled"
                );
                return true;
            }
            _ = pacer.tick() => {}
        }
        let mut buf = vec![0i16; chunk];
        let n = source.read_samples(&mut buf);
        if n == 0 {
            // Looping sources reset internally; 0 here means a reset failure
            // (or a looping empty file) — treat either as completion.
            info!(
                frames = sent_frames,
                secs = started.elapsed().as_secs_f32(),
                "Conference broadcast feed EOF"
            );
            return false;
        }
        buf.truncate(n);
        if !crate::call::runtime::conference_media_bridge::resample_fir_into(
            &mut resampler,
            &buf,
            source_rate,
            mixer_rate,
            &mut out,
        ) {
            return false;
        }
        let mut frame =
            crate::call::runtime::conference_media_bridge::PcmAudioFrame::new(
                std::mem::take(&mut out),
                mixer_rate,
            );
        frame.timestamp = 0;
        if input_tx.send(frame).await.is_err() {
            // The room was destroyed or the pseudo participant was removed:
            // nowhere left to deliver the play.
            return true;
        }
        sent_frames += 1;
        if sent_frames == 200 {
            let rate = sent_frames as f32 / started.elapsed().as_secs_f32();
            info!(
                frames = sent_frames,
                fps = rate,
                "Conference broadcast feed pacing at 4s"
            );
        }
    }
}

#[cfg(test)]
mod broadcast_tests {
    use super::*;
    use crate::media::audio_source::ToneAudioSource;
    use crate::media::conference_mixer::ConferenceAudioMixer;

    /// The broadcast feed must reach every room member through the normal
    /// N-1 mixing, and stop cleanly: production 2026-12 (merged consult-
    /// transfer call) heard digital silence on the far member because
    /// `media_play` never entered the mixer's input graph.
    #[tokio::test(start_paused = true)]
    async fn broadcast_feed_reaches_all_members_then_stops() {
        use tokio::time::{advance, Duration};

        let mixer = ConferenceAudioMixer::new("bcast".into(), 16_000);
        let (_member_a_tx, mut rx_a) = mixer
            .add_participant(LegId::new("member-a"), audio_codec::CodecType::PCMU)
            .await
            .unwrap();
        let (_member_b_tx, mut rx_b) = mixer
            .add_participant(LegId::new("member-b"), audio_codec::CodecType::PCMU)
            .await
            .unwrap();
        // The broadcast source's own output channel is drained in production
        // (a pseudo participant is wired to no leg) — drop it here.
        let (broadcast_tx, _broadcast_rx) = mixer
            .add_participant(LegId::new("sess-playback-1"), audio_codec::CodecType::PCMU)
            .await
            .unwrap();
        mixer.start();
        tokio::task::yield_now().await;

        let source = Box::new(
            ToneAudioSource::new(620, Duration::from_millis(400), 8_000).unwrap(),
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let feed = tokio::spawn(broadcast_feed_loop(
            source, broadcast_tx, cancel.clone(), 16_000,
        ));

        // Members must hear the tone (members hear everything except their
        // own ingress; neither member speaks here) at the RIGHT pitch: the
        // feed resamples 8k -> 16k room -> the member's output, and any rate
        // error along that chain shifts the dominant bin.
        let mut heard_a = false;
        let mut samples_a: Vec<i16> = Vec::new();
        let mut heard_b = false;
        for _ in 0..400 {
            advance(Duration::from_millis(20)).await;
            tokio::task::yield_now().await;
            while let Ok(frame) = rx_a.try_recv() {
                if frame.samples.iter().any(|&s| s.abs() > 1_000) {
                    heard_a = true;
                }
                if heard_a {
                    samples_a.extend_from_slice(&frame.samples);
                }
            }
            while let Ok(frame) = rx_b.try_recv() {
                if frame.samples.iter().any(|&s| s.abs() > 1_000) {
                    heard_b = true;
                }
            }
            if heard_a && heard_b && samples_a.len() >= 16_000 * 2 {
                break;
            }
        }
        assert!(
            heard_a && heard_b,
            "every room member must hear the broadcast (a={heard_a} b={heard_b})"
        );
        // Pitch gate: the dominant bin of member A's collected output must
        // stay on the injected 620 Hz (±10 Hz). A 4% rate error lands at
        // ~645 Hz (observed end-to-end 2026-12-06 before this gate).
        {
            use std::f64::consts::PI;
            let seg: Vec<f32> = samples_a
                .iter()
                .take(16_000 * 2)
                .enumerate()
                .map(|(i, &s)| {
                    let w = 0.5 - 0.5 * (2.0 * PI * i as f64 / 16_000.0).cos();
                    s as f32 * w as f32
                })
                .collect();
            let mut best = (0.0f32, 0.0f64);
            // DFT scan at 2 Hz resolution across 500..750 Hz.
            let mut f = 500.0f64;
            while f <= 750.0 {
                let mut re = 0f32;
                let mut im = 0f32;
                let step = (2.0 * PI * f / 16_000.0) as f32;
                for (i, &s) in seg.iter().enumerate() {
                    let ang = step * i as f32;
                    re += s * ang.cos();
                    im -= s * ang.sin();
                }
                let mag = (re * re + im * im).sqrt();
                if mag > best.0 {
                    best = (mag, f);
                }
                f += 2.0;
            }
            let dominant = best.1;
            assert!(
                best.0 > 0.0 && (dominant - 620.0).abs() <= 10.0,
                "broadcast pitch shifted: dominant {dominant:.1}Hz (mag {}), want 620±10",
                best.0
            );
        }

        // A finite source ends the feed with `interrupted: false` (natural
        // EOF) — the 400 ms tone is exhausted well within the advanced time.
        let interrupted = tokio::time::timeout(Duration::from_secs(5), feed)
            .await
            .expect("feed must end after the source EOFs")
            .unwrap();
        assert!(!interrupted, "natural EOF must not report interrupted");

        // Cancellation (stop_play) reports interrupted.
        let source = Box::new(
            ToneAudioSource::new(620, Duration::from_secs(600), 8_000).unwrap(),
        );
        let (broadcast_tx, _broadcast_rx) = mixer
            .add_participant(LegId::new("sess-playback-2"), audio_codec::CodecType::PCMU)
            .await
            .unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let stop = cancel.clone();
        let feed = tokio::spawn(broadcast_feed_loop(
            source, broadcast_tx, cancel, 16_000,
        ));
        advance(Duration::from_millis(40)).await;
        tokio::task::yield_now().await;
        stop.cancel();
        let interrupted = tokio::time::timeout(Duration::from_secs(5), feed)
            .await
            .expect("cancelled feed must end")
            .unwrap();
        assert!(interrupted, "cancellation must report interrupted");
        mixer.stop().await;
    }
}
