//! Conference Manager for RWI CallCommand
//!
//! Manages conference rooms including create, destroy, participant management,
//! and mute/unmute functionality with real-time audio mixing.
//!
//! Supports host/moderator role: the participant who creates or merges the
//! conference becomes the host. The host can end the entire conference for
//! all participants. Empty rooms are auto-destroyed; a managed SIP owner's
//! departure also destroys its room. An optional `max_duration_secs` triggers auto-destroy
//! on timeout (default 1 hour when used from the CC addon).
//!
//! Empty-room watchdog: rooms that never receive a participant (e.g. every
//! media bridge failed right after dial-in) are destroyed after
//! `empty_room_grace` so their mixer tasks cannot leak. The grace is
//! configurable via [`ConferenceManager::with_empty_room_grace_secs`]
//! (`conference_empty_timeout_secs` in the proxy config; `0` disables the
//! watchdog).

use crate::call::domain::{CallCommand, LegId};
use crate::callrecord::CallRecordHangupReason;
use crate::media::conference_mixer::{AudioFrame, ConferenceAudioMixer};
use anyhow::{Result, anyhow};
use audio_codec::CodecType;
use dashmap::DashMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info};

pub const DEFAULT_CONFERENCE_TIMEOUT_SECS: u64 = 3600;

/// Default empty-room watchdog grace ("nobody ever joined"). Generous enough
/// that every in-process flow (dial-in, factory, RWI, transfer setup) adds its
/// first participant well within the window.
pub const DEFAULT_CONFERENCE_EMPTY_GRACE_SECS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParticipantRole {
    Host,
    Member,
}

impl Default for ParticipantRole {
    fn default() -> Self {
        Self::Member
    }
}

/// Unique identifier for a conference
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConferenceId(pub String);

impl From<String> for ConferenceId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for ConferenceId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

/// Participant in a conference
#[derive(Debug, Clone)]
pub struct ConferenceParticipant {
    pub leg_id: LegId,
    pub muted: bool,
    pub role: ParticipantRole,
    pub joined_at: std::time::Instant,
    session_commands: Option<mpsc::Sender<CallCommand>>,
}

impl ConferenceParticipant {
    pub fn with_role(leg_id: LegId, role: ParticipantRole) -> Self {
        Self {
            leg_id,
            muted: false,
            role,
            joined_at: std::time::Instant::now(),
            session_commands: None,
        }
    }
}

/// Conference room state with audio mixing
#[derive(Debug, Clone)]
pub struct ConferenceRoom {
    pub focus_uri: Option<String>,
    pub id: ConferenceId,
    pub participants: HashMap<LegId, ConferenceParticipant>,
    pub host_leg_id: Option<LegId>,
    pub max_duration_secs: Option<u64>,
    pub created_at: std::time::Instant,
    pub max_participants: Option<usize>,
    /// Participant high-water mark (lone-member watchdog input).
    pub max_participants_seen: usize,
    /// Last add/remove transition (lone-member grace anchor).
    pub last_participant_change: std::time::Instant,
    /// The session whose recording stands for the whole conference: the
    /// first session to join that has a recording of its own (see
    /// `RecordingPolicy::conference_join_stops_session_recording`). `None`
    /// until one joins.
    pub recording_session: Option<String>,
}

impl ConferenceRoom {
    pub fn new(id: ConferenceId, max_participants: Option<usize>) -> Self {
        Self {
            focus_uri: None,
            id,
            participants: HashMap::new(),
            host_leg_id: None,
            max_duration_secs: None,
            created_at: std::time::Instant::now(),
            max_participants,
            max_participants_seen: 0,
            last_participant_change: std::time::Instant::now(),
            recording_session: None,
        }
    }

    pub fn with_host(mut self, host_leg_id: LegId) -> Self {
        self.host_leg_id = Some(host_leg_id);
        self
    }

    pub fn with_max_duration(mut self, secs: u64) -> Self {
        self.max_duration_secs = Some(secs);
        self
    }

    /// Add a participant with an explicit role
    pub fn add_participant_with_role(
        &mut self,
        leg_id: LegId,
        role: ParticipantRole,
    ) -> Result<()> {
        if let Some(max) = self.max_participants
            && self.participants.len() >= max
        {
            return Err(anyhow!("Conference is at maximum capacity"));
        }

        if self.participants.contains_key(&leg_id) {
            return Err(anyhow!("Leg {} already in conference", leg_id));
        }

        let participant = ConferenceParticipant::with_role(leg_id.clone(), role);
        self.participants.insert(leg_id.clone(), participant);
        self.max_participants_seen = self.max_participants_seen.max(self.participants.len());
        self.last_participant_change = std::time::Instant::now();
        info!(conf_id = %self.id.0, leg_id = %leg_id, "Participant added to conference");
        Ok(())
    }

    /// Remove a participant from the conference
    pub fn remove_participant(&mut self, leg_id: &LegId) -> Result<()> {
        if self.participants.remove(leg_id).is_none() {
            return Err(anyhow!("Leg {} is not in conference", leg_id));
        }
        self.last_participant_change = std::time::Instant::now();
        info!(conf_id = %self.id.0, leg_id = %leg_id, "Participant removed from conference");
        Ok(())
    }

    /// Mute a participant
    pub fn mute_participant(&mut self, leg_id: &LegId) -> Result<()> {
        let participant = self
            .participants
            .get_mut(leg_id)
            .ok_or_else(|| anyhow!("Leg {} is not in conference", leg_id))?;
        participant.muted = true;
        info!(conf_id = %self.id.0, leg_id = %leg_id, "Participant muted");
        Ok(())
    }

    /// Unmute a participant
    pub fn unmute_participant(&mut self, leg_id: &LegId) -> Result<()> {
        let participant = self
            .participants
            .get_mut(leg_id)
            .ok_or_else(|| anyhow!("Leg {} is not in conference", leg_id))?;
        participant.muted = false;
        info!(conf_id = %self.id.0, leg_id = %leg_id, "Participant unmuted");
        Ok(())
    }

    /// Get participant count
    pub fn participant_count(&self) -> usize {
        self.participants.len()
    }

    /// Check if conference is empty
    pub fn is_empty(&self) -> bool {
        self.participants.is_empty()
    }

    /// Check if a leg is the host of this conference
    pub fn is_host(&self, leg_id: &LegId) -> bool {
        self.host_leg_id.as_ref() == Some(leg_id)
    }

    /// Get all participant IDs
    pub fn participant_ids(&self) -> Vec<LegId> {
        self.participants.keys().cloned().collect()
    }
}

/// Audio channels for a conference participant
/// Note: Only input_tx is cloneable; output_rx must be accessed via get_participant_output_rx
#[derive(Clone)]
pub struct ParticipantChannels {
    /// Channel to send audio to the conference (from participant)
    pub input_tx: mpsc::Sender<AudioFrame>,
}

impl ParticipantChannels {
    /// Create a new participant channels pair with only input_tx
    pub fn new(input_tx: mpsc::Sender<AudioFrame>) -> Self {
        Self { input_tx }
    }
}

/// Sample rate of the conference mix bus.
///
/// 16 kHz is the common denominator for the codecs a room can carry: G.722
/// is native (no conversion), PCMU/PCMA are filtered upsamples, and Opus
/// (48 kHz) is filtered down once on ingress and once on egress. Mixing at
/// 8 kHz threw away G.722's wideband half and forced an unfiltered
/// decimation that folded 4-8 kHz energy back into the voice band.
pub const CONFERENCE_MIXER_SAMPLE_RATE: u32 = 16_000;

/// Everything owned by one live conference. Room state, audio mixer, and
/// the max-duration watchdog token share a lifecycle (create → destroy);
/// folding them into one entry replaces three parallel conference-keyed
/// DashMaps whose rows could drift apart.
struct ConferenceState {
    room: ConferenceRoom,
    mixer: Arc<ConferenceAudioMixer>,
    /// Set only when a max-duration watchdog was spawned for this room.
    timeout_token: Option<tokio_util::sync::CancellationToken>,
}

/// Per-leg media attachment: the input channel plus the pending mixed-audio
/// output receiver. Both were created together in `add_participant` and
/// removed together on departure; folding them replaces two parallel
/// leg-keyed DashMaps.
struct LegAttachment {
    input_tx: mpsc::Sender<AudioFrame>,
    /// `None` once `take_participant_output_rx` claimed the receiver.
    output_rx: Option<mpsc::Receiver<AudioFrame>>,
}

/// Global conference manager with in-server audio mixing
#[derive(Clone)]
pub struct ConferenceManager {
    conferences: Arc<DashMap<ConferenceId, ConferenceState>>,
    leg_attachments: Arc<DashMap<LegId, LegAttachment>>,
    leg_to_conference: Arc<DashMap<LegId, ConferenceId>>,
    /// How long a room may stay participant-less before the watchdog destroys
    /// it (`0` = watchdog disabled).
    empty_room_grace: Duration,
}

impl ConferenceManager {
    pub fn new() -> Self {
        Self {
            conferences: Arc::new(DashMap::new()),
            leg_attachments: Arc::new(DashMap::new()),
            leg_to_conference: Arc::new(DashMap::new()),
            empty_room_grace: Duration::from_secs(DEFAULT_CONFERENCE_EMPTY_GRACE_SECS),
        }
    }

    /// Override the empty-room watchdog grace (`0` disables the watchdog).
    pub fn with_empty_room_grace_secs(mut self, secs: u64) -> Self {
        self.empty_room_grace = Duration::from_secs(secs);
        self
    }

    /// Diagnostic: current size of every internal map. Used by leak tests to
    /// assert that conference lifecycle leaves no residue behind.
    pub fn dashmap_sizes(&self) -> (usize, usize, usize) {
        (
            self.conferences.len(),
            self.leg_to_conference.len(),
            self.leg_attachments.len(),
        )
    }

    /// Create a new conference with in-server audio mixing
    pub async fn create_conference(
        &self,
        conf_id: ConferenceId,
        max_participants: Option<usize>,
    ) -> Result<ConferenceRoom> {
        self.create_conference_ex(conf_id, max_participants, None, None)
            .await
    }

    /// Create a new conference with extended options (host, timeout)
    pub async fn create_conference_ex(
        &self,
        conf_id: ConferenceId,
        max_participants: Option<usize>,
        host_leg_id: Option<LegId>,
        max_duration_secs: Option<u64>,
    ) -> Result<ConferenceRoom> {
        let mut conference = ConferenceRoom::new(conf_id.clone(), max_participants);
        if let Some(ref host) = host_leg_id {
            conference = conference.with_host(host.clone());
        }
        if let Some(dur) = max_duration_secs {
            conference = conference.with_max_duration(dur);
        }

        // Atomically claim the id: a racing creator must fail here instead of
        // overwriting a room whose mixer may already be running (a leaked
        // permanently-running task).
        use dashmap::mapref::entry::Entry;
        let mixer = Arc::new(ConferenceAudioMixer::new(
            conf_id.0.clone(),
            CONFERENCE_MIXER_SAMPLE_RATE,
        ));
        match self.conferences.entry(conf_id.clone()) {
            Entry::Vacant(e) => {
                e.insert(ConferenceState {
                    room: conference,
                    mixer: mixer.clone(),
                    timeout_token: None,
                });
            }
            Entry::Occupied(_) => {
                return Err(anyhow!("Conference {} already exists", conf_id.0));
            }
        }
        mixer.start();
        info!(conf_id = %conf_id.0, "Conference created with local audio mixing");

        if let Some(dur) = max_duration_secs {
            self.spawn_timeout(conf_id.clone(), dur).await;
        }

        self.spawn_empty_room_watchdog(conf_id.clone());

        Ok(self.conferences.get(&conf_id).map(|s| s.room.clone()).expect("just inserted"))
    }

    async fn spawn_timeout(&self, conf_id: ConferenceId, dur_secs: u64) {
        let manager = self.clone();
        let cancel = tokio_util::sync::CancellationToken::new();
        let child = cancel.child_token();

        if let Some(mut state) = self.conferences.get_mut(&conf_id) {
            state.timeout_token = Some(cancel);
        }

        crate::utils::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(dur_secs)) => {
                    info!(conf_id = %conf_id.0, "Conference timed out, auto-destroying");
                    let _ = manager.destroy_conference(&conf_id).await;
                }
                _ = child.cancelled() => {}
            }
        });
    }

    /// Room lifecycle watchdog, sweeping every `empty_room_grace`:
    /// 1. empty room (no participant ever) — destroy so the mixer cannot leak;
    /// 2. lone member (peaked >=2, no host_leg_id) — destroy and let
    ///    `ConferenceEnded` hang the survivor up cleanly.
    /// Peak-1 rooms and owner-bound rooms are protected. `0` disables.
    fn spawn_empty_room_watchdog(&self, conf_id: ConferenceId) {
        if self.empty_room_grace.is_zero() {
            return;
        }
        let manager = self.clone();
        crate::utils::spawn(async move {
            loop {
                tokio::time::sleep(manager.empty_room_grace).await;
                let verdict = {
                    let Some(state) = manager.conferences.get(&conf_id) else { return; };
                    let room = &state.room;
                    if room.is_empty() {
                        Some("empty")
                    } else if room.participants.len() == 1
                        && room.host_leg_id.is_none()
                        && room.max_participants_seen >= 2
                        && room.last_participant_change.elapsed() >= manager.empty_room_grace
                    {
                        Some("lone-member")
                    } else {
                        None
                    }
                };
                if let Some(reason) = verdict {
                    info!(
                        conf_id = %conf_id.0,
                        "Conference watchdog auto-destroying {reason} room"
                    );
                    let _ = manager.destroy_conference(&conf_id).await;
                    return;
                }
            }
        });
    }

    /// Make `session_id` the session whose recording stands for the
    /// conference. The first caller wins; later callers get `false` — except
    /// the owner itself joining with another leg, which gets `true` again.
    pub fn claim_recording_session(&self, id: &ConferenceId, session_id: &str) -> bool {
        let Some(mut state) = self.conferences.get_mut(id) else {
            return false;
        };
        match state.room.recording_session.as_deref() {
            Some(owner) => owner == session_id,
            None => {
                state.room.recording_session = Some(session_id.to_string());
                true
            }
        }
    }

    pub fn set_focus(&self, id: &ConferenceId, uri: String) -> Result<()> {
        let mut state = self.conferences.get_mut(id).ok_or_else(|| anyhow!("Conference not found"))?;
        state.room.focus_uri = Some(uri);
        Ok(())
    }

    /// Commit the existing A/C attachments with the surviving caller as owner.
    /// Until this succeeds, no participant departure cascades to A.
    pub(crate) fn bind_transfer_owner(&self, id: &ConferenceId, caller: &LegId, peer: &LegId) -> Result<()> {
        let mut state = self.conferences.get_mut(id).ok_or_else(|| anyhow!("Conference ended"))?;
        for leg in [caller, peer] {
            if state.room.participants.get(leg).is_none_or(|member| member.session_commands.is_none()) {
                return Err(anyhow!("Transfer participant {} is no longer attached", leg));
            }
        }
        state.room.host_leg_id = Some(caller.clone());
        Ok(())
    }

    /// Get a conference if it exists
    pub async fn get_conference(&self, conf_id: &ConferenceId) -> Option<ConferenceRoom> {
        self.conferences.get(conf_id).map(|v| v.room.clone())
    }

    /// Bind an attached SIP participant to its owning session's command queue.
    pub(crate) fn bind_participant_session(
        &self,
        conf_id: &ConferenceId,
        leg_id: &LegId,
        commands: mpsc::Sender<CallCommand>,
    ) -> Result<()> {
        let mut state = self.conferences.get_mut(conf_id)
            .ok_or_else(|| anyhow!("Conference {} has ended", conf_id.0))?;
        let participant = state.room.participants.get_mut(leg_id)
            .ok_or_else(|| anyhow!("Conference participant {} has left", leg_id))?;
        participant.session_commands = Some(commands);
        Ok(())
    }

    /// Destroy the room and explicitly end its remaining SIP participants.
    pub async fn destroy_conference(&self, conf_id: &ConferenceId) -> Result<()> {
        self.destroy_conference_with_hangup(conf_id, None).await
    }

    /// `destroy_conference` carrying the departing owner's terminal reason
    /// onto the surviving leg (attended transfer only).
    pub(crate) async fn destroy_conference_with_hangup(
        &self,
        conf_id: &ConferenceId,
        hangup_reason: Option<CallRecordHangupReason>,
    ) -> Result<()> {
        // Removing first prevents new attachments and makes destruction idempotent.
        let Some((_, mut state)) = self.conferences.remove(conf_id) else { return Ok(()) };
        if let Some(token) = state.timeout_token.take() {
            token.cancel();
        }
        // A room still owning a host leg ended as a live conference — the
        // transfer committed (the owner held the room to the talk edge). A
        // hostless room is an uncommitted transfer-room fallback: the owning
        // session rolls its participant back to the pre-transfer state.
        let transfer_committed = state.room.host_leg_id.is_some();
        // Only an attended transfer carries the departing owner's reason
        // onto the surviving leg. Ordinary SIP rooms have their own lifecycle.
        let hangup_reason =
            hangup_reason.filter(|_| transfer_committed && state.room.focus_uri.is_none());
        for (leg_id, participant) in state.room.participants {
            self.leg_to_conference.remove(&leg_id);
            self.leg_attachments.remove(&leg_id);
            if let Some(commands) = participant.session_commands {
                let command = CallCommand::ConferenceEnded {
                    conference_id: conf_id.0.clone(),
                    transfer_committed,
                    hangup_reason: hangup_reason.clone(),
                };
                // A room can be destroyed from an owning session's command handler.
                // Never wait here for that same bounded queue to drain.
                if let Err(mpsc::error::TrySendError::Full(command)) = commands.try_send(command) {
                    crate::utils::spawn(async move { let _ = commands.send(command).await; });
                }
            }
        }
        state.mixer.stop().await;
        info!(conf_id = %conf_id.0, "Conference destroyed");
        Ok(())
    }

    /// Add a participant to a conference
    pub async fn add_participant(
        &self,
        conf_id: &ConferenceId,
        leg_id: LegId,
    ) -> Result<ParticipantChannels> {
        self.add_participant_ex(conf_id, leg_id, ParticipantRole::Member)
            .await
    }

    /// Add a participant with an explicit role
    pub async fn add_participant_ex(
        &self,
        conf_id: &ConferenceId,
        leg_id: LegId,
        role: ParticipantRole,
    ) -> Result<ParticipantChannels> {
        // Check if leg is already in another conference
        if let Some(existing_conf) = self.leg_to_conference.get(&leg_id)
            && *existing_conf != *conf_id
        {
            return Err(anyhow!(
                "Leg {} is already in conference {}",
                leg_id,
                existing_conf.0
            ));
        }

        // Add to conference room, then clone the mixer out of the same entry:
        // the DashMap shard guard must not be held across the `.await` below.
        let mixer = {
            let mut state = self
                .conferences
                .get_mut(conf_id)
                .ok_or_else(|| anyhow!("Conference {} not found", conf_id.0))?;
            state.room.add_participant_with_role(leg_id.clone(), role)?;
            state.mixer.clone()
        };
        let (input_tx, output_rx) = mixer
            .add_participant(leg_id.clone(), CodecType::PCMU)
            .await?;

        let channels = ParticipantChannels::new(input_tx.clone());

        // Store attachment and mapping
        self.leg_attachments.insert(
            leg_id.clone(),
            LegAttachment {
                input_tx,
                output_rx: Some(output_rx),
            },
        );
        self.leg_to_conference
            .insert(leg_id.clone(), conf_id.clone());

        Ok(channels)
    }

    /// Remove a participant from a conference.
    /// Returns the number of remaining participants.
    /// When 0 remain, the conference is auto-destroyed.
    pub async fn remove_participant(&self, conf_id: &ConferenceId, leg_id: &LegId) -> Result<usize> {
        self.remove_participant_with_hangup(conf_id, leg_id, None).await
    }

    /// `remove_participant` carrying the departing owner's terminal reason
    /// when the departure tears the room down (attended transfer only).
    pub(crate) async fn remove_participant_with_hangup(
        &self,
        conf_id: &ConferenceId,
        leg_id: &LegId,
        hangup_reason: Option<CallRecordHangupReason>,
    ) -> Result<usize> {
        let remaining;
        let creator_left;
        let owner_commands;
        // Remove from conference room, then clone the mixer out of the same
        // entry: the DashMap shard guard must not be held across the `.await`
        // below (shard lock pins other map operations for the whole await).
        let mixer = {
            let mut state = self
                .conferences
                .get_mut(conf_id)
                .ok_or_else(|| anyhow!("Conference {} not found", conf_id.0))?;
            let managed_owner = state.room.host_leg_id.as_ref()
                .and_then(|owner| state.room.participants.get(owner))
                .and_then(|owner| owner.session_commands.clone());
            creator_left = state.room.is_host(leg_id)
                && (state.room.focus_uri.is_some() || managed_owner.is_some());
            // A transfer has no SIP focus: its peer leaving ends the owner's
            // call. Ordinary SIP conference members only remove themselves.
            owner_commands = if !creator_left && state.room.focus_uri.is_none() {
                managed_owner
            } else { None };
            state.room.remove_participant(leg_id)?;
            remaining = state.room.participant_count();
            state.mixer.clone()
        };
        mixer.remove_participant(leg_id).await?;
        // Remove attachment and mapping
        self.leg_attachments.remove(leg_id);
        self.leg_to_conference.remove(leg_id);

        if creator_left {
            info!(conf_id = %conf_id.0, %leg_id, "Conference departure requires room teardown");
            self.destroy_conference_with_hangup(conf_id, hangup_reason).await?;
            return Ok(0);
        }

        if let Some(commands) = owner_commands {
            let command = CallCommand::ConferenceEnded {
                conference_id: conf_id.0.clone(),
                transfer_committed: true,
                hangup_reason: None,
            };
            if let Err(mpsc::error::TrySendError::Full(command)) = commands.try_send(command) {
                crate::utils::spawn(async move { let _ = commands.send(command).await; });
            }
        }

        if remaining == 0 {
            info!(
                conf_id = %conf_id.0,
                "Auto-destroying empty conference"
            );
            let mgr = self.clone();
            let cid = conf_id.clone();
            crate::utils::spawn(async move {
                let _ = mgr.destroy_conference(&cid).await;
            });
            return Ok(0);
        }

        Ok(remaining)
    }

    /// Mute a participant
    pub async fn mute_participant(&self, conf_id: &ConferenceId, leg_id: &LegId) -> Result<()> {
        // Update conference room state
        {
            let mut state = self
                .conferences
                .get_mut(conf_id)
                .ok_or_else(|| anyhow!("Conference {} not found", conf_id.0))?;
            state.room.mute_participant(leg_id)?;
            state.mixer.clone()
        }
        // The mixer was cloned out of the entry — the DashMap shard guard is
        // not held across the `.await`.
        .set_muted(leg_id, true)
        .await?;

        Ok(())
    }

    /// Unmute a participant
    pub async fn unmute_participant(&self, conf_id: &ConferenceId, leg_id: &LegId) -> Result<()> {
        // Update conference room state
        {
            let mut state = self
                .conferences
                .get_mut(conf_id)
                .ok_or_else(|| anyhow!("Conference {} not found", conf_id.0))?;
            state.room.unmute_participant(leg_id)?;
            state.mixer.clone()
        }
        .set_muted(leg_id, false)
        .await?;

        Ok(())
    }

    /// Isolate one participant's uplink from one listener: `gain = 0.0`
    /// drops only the `src → dst` route (the `supervisor.whisper` whisper —
    /// the supervisor is heard by the agent leg, not the customer leg).
    /// Non-fatal on unknown routes: the mixer only holds live participants.
    pub async fn set_route_gain(
        &self,
        conf_id: &ConferenceId,
        src: &LegId,
        dst: &LegId,
        gain: f32,
    ) -> Result<()> {
        let mixer = {
            let state = self
                .conferences
                .get(conf_id)
                .ok_or_else(|| anyhow!("Conference {} not found", conf_id.0))?;
            state.mixer.clone()
        };
        mixer.set_route_gain(src, dst, gain).await;
        Ok(())
    }

    /// Restore a participant's uplink toward every listener (`supervisor.barge`
    /// clearing a prior whisper isolation).
    pub async fn clear_route_gains_from(&self, conf_id: &ConferenceId, src: &LegId) -> Result<()> {
        let mixer = {
            let state = self
                .conferences
                .get(conf_id)
                .ok_or_else(|| anyhow!("Conference {} not found", conf_id.0))?;
            state.mixer.clone()
        };
        mixer.clear_route_gains_from(src).await;
        Ok(())
    }

    /// Get conference ID for a leg
    pub async fn get_conference_id_for_leg(&self, leg_id: &LegId) -> Option<ConferenceId> {
        self.leg_to_conference.get(leg_id).map(|v| v.clone())
    }

    /// Feed a room-wide broadcast (e.g. `media_play` on a conferenced
    /// session) straight into the mixing graph WITHOUT registering a room
    /// participant.
    ///
    /// A conference member's egress is owned by the room
    /// ([`EgressSource::Inject`](crate::media::egress::EgressSource::Inject)
    /// fed from the mixer output), so a direct leg play would switch that
    /// egress away from the room — the mixer's output for the leg would pile
    /// up with nobody reading it ("drain path stalled") and the audio would
    /// never reach the room's OTHER members (legs merged in from other
    /// sessions). Entering the mix graph instead makes the play audible to
    /// every member while their egress keeps consuming the room mix.
    ///
    /// The pseudo participant stays out of the room bookkeeping on purpose:
    /// no `room.participants` row, no `leg_to_conference` mapping, no effect
    /// on the empty-room watchdog or the auto-destroy count. Its own mixed
    /// output (which no one consumes) is returned so the caller can drain it;
    /// dropping it would trip the mixer's drain-stall warnings. Removal goes
    /// through [`Self::remove_broadcast_input`].
    pub(crate) async fn add_broadcast_input(
        &self,
        conf_id: &ConferenceId,
        source_id: LegId,
    ) -> Result<(mpsc::Sender<AudioFrame>, mpsc::Receiver<AudioFrame>)> {
        let mixer = self
            .conferences
            .get(conf_id)
            .ok_or_else(|| anyhow!("Conference {} not found", conf_id.0))?
            .mixer
            .clone();
        mixer.add_participant(source_id, CodecType::PCMU).await
    }

    /// Remove a broadcast input added by [`Self::add_broadcast_input`].
    /// Mixer-level only — the room bookkeeping was never touched. `Ok(false)`
    /// when the room (or just the source) is already gone, which is the
    /// normal case when the room outlived a play's teardown race.
    pub(crate) async fn remove_broadcast_input(
        &self,
        conf_id: &ConferenceId,
        source_id: &LegId,
    ) -> Result<bool> {
        let Some(mixer) = self.conferences.get(conf_id).map(|s| s.mixer.clone()) else {
            return Ok(false);
        };
        match mixer.remove_participant(source_id).await {
            Ok(_) => {
                // Forensics (2026-12-06 pitch-shifted broadcast render): the
                // counters expose the broadcast slot's consumption — late /
                // overflow / missing ticks here point at pacing or clock
                // anomalies while it was in the mix.
                let stats = mixer.stats();
                debug!(
                    conf_id = %conf_id.0,
                    leg_id = %source_id,
                    missing_leg_ticks = stats.missing_leg_ticks,
                    late_frames = stats.late_frames,
                    overflow_frames = stats.overflow_frames,
                    output_overflow_frames = stats.output_overflow_frames,
                    producer_reanchors = stats.producer_reanchors,
                    "Broadcast removed — conference mixer counters"
                );
                Ok(true)
            }
            Err(error) => {
                debug!(
                    conf_id = %conf_id.0,
                    leg_id = %source_id,
                    %error,
                    "Broadcast input already gone from the conference mixer"
                );
                Ok(false)
            }
        }
    }

    /// Get participant channels for audio streaming (input only)
    pub async fn get_participant_channels(&self, leg_id: &LegId) -> Option<ParticipantChannels> {
        self.leg_attachments
            .get(leg_id)
            .map(|a| ParticipantChannels::new(a.input_tx.clone()))
    }

    /// Sample rate of a room's mix bus, `None` when the room does not exist.
    /// The DashMap shard guard is dropped before returning (no await here).
    pub fn conference_sample_rate(&self, conf_id: &ConferenceId) -> Option<u32> {
        self.conferences
            .get(conf_id)
            .map(|state| state.mixer.sample_rate())
    }

    /// Get participant output receiver for mixed audio (to participant)
    /// Returns the output_rx for a leg, removing it from internal storage.
    /// Caller is responsible for polling this receiver to receive mixed audio.
    pub async fn take_participant_output_rx(
        &self,
        leg_id: &LegId,
    ) -> Option<mpsc::Receiver<AudioFrame>> {
        self.leg_attachments
            .get_mut(leg_id)
            .and_then(|mut a| a.output_rx.take())
    }

    /// List all conferences
    pub async fn list_conferences(&self) -> Vec<ConferenceId> {
        self.conferences.iter().map(|r| r.key().clone()).collect()
    }

    /// List all conferences with full details
    pub async fn list_conferences_detail(&self) -> Vec<ConferenceRoom> {
        self.conferences.iter().map(|r| r.value().room.clone()).collect()
    }

    /// Get conference statistics
    pub async fn get_conference_stats(&self, conf_id: &ConferenceId) -> Result<ConferenceStats> {
        let state = self
            .conferences
            .get(conf_id)
            .ok_or_else(|| anyhow!("Conference {} not found", conf_id.0))?;
        let conference = &state.room;

        Ok(ConferenceStats {
            conference_id: conf_id.0.clone(),
            participant_count: conference.participant_count(),
            muted_count: conference.participants.values().filter(|p| p.muted).count(),
            duration: conference.created_at.elapsed(),
        })
    }

    /// Remove a leg from any conference (called when leg hangs up).
    /// Triggers auto-destroy if too few participants remain.
    pub async fn remove_leg_from_all(&self, leg_id: &LegId) -> Result<()> {
        let conf_id = self.leg_to_conference.get(leg_id).map(|v| v.clone());

        if let Some(conf_id) = conf_id {
            let _ = self.remove_participant(&conf_id, leg_id).await;
        }

        Ok(())
    }

    /// Host ends the entire conference for all participants.
    /// Validates that the caller is the host before destroying.
    pub async fn end_by_host(
        &self,
        conf_id: &ConferenceId,
        host_leg_id: &LegId,
    ) -> Result<Vec<LegId>> {
        let (is_host, participant_ids) = {
            let state = self
                .conferences
                .get(conf_id)
                .ok_or_else(|| anyhow!("Conference {} not found", conf_id.0))?;
            (state.room.is_host(host_leg_id), state.room.participant_ids())
        };

        if !is_host {
            return Err(anyhow!(
                "Leg {} is not the host of conference {}",
                host_leg_id,
                conf_id.0
            ));
        }

        let removed_count = participant_ids.len();
        self.destroy_conference(conf_id).await?;
        info!(
            conf_id = %conf_id.0,
            host_leg_id = %host_leg_id,
            removed_count,
            "Host ended conference"
        );
        Ok(participant_ids)
    }
}

impl Default for ConferenceManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Conference statistics
#[derive(Debug, Clone)]
pub struct ConferenceStats {
    pub conference_id: String,
    pub participant_count: usize,
    pub muted_count: usize,
    pub duration: std::time::Duration,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_conference_manager_creation() {
        let manager = ConferenceManager::new();
        let conferences = manager.list_conferences().await;
        assert!(conferences.is_empty());
    }

    #[tokio::test]
    async fn test_create_destroy_conference() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-conf");

        let conf = manager
            .create_conference(conf_id.clone(), Some(10))
            .await
            .unwrap();
        assert_eq!(conf.participant_count(), 0);

        manager.destroy_conference(&conf_id).await.unwrap();
        assert!(manager.get_conference(&conf_id).await.is_none());
    }

    #[tokio::test]
    async fn test_add_remove_participant_with_audio() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-conf");

        manager
            .create_conference(conf_id.clone(), None)
            .await
            .unwrap();

        let leg_id = LegId::new("leg1");
        let channels = manager
            .add_participant(&conf_id, leg_id.clone())
            .await
            .unwrap();

        // Test sending audio
        let frame = crate::media::conference_mixer::AudioFrame::new(vec![1000i16; 160], 8000);
        channels.input_tx.send(frame).await.unwrap();

        manager.remove_participant(&conf_id, &leg_id).await.unwrap();

        let conf = manager.get_conference(&conf_id).await.unwrap();
        assert_eq!(conf.participant_count(), 0);

        manager.destroy_conference(&conf_id).await.unwrap();
    }

    #[tokio::test]
    async fn test_mute_unmute() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-conf");

        manager
            .create_conference(conf_id.clone(), None)
            .await
            .unwrap();

        let leg_id = LegId::new("leg1");
        manager
            .add_participant(&conf_id, leg_id.clone())
            .await
            .unwrap();

        manager.mute_participant(&conf_id, &leg_id).await.unwrap();

        let conf = manager.get_conference(&conf_id).await.unwrap();
        let participant = conf.participants.get(&leg_id).unwrap();
        assert!(participant.muted);

        manager.unmute_participant(&conf_id, &leg_id).await.unwrap();

        let conf = manager.get_conference(&conf_id).await.unwrap();
        let participant = conf.participants.get(&leg_id).unwrap();
        assert!(!participant.muted);

        manager.destroy_conference(&conf_id).await.unwrap();
    }

    #[tokio::test]
    async fn test_max_participants_limit() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-conf-max");

        // Create conference with max 2 participants
        manager
            .create_conference(conf_id.clone(), Some(2))
            .await
            .unwrap();

        let leg1 = LegId::new("leg1");
        let leg2 = LegId::new("leg2");
        let leg3 = LegId::new("leg3");

        // Add first two participants (should succeed)
        manager.add_participant(&conf_id, leg1).await.unwrap();
        manager.add_participant(&conf_id, leg2).await.unwrap();

        // Add third participant (should fail due to limit)
        let result = manager.add_participant(&conf_id, leg3).await;
        assert!(
            result.is_err(),
            "Should fail when exceeding max participants"
        );

        manager.destroy_conference(&conf_id).await.unwrap();
    }

    #[tokio::test]
    async fn test_duplicate_participant() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-conf-dup");

        manager
            .create_conference(conf_id.clone(), None)
            .await
            .unwrap();

        let leg_id = LegId::new("leg1");

        // Add participant first time
        manager
            .add_participant(&conf_id, leg_id.clone())
            .await
            .unwrap();

        // Add same participant again (should return error)
        assert!(
            manager
                .add_participant(&conf_id, leg_id.clone())
                .await
                .is_err()
        );

        let conf = manager.get_conference(&conf_id).await.unwrap();
        assert_eq!(conf.participant_count(), 1);

        manager.destroy_conference(&conf_id).await.unwrap();
    }

    #[tokio::test]
    async fn test_conference_stats() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-conf-stats");

        manager
            .create_conference(conf_id.clone(), None)
            .await
            .unwrap();

        let leg1 = LegId::new("leg1");
        let leg2 = LegId::new("leg2");

        manager
            .add_participant(&conf_id, leg1.clone())
            .await
            .unwrap();
        manager
            .add_participant(&conf_id, leg2.clone())
            .await
            .unwrap();
        manager.mute_participant(&conf_id, &leg1).await.unwrap();

        let stats = manager.get_conference_stats(&conf_id).await.unwrap();
        assert_eq!(stats.participant_count, 2);
        assert_eq!(stats.muted_count, 1);
        assert_eq!(stats.conference_id, "test-conf-stats");

        manager.destroy_conference(&conf_id).await.unwrap();
    }

    #[tokio::test]
    async fn test_list_conferences() {
        let manager = ConferenceManager::new();

        let conf1 = ConferenceId::from("conf1");
        let conf2 = ConferenceId::from("conf2");

        manager
            .create_conference(conf1.clone(), None)
            .await
            .unwrap();
        manager
            .create_conference(conf2.clone(), None)
            .await
            .unwrap();

        let conferences = manager.list_conferences().await;
        assert_eq!(conferences.len(), 2);
        assert!(conferences.contains(&conf1));
        assert!(conferences.contains(&conf2));

        manager.destroy_conference(&conf1).await.unwrap();
        manager.destroy_conference(&conf2).await.unwrap();
    }

    #[tokio::test]
    async fn test_remove_leg_from_all() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-conf-remove-all");

        manager
            .create_conference(conf_id.clone(), None)
            .await
            .unwrap();

        let leg_id = LegId::new("leg1");
        manager
            .add_participant(&conf_id, leg_id.clone())
            .await
            .unwrap();

        // Remove from all conferences
        manager.remove_leg_from_all(&leg_id).await.unwrap();

        let conf = manager.get_conference(&conf_id).await.unwrap();
        assert_eq!(conf.participant_count(), 0);

        manager.destroy_conference(&conf_id).await.unwrap();
    }

    #[tokio::test]
    async fn test_concurrent_participants() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-conf-concurrent");

        manager
            .create_conference(conf_id.clone(), None)
            .await
            .unwrap();

        // Add multiple participants concurrently
        let mut handles = vec![];
        for i in 0..5 {
            let manager = manager.clone();
            let conf_id = conf_id.clone();
            let handle = crate::utils::spawn(async move {
                let leg_id = LegId::new(format!("leg{}", i));
                manager.add_participant(&conf_id, leg_id).await.unwrap();
            });
            handles.push(handle);
        }

        // Wait for all to complete
        for handle in handles {
            handle.await.unwrap();
        }

        let conf = manager.get_conference(&conf_id).await.unwrap();
        assert_eq!(conf.participant_count(), 5);

        manager.destroy_conference(&conf_id).await.unwrap();
    }

    #[tokio::test]
    async fn test_get_conference_for_leg() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-conf-lookup");

        manager
            .create_conference(conf_id.clone(), None)
            .await
            .unwrap();

        let leg_id = LegId::new("leg1");
        manager
            .add_participant(&conf_id, leg_id.clone())
            .await
            .unwrap();

        let found_conf = manager.get_conference_id_for_leg(&leg_id).await;
        assert!(found_conf.is_some());
        assert_eq!(found_conf.unwrap().0, "test-conf-lookup");

        // Non-existent leg
        let not_found = manager
            .get_conference_id_for_leg(&LegId::new("nonexistent"))
            .await;
        assert!(not_found.is_none());

        manager.destroy_conference(&conf_id).await.unwrap();
    }

    #[tokio::test]
    async fn test_cross_conference_isolation() {
        let manager = ConferenceManager::new();
        let conf1 = ConferenceId::from("conf1");
        let conf2 = ConferenceId::from("conf2");

        manager
            .create_conference(conf1.clone(), None)
            .await
            .unwrap();
        manager
            .create_conference(conf2.clone(), None)
            .await
            .unwrap();

        let leg = LegId::new("shared-leg");

        // Add to first conference
        manager.add_participant(&conf1, leg.clone()).await.unwrap();

        // Try to add to second conference (should fail)
        let result = manager.add_participant(&conf2, leg.clone()).await;
        assert!(
            result.is_err(),
            "Leg should not be able to join multiple conferences"
        );

        manager.destroy_conference(&conf1).await.unwrap();
        manager.destroy_conference(&conf2).await.unwrap();
    }

    #[tokio::test]
    async fn test_list_conferences_detail() {
        let manager = ConferenceManager::new();

        let conf1 = ConferenceId::from("detail-conf1");
        let conf2 = ConferenceId::from("detail-conf2");

        manager
            .create_conference(conf1.clone(), Some(5))
            .await
            .unwrap();
        manager
            .create_conference(conf2.clone(), None)
            .await
            .unwrap();

        manager
            .add_participant(&conf1, LegId::new("leg-a"))
            .await
            .unwrap();
        manager
            .add_participant(&conf1, LegId::new("leg-b"))
            .await
            .unwrap();

        let details = manager.list_conferences_detail().await;
        assert_eq!(details.len(), 2);

        let conf1_detail = details.iter().find(|c| c.id == conf1).unwrap();
        assert_eq!(conf1_detail.participant_count(), 2);
        assert_eq!(conf1_detail.max_participants, Some(5));

        let conf2_detail = details.iter().find(|c| c.id == conf2).unwrap();
        assert_eq!(conf2_detail.participant_count(), 0);

        manager.destroy_conference(&conf1).await.unwrap();
        manager.destroy_conference(&conf2).await.unwrap();
    }

    #[tokio::test]
    async fn test_mute_all_participants() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-mute-all");

        manager
            .create_conference(conf_id.clone(), None)
            .await
            .unwrap();

        let leg1 = LegId::new("leg1");
        let leg2 = LegId::new("leg2");
        let leg3 = LegId::new("leg3");

        manager
            .add_participant(&conf_id, leg1.clone())
            .await
            .unwrap();
        manager
            .add_participant(&conf_id, leg2.clone())
            .await
            .unwrap();
        manager
            .add_participant(&conf_id, leg3.clone())
            .await
            .unwrap();

        manager.mute_participant(&conf_id, &leg1).await.unwrap();

        // Mute all remaining unmuted participants
        let conf = manager.get_conference(&conf_id).await.unwrap();
        for (lid, p) in &conf.participants {
            if !p.muted {
                manager.mute_participant(&conf_id, lid).await.unwrap();
            }
        }

        let conf = manager.get_conference(&conf_id).await.unwrap();
        assert_eq!(conf.participants.values().filter(|p| p.muted).count(), 3);

        manager.destroy_conference(&conf_id).await.unwrap();
    }

    #[tokio::test]
    async fn test_host_role_and_end_by_host() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-host");

        let host_leg = LegId::new("agent-b");
        manager
            .create_conference_ex(conf_id.clone(), None, Some(host_leg.clone()), None)
            .await
            .unwrap();

        let leg_a = LegId::new("customer-a");
        let leg_c = LegId::new("expert-c");

        manager
            .add_participant(&conf_id, leg_a.clone())
            .await
            .unwrap();
        manager
            .add_participant_ex(&conf_id, host_leg.clone(), ParticipantRole::Host)
            .await
            .unwrap();
        manager
            .add_participant(&conf_id, leg_c.clone())
            .await
            .unwrap();

        let conf = manager.get_conference(&conf_id).await.unwrap();
        assert_eq!(conf.participant_count(), 3);
        assert!(conf.is_host(&host_leg));
        assert!(!conf.is_host(&leg_a));

        // Non-host cannot end
        let result = manager.end_by_host(&conf_id, &leg_a).await;
        assert!(result.is_err());

        // Host ends conference
        let removed = manager.end_by_host(&conf_id, &host_leg).await.unwrap();
        assert_eq!(removed.len(), 3);

        assert!(manager.get_conference(&conf_id).await.is_none());
    }

    #[tokio::test]
    async fn test_auto_destroy_on_last_participant() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-auto-destroy");

        manager
            .create_conference(conf_id.clone(), None)
            .await
            .unwrap();

        let leg_a = LegId::new("leg-a");
        let leg_b = LegId::new("leg-b");
        let leg_c = LegId::new("leg-c");

        manager
            .add_participant(&conf_id, leg_a.clone())
            .await
            .unwrap();
        manager
            .add_participant(&conf_id, leg_b.clone())
            .await
            .unwrap();
        manager
            .add_participant(&conf_id, leg_c.clone())
            .await
            .unwrap();

        assert_eq!(
            manager
                .get_conference(&conf_id)
                .await
                .unwrap()
                .participant_count(),
            3
        );

        // Remove leg_a -> 2 remain, conference stays
        let remaining = manager.remove_participant(&conf_id, &leg_a).await.unwrap();
        assert_eq!(remaining, 2);
        assert!(manager.get_conference(&conf_id).await.is_some());

        // Remove leg_b -> 1 remain (C still in conference), stays alive
        let remaining = manager.remove_participant(&conf_id, &leg_b).await.unwrap();
        assert_eq!(remaining, 1);
        assert!(
            manager.get_conference(&conf_id).await.is_some(),
            "Conference should stay alive with 1 participant remaining"
        );

        // Remove leg_c -> 0 remain, auto-destroy
        let remaining = manager.remove_participant(&conf_id, &leg_c).await.unwrap();
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn test_auto_destroy_on_all_leave() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-all-leave");

        manager
            .create_conference(conf_id.clone(), None)
            .await
            .unwrap();

        let leg_a = LegId::new("leg-a");
        manager
            .add_participant(&conf_id, leg_a.clone())
            .await
            .unwrap();

        // Remove the only participant -> auto-destroy
        let remaining = manager.remove_participant(&conf_id, &leg_a).await.unwrap();
        assert_eq!(remaining, 0);

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert!(manager.get_conference(&conf_id).await.is_none());
    }

    #[tokio::test]
    async fn test_conference_timeout_auto_destroy() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-timeout");

        // Create with 1 second timeout
        manager
            .create_conference_ex(conf_id.clone(), None, None, Some(1))
            .await
            .unwrap();

        let leg_a = LegId::new("leg-a");
        manager
            .add_participant(&conf_id, leg_a.clone())
            .await
            .unwrap();

        assert!(manager.get_conference(&conf_id).await.is_some());

        // Wait for timeout
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        assert!(
            manager.get_conference(&conf_id).await.is_none(),
            "Conference should be auto-destroyed after timeout"
        );
    }

    #[tokio::test]
    async fn test_empty_room_watchdog_destroys_never_joined_room() {
        let manager = ConferenceManager::new().with_empty_room_grace_secs(1);
        let conf_id = ConferenceId::from("test-empty-watchdog");

        manager.create_conference(conf_id.clone(), None).await.unwrap();
        assert!(manager.get_conference(&conf_id).await.is_some());

        // Grace elapses with zero participants -> destroyed (mixer cleaned up).
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        assert!(
            manager.get_conference(&conf_id).await.is_none(),
            "Never-joined room must be auto-destroyed by the watchdog"
        );
        let (rooms, legs, attachments) = manager.dashmap_sizes();
        assert_eq!((rooms, legs, attachments), (0, 0, 0), "no leaked state");
    }

    #[tokio::test]
    async fn test_empty_room_watchdog_spares_occupied_room() {
        let manager = ConferenceManager::new().with_empty_room_grace_secs(1);
        let conf_id = ConferenceId::from("test-watchdog-occupied");

        manager.create_conference(conf_id.clone(), None).await.unwrap();
        manager
            .add_participant(&conf_id, LegId::new("leg-a"))
            .await
            .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        assert!(
            manager.get_conference(&conf_id).await.is_some(),
            "Room with participants must survive the watchdog"
        );

        manager.destroy_conference(&conf_id).await.unwrap();
    }

    /// R3: shrunken unowned room is reaped and the survivor notified.
    #[tokio::test]
    async fn test_lone_member_watchdog_ends_shrunken_room() {
        let manager = ConferenceManager::new().with_empty_room_grace_secs(1);
        let conf_id = ConferenceId::from("test-lone-member-zombie");

        manager.create_conference(conf_id.clone(), None).await.unwrap();
        manager.add_participant(&conf_id, LegId::new("leg-a")).await.unwrap();
        manager.add_participant(&conf_id, LegId::new("leg-b")).await.unwrap();

        let (tx, mut rx) = mpsc::channel(8);
        manager.bind_participant_session(&conf_id, &LegId::new("leg-a"), tx).unwrap();
        manager.remove_participant(&conf_id, &LegId::new("leg-b")).await.unwrap();

        // Within ~2 sweeps the room must be gone and the survivor notified.
        let notified = tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                if manager.get_conference(&conf_id).await.is_none() { break; }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            rx.recv().await
        }).await.expect("lone-member room must be reaped");
        assert!(matches!(notified, Some(CallCommand::ConferenceEnded { .. })), "{notified:?}");
        let (rooms, legs, attachments) = manager.dashmap_sizes();
        assert_eq!((rooms, legs, attachments), (0, 0, 0), "no leaked state");
    }

    /// R3 protection: an owner-bound survivor is a legal lone member.
    #[tokio::test]
    async fn test_lone_member_watchdog_spares_owner_bound_room() {
        let manager = ConferenceManager::new().with_empty_room_grace_secs(1);
        let conf_id = ConferenceId::from("test-lone-member-owner");

        manager.create_conference_ex(
            conf_id.clone(), None, Some(LegId::new("leg-a")), None,
        ).await.unwrap();
        manager.add_participant(&conf_id, LegId::new("leg-a")).await.unwrap();
        manager.add_participant(&conf_id, LegId::new("leg-b")).await.unwrap();
        manager.remove_participant(&conf_id, &LegId::new("leg-b")).await.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(2300)).await;
        assert!(
            manager.get_conference(&conf_id).await.is_some(),
            "owner-bound survivor is a legal lone member"
        );
        manager.destroy_conference(&conf_id).await.unwrap();
    }

    /// R3 protection: a peak-1 room (creator waiting) is never reaped.
    #[tokio::test]
    async fn test_lone_member_watchdog_spares_waiting_creator() {
        let manager = ConferenceManager::new().with_empty_room_grace_secs(1);
        let conf_id = ConferenceId::from("test-lone-member-creator");

        manager.create_conference(conf_id.clone(), None).await.unwrap();
        manager.add_participant(&conf_id, LegId::new("focus")).await.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(2300)).await;
        assert!(
            manager.get_conference(&conf_id).await.is_some(),
            "peak-1 room is a creator waiting for joiners — protected"
        );
        manager.destroy_conference(&conf_id).await.unwrap();
    }

    #[tokio::test]
    async fn test_empty_room_watchdog_can_be_disabled() {
        let manager = ConferenceManager::new().with_empty_room_grace_secs(0);
        let conf_id = ConferenceId::from("test-watchdog-off");

        manager.create_conference(conf_id.clone(), None).await.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        assert!(
            manager.get_conference(&conf_id).await.is_some(),
            "grace=0 must disable the watchdog"
        );

        manager.destroy_conference(&conf_id).await.unwrap();
    }

    #[tokio::test]
    async fn test_empty_room_watchdog_noop_after_last_leave_destroy() {
        // Last participant leaving already auto-destroys via
        // `remove_participant`; the watchdog must be a harmless no-op then.
        let manager = ConferenceManager::new().with_empty_room_grace_secs(1);
        let conf_id = ConferenceId::from("test-watchdog-noop");

        manager.create_conference(conf_id.clone(), None).await.unwrap();
        manager
            .add_participant(&conf_id, LegId::new("leg-a"))
            .await
            .unwrap();
        manager
            .remove_participant(&conf_id, &LegId::new("leg-a"))
            .await
            .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        assert!(manager.get_conference(&conf_id).await.is_none());
        let (rooms, legs, attachments) = manager.dashmap_sizes();
        assert_eq!((rooms, legs, attachments), (0, 0, 0), "no leaked state");
    }

    #[tokio::test]
    async fn test_remove_leg_from_all_triggers_auto_destroy() {
        let manager = ConferenceManager::new();
        let conf_id = ConferenceId::from("test-remove-all-auto");

        manager
            .create_conference(conf_id.clone(), None)
            .await
            .unwrap();

        let leg_a = LegId::new("leg-a");
        let leg_b = LegId::new("leg-b");

        manager
            .add_participant(&conf_id, leg_a.clone())
            .await
            .unwrap();
        manager
            .add_participant(&conf_id, leg_b.clone())
            .await
            .unwrap();

        // Remove leg_a via remove_leg_from_all -> 1 remains (leg_b), conference stays alive
        manager.remove_leg_from_all(&leg_a).await.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert!(
            manager.get_conference(&conf_id).await.is_some(),
            "Conference should stay alive with 1 participant remaining"
        );

        // Remove leg_b -> 0 remain, auto-destroy
        manager.remove_leg_from_all(&leg_b).await.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert!(
            manager.get_conference(&conf_id).await.is_none(),
            "Conference should auto-destroy when empty"
        );
    }
    #[tokio::test]
    async fn incomplete_transfer_room_tears_down_attached_caller() {
        let manager = ConferenceManager::new();
        let room = ConferenceId::from("refer-rollback");
        let a = LegId::from("a");
        let c = LegId::from("c");
        manager.create_conference(room.clone(), Some(2)).await.unwrap();
        manager.add_participant(&room, a.clone()).await.unwrap();
        let (commands, mut events) = mpsc::channel(4);
        manager.bind_participant_session(&room, &a, commands).unwrap();
        assert!(manager.bind_transfer_owner(&room, &a, &c).is_err());
        assert_eq!(manager.get_conference(&room).await.unwrap().participant_count(), 1);
        assert!(events.try_recv().is_err(), "one participant during setup must not end the room");
        manager.destroy_conference(&room).await.unwrap();
        assert!(manager.get_conference(&room).await.is_none());
        assert!(matches!(events.try_recv().unwrap(), CallCommand::ConferenceEnded {
            conference_id,
            transfer_committed: false,
            hangup_reason: None,
        } if conference_id == room.0));
    }

    #[tokio::test]
    async fn transfer_caller_owns_teardown_in_both_departure_orders() {
        for caller_leaves in [true, false] {
            let manager = ConferenceManager::new();
            let room = ConferenceId::from("refer-owned");
            let a = LegId::from("a");
            let c = LegId::from("c");
            manager.create_conference(room.clone(), Some(2)).await.unwrap();
            let (a_commands, mut a_events) = mpsc::channel(4);
            let (c_commands, mut c_events) = mpsc::channel(4);
            manager.add_participant(&room, a.clone()).await.unwrap();
            manager.bind_participant_session(&room, &a, a_commands).unwrap();
            manager.add_participant(&room, c.clone()).await.unwrap();
            manager.bind_participant_session(&room, &c, c_commands).unwrap();
            manager.bind_transfer_owner(&room, &a, &c).unwrap();
            assert_eq!(manager.get_conference(&room).await.unwrap().host_leg_id, Some(a.clone()));
            if !caller_leaves {
                manager.remove_participant(&room, &c).await.unwrap();
                assert!(manager.get_conference(&room).await.is_some(), "owner ends its room");
                assert!(matches!(a_events.try_recv().unwrap(), CallCommand::ConferenceEnded {
                    conference_id,
                    transfer_committed: true,
                    hangup_reason: None,
                } if conference_id == room.0));
            }
            manager.remove_participant(&room, &a).await.unwrap();
            assert!(manager.get_conference(&room).await.is_none());
            if caller_leaves {
                assert!(matches!(c_events.try_recv().unwrap(), CallCommand::ConferenceEnded {
                    conference_id,
                    transfer_committed: true,
                    hangup_reason: None,
                } if conference_id == room.0));
            }
        }
    }

}
