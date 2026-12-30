use super::SipSession;
use crate::call::domain::{CallCommand, LegId, LegState};
use crate::call::runtime::BridgeConfig;
use anyhow::{Result, anyhow};
use tracing::{error, info, warn};

/// Monitor flavor sharing one conference-bridge flow (barge/takeover differ).
#[derive(PartialEq)]
pub(crate) enum SupervisorMode {
    Listen,
    Whisper,
}

impl SupervisorMode {
    fn as_str(self) -> &'static str {
        match self {
            SupervisorMode::Listen => "listen",
            SupervisorMode::Whisper => "whisper",
        }
    }
}

impl SipSession {
    pub(super) async fn handle_supervisor_monitor(
        &mut self,
        mode: SupervisorMode,
        supervisor_leg: LegId,
        target_leg: LegId,
        supervisor_session_id: Option<String>,
        agent_leg: Option<String>,
    ) -> Result<()> {
        if let Some(ref sup_session_id) = supervisor_session_id
            && sup_session_id != &self.id.0
        {
            return match mode {
                SupervisorMode::Listen => {
                    self.handle_cross_session_supervisor_listen(sup_session_id, target_leg)
                        .await
                }
                // Whisper mirrors listen cross-session: the supervisor leg
                // lives in another session, so the target session bridges its
                // own legs and asks the supervisor session to join.
                SupervisorMode::Whisper => {
                    self.handle_cross_session_supervisor_whisper(
                        sup_session_id,
                        target_leg,
                        agent_leg,
                    )
                    .await
                }
            };
        }

        self.require_leg(&supervisor_leg)?;
        let resolved_target_leg = if mode == SupervisorMode::Listen {
            self.resolve_supervisor_target(&target_leg, false)?
        } else {
            // Whisper: the agent leg. An explicit `agent_leg` wins when the
            // target session actually has that leg; otherwise the command's
            // target leg is the agent.
            match agent_leg.as_deref() {
                Some(name @ ("caller" | "callee"))
                    if self.legs.contains_key(&LegId::new(name)) =>
                {
                    LegId::new(name)
                }
                _ => {
                    self.require_leg(&target_leg)?;
                    target_leg
                }
            }
        };
        let kind = mode.as_str();
        self.start_supervisor_bridge_pair(
            kind,
            &supervisor_leg,
            &resolved_target_leg,
        )
        .await?;
        info!(session_id = %self.id,
            supervisor = %supervisor_leg,
            target = %resolved_target_leg,
            "Supervisor {kind} mode activated via conference bridge"
        );
        Ok(())
    }

    /// Resolve a supervisor target leg, optionally skipping the exact match
    /// (used by cross-session listen where the target_leg may be a session id).
    ///
    /// Only legs carrying a live dialog qualify: the dial-tracking placeholder
    /// "callee" entry created for outbound dials has none (the actual B-leg is
    /// UUID-named until a parallel-fork winner is renamed), and supervisor
    /// actions hang off the dialog — listen/whisper only need the name for
    /// routing, but takeover BYEs through it. Preference order: the exact
    /// match, the named "callee" leg, any other UUID-named leg with a dialog
    /// (the dial-out B-leg, deterministic order), the named "caller" leg.
    pub(super) fn resolve_supervisor_target(
        &self,
        target_leg: &LegId,
        skip_exact: bool,
    ) -> Result<LegId> {
        let live = |leg: &LegId| self.legs.get_dialog(leg).is_some();
        if !skip_exact && self.legs.contains_key(target_leg) && live(target_leg) {
            return Ok(target_leg.clone());
        }
        let named = |name: &str| {
            let leg = LegId::new(name);
            live(&leg).then_some(leg)
        };
        if let Some(leg) = named("callee") {
            warn!(session_id = %self.id,
                requested_leg = %target_leg,
                "Supervisor target leg not found, falling back to callee"
            );
            return Ok(leg);
        }
        let mut others: Vec<LegId> = self
            .legs
            .iter()
            .filter(|(id, _)| {
                let name = id.as_str();
                name != "caller" && name != "callee" && live(id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        others.sort_by(|a, b| a.0.cmp(&b.0));
        if let Some(leg) = others.into_iter().next() {
            warn!(session_id = %self.id,
                requested_leg = %target_leg,
                resolved_leg = %leg,
                "Supervisor target leg not found, falling back to the live dial-out leg"
            );
            return Ok(leg);
        }
        if let Some(leg) = named("caller") {
            warn!(session_id = %self.id,
                requested_leg = %target_leg,
                "Supervisor target leg not found, falling back to caller"
            );
            return Ok(leg);
        }
        Err(anyhow!("Target leg not found: {}", target_leg))
    }

    /// Common body for listen/whisper: ensure conference, bridge legs,
    /// store conf_id and update supervisor leg state.
    async fn start_supervisor_bridge_pair(
        &mut self,
        kind: &str,
        supervisor_leg: &LegId,
        target_leg: &LegId,
    ) -> Result<()> {
        let conf_id = format!("supervisor-{}-{}", self.id.0, kind);
        self.ensure_conference(&conf_id, Some(3)).await?;

        if kind == "listen" || kind == "whisper" {
            // Mirror barge: bridge every active media leg so unbridging the
            // P2P MediaBridge does not orphan the peer leg.
            let mut leg_ids: Vec<LegId> = self
                .legs
                .iter()
                .filter(|(id, leg)| {
                    *id != supervisor_leg
                        && leg.state != LegState::Ended
                        && self.media_leg(id).is_some()
                })
                .map(|(id, _)| id.clone())
                .collect();
            if leg_ids.is_empty() {
                leg_ids.push(target_leg.clone());
            }
            for leg_id in &leg_ids {
                self.try_start_and_store_bridge(
                    &conf_id,
                    leg_id,
                    "supervisor conference media bridge",
                )
                .await?;
            }
            let conf_id_obj = crate::call::runtime::ConferenceId::from(conf_id.as_str());
            let sup_participant = self.participant_leg(supervisor_leg);
            if kind == "listen" {
                self.server
                    .conference_server
                    .manager_raw()
                    .mute_participant(&conf_id_obj, &sup_participant)
                    .await?;
            } else {
                // Whisper: the supervisor is audible to the agent target only
                // — every other bridged leg keeps hearing the mix but is
                // isolated from the supervisor's uplink. The supervisor stays
                // unmuted (a prior listen's mute must lift, and switching
                // rooms re-registers the participant anyway).
                let manager = self.server.conference_server.manager_raw();
                manager
                    .unmute_participant(&conf_id_obj, &sup_participant)
                    .await?;
                for leg_id in &leg_ids {
                    if leg_id == target_leg {
                        continue;
                    }
                    manager
                        .set_route_gain(
                            &conf_id_obj,
                            &sup_participant,
                            &self.participant_leg(leg_id),
                            0.0,
                        )
                        .await?;
                }
            }
        } else {
            self.try_start_and_store_bridge(
                &conf_id,
                target_leg,
                "supervisor conference media bridge",
            )
            .await?;
        }
        self.try_start_and_store_bridge(
            &conf_id,
            supervisor_leg,
            "supervisor conference media bridge",
        )
        .await?;
        self.update_leg_state(supervisor_leg, LegState::Connected);
        Ok(())
    }

    pub(super) async fn handle_supervisor_barge(
        &mut self,
        supervisor_leg: LegId,
        target_leg: LegId,
        supervisor_session_id: Option<String>,
    ) -> Result<()> {
        if let Some(ref sup_session_id) = supervisor_session_id
            && sup_session_id != &self.id.0
        {
            return self
                .handle_cross_session_supervisor_barge(sup_session_id, target_leg)
                .await;
        }

        self.require_leg(&supervisor_leg)?;
        self.require_leg(&target_leg)?;

        let conf_id = format!("supervisor-{}-barge", self.id.0);
        self.ensure_conference(&conf_id, Some(3)).await?;

        let leg_ids: Vec<LegId> = self.legs.keys().cloned().collect();

        for leg_id in &leg_ids {
            self.try_start_and_store_bridge(&conf_id, leg_id, "barge conference media bridge")
                .await?;
        }

        // A prior listen muted the supervisor's uplink — barge is a fully
        // audible join, so lift it (the participant was re-registered in this
        // room already, unmute is a no-op otherwise).
        let conf_id_obj = crate::call::runtime::ConferenceId::from(conf_id.as_str());
        let sup_participant = self.participant_leg(&supervisor_leg);
        self.server
            .conference_server
            .manager_raw()
            .unmute_participant(&conf_id_obj, &sup_participant)
            .await?;

        self.update_leg_state(&supervisor_leg, LegState::Connected);
        info!(session_id = %self.id,
            supervisor = %supervisor_leg,
            target = %target_leg,
            "Supervisor barge mode activated via conference bridge"
        );
        Ok(())
    }

    /// Bridge every active media leg of this (target) session into a
    /// supervisor conference room and return the participant legs that were
    /// bridged. Shared by the cross-session listen/whisper/barge flows:
    /// bridging only one leg unbridges the session's P2P MediaBridge,
    /// orphaning the other leg (breaking call audio) and starving the mixer
    /// of that leg's uplink.
    async fn bridge_legs_for_cross_session_supervisor(
        &mut self,
        conf_id: &str,
        fallback_leg: &LegId,
    ) -> Result<Vec<LegId>> {
        // Room for every target-session leg plus the supervisor joiner: a
        // consult/transfer target session can hold three live legs, and a
        // three-participant cap would fail the supervisor's join at the
        // room.
        self.ensure_conference(conf_id, Some(4)).await?;
        let mut leg_ids: Vec<LegId> = self
            .legs
            .iter()
            .filter(|(id, leg)| leg.state != LegState::Ended && self.media_leg(id).is_some())
            .map(|(id, _)| id.clone())
            .collect();
        if leg_ids.is_empty() {
            leg_ids.push(fallback_leg.clone());
        }
        for leg_id in &leg_ids {
            self.try_start_and_store_bridge(
                conf_id,
                leg_id,
                "supervisor conference media bridge",
            )
            .await?;
        }
        Ok(leg_ids)
    }

    pub(super) async fn handle_cross_session_supervisor_listen(
        &mut self,
        supervisor_session_id: &str,
        target_leg: LegId,
    ) -> Result<()> {
        // Ignore a target_leg that matches the session ID itself (this can happen
        // when the caller passes the session ID as the target leg) and prefer the
        // real "callee" or "caller" leg instead.
        let target_is_session_id = target_leg.0 == self.id.0;
        let resolved_target_leg =
            self.resolve_supervisor_target(&target_leg, target_is_session_id)?;

        let conf_id = format!("supervisor-{}-{}", self.id.0, supervisor_session_id);
        self.bridge_legs_for_cross_session_supervisor(&conf_id, &resolved_target_leg)
            .await?;

        self.forward_command(
            supervisor_session_id,
            CallCommand::JoinMixer {
                mixer_id: conf_id.clone(),
                muted: true,
                hide_from: None,
            },
            "notify supervisor session",
        )?;

        info!(session_id = %self.id,
            supervisor_session = %supervisor_session_id,
            conf_id = %conf_id,
            "Cross-session supervisor listen activated via conference"
        );
        Ok(())
    }

    /// Cross-session whisper: the supervisor session joins the target
    /// session's conference unmuted, isolated from every leg except the
    /// agent leg (`agent_leg`, resolved callee-first like listen when
    /// absent). The agent hears the supervisor; the customer does not; the
    /// supervisor hears both.
    pub(super) async fn handle_cross_session_supervisor_whisper(
        &mut self,
        supervisor_session_id: &str,
        target_leg: LegId,
        agent_leg: Option<String>,
    ) -> Result<()> {
        let target_is_session_id = target_leg.0 == self.id.0;
        let resolved_target_leg =
            self.resolve_supervisor_target(&target_leg, target_is_session_id)?;
        let agent_leg = match agent_leg.as_deref() {
            Some(name @ ("caller" | "callee"))
                if self.legs.contains_key(&LegId::new(name)) =>
            {
                LegId::new(name)
            }
            _ => resolved_target_leg,
        };

        let conf_id = format!("supervisor-{}-{}", self.id.0, supervisor_session_id);
        let bridged_legs = self
            .bridge_legs_for_cross_session_supervisor(&conf_id, &agent_leg)
            .await?;

        // Every bridged leg except the agent must not hear the supervisor's
        // uplink; the supervisor itself hears the whole mix.
        let hide_from: Vec<LegId> = bridged_legs
            .iter()
            .filter(|id| **id != agent_leg)
            .map(|id| self.participant_leg(id))
            .collect();

        self.forward_command(
            supervisor_session_id,
            CallCommand::JoinMixer {
                mixer_id: conf_id.clone(),
                muted: false,
                hide_from: (!hide_from.is_empty()).then_some(hide_from),
            },
            "notify supervisor session",
        )?;

        info!(session_id = %self.id,
            supervisor_session = %supervisor_session_id,
            conf_id = %conf_id,
            agent = %agent_leg,
            "Cross-session supervisor whisper activated via conference"
        );
        Ok(())
    }

    /// Cross-session barge: the supervisor session joins the target session's
    /// conference fully audible — three-party conference where the supervisor
    /// lifts the listen mute and any whisper isolation.
    pub(super) async fn handle_cross_session_supervisor_barge(
        &mut self,
        supervisor_session_id: &str,
        target_leg: LegId,
    ) -> Result<()> {
        let target_is_session_id = target_leg.0 == self.id.0;
        let resolved_target_leg =
            self.resolve_supervisor_target(&target_leg, target_is_session_id)?;

        let conf_id = format!("supervisor-{}-{}", self.id.0, supervisor_session_id);
        self.bridge_legs_for_cross_session_supervisor(&conf_id, &resolved_target_leg)
            .await?;

        // `hide_from: None` clears any prior whisper isolation, and
        // `muted: false` unmutes a prior listen join — the result is a
        // three-way conversation.
        self.forward_command(
            supervisor_session_id,
            CallCommand::JoinMixer {
                mixer_id: conf_id.clone(),
                muted: false,
                hide_from: None,
            },
            "notify supervisor session",
        )?;

        info!(session_id = %self.id,
            supervisor_session = %supervisor_session_id,
            conf_id = %conf_id,
            "Cross-session supervisor barge activated via conference"
        );
        Ok(())
    }

    pub(super) async fn handle_supervisor_takeover(
        &mut self,
        supervisor_leg: LegId,
        target_leg: LegId,
        supervisor_session_id: Option<String>,
    ) -> Result<()> {
        // Prefer a conference bridge (same as barge) so supervisor↔customer
        // media works even when the supervisor arrived via a cross-session listen.
        if let Some(ref sup_session) = supervisor_session_id {
            // The RWI command passes the target *session id* as the target
            // leg — resolve it to the real agent leg (dialog-carrying legs
            // only: the dial-out B-leg is UUID-named, so the placeholder
            // "callee" entry must never win), mirroring the cross-session
            // listen path.
            let target_is_session_id = target_leg.0 == self.id.0;
            let agent_leg = self.resolve_supervisor_target(&target_leg, target_is_session_id)?;
            let customer_leg = if agent_leg == LegId::new("caller") {
                LegId::new("callee")
            } else {
                LegId::new("caller")
            };

            // Fail fast before any side effect (room setup, supervisor join):
            // the agent leg MUST carry a dialog to BYE. The resolution above
            // only picks dialog-carrying legs, so this normally passes — but
            // a pure check here keeps failure side-effect-free, while the
            // actual queueing happens as the final (irreversible) step.
            if self.legs.get_dialog(&agent_leg).is_none() {
                return Err(anyhow!(
                    "supervisor takeover: agent leg {} has no dialog to hang up",
                    agent_leg.0
                ));
            }

            let conf_id = format!("supervisor-{}-takeover", self.id.0);
            self.ensure_conference(&conf_id, Some(3)).await?;
            self.try_start_and_store_bridge(
                &conf_id,
                &customer_leg,
                "takeover conference media bridge",
            )
            .await?;
            // Cross-session: ask supervisor session to join the same mixer.
            if let Some(sup_handle) = self
                .server
                .active_call_registry
                .get_handle(sup_session)
                .or_else(|| {
                    self.server
                        .active_call_registry
                        .get_handle_by_call_id(sup_session)
                })
            {
                if let Err(error) = sup_handle.send_command(CallCommand::JoinMixerLeg {
                    mixer_id: conf_id.clone(),
                    leg_id: LegId::new("caller"),
                }) {
                    // Fire-and-forget here means the supervisor may never be in
                    // the conference while the takeover still proceeds — make
                    // that visible instead of silently dropping it.
                    error!(session_id = %self.id,
                        supervisor_session = %sup_session,
                        %error,
                        "Failed to ask supervisor session to join the takeover conference"
                    );
                }
            }
            // Kick the agent leg (the irreversible step, last): queue the SIP
            // BYE so the agent softphone actually clears — merely flipping
            // the leg state leaves the remote party up. The takeover flag
            // keeps the B-leg-disconnect cascade from hanging up the
            // customer. A race-lost queue here must still fail the takeover
            // loudly, never silently skip the kick.
            if !self.queue_leg_bye(&agent_leg) {
                return Err(anyhow!(
                    "supervisor takeover: agent leg {} has no dialog to hang up",
                    agent_leg.0
                ));
            }
            self.conference_bridge.conf_id = Some(conf_id);
            self.meta.supervisor_takeover_active = true;
            self.update_leg_state(&agent_leg, LegState::Ended);
            info!(session_id = %self.id, supervisor_session = %sup_session, agent = %agent_leg, customer = %customer_leg, "Supervisor takeover (cross-session) activated");
            return Ok(());
        }

        self.require_leg(&supervisor_leg)?;
        self.require_leg(&target_leg)?;

        // Same fail-fast guard as the cross-session branch: `require_leg`
        // only proves existence, not dialog liveness — and this pure check
        // keeps failure side-effect-free before any room/bridge setup.
        if self.legs.get_dialog(&target_leg).is_none() {
            return Err(anyhow!(
                "supervisor takeover: agent leg {} has no dialog to hang up",
                target_leg.0
            ));
        }

        let other_leg = if target_leg == LegId::new("caller") {
            LegId::new("callee")
        } else {
            LegId::new("caller")
        };

        let conf_id = format!("supervisor-{}-takeover", self.id.0);
        self.ensure_conference(&conf_id, Some(3)).await?;
        for leg_id in [&supervisor_leg, &other_leg] {
            self.try_start_and_store_bridge(&conf_id, leg_id, "takeover conference media bridge")
                .await?;
        }
        self.bridge = BridgeConfig::bridge(supervisor_leg.clone(), other_leg.clone());

        // The kick is the irreversible step and runs last (see the
        // cross-session branch); a race-lost queue must fail loudly.
        if !self.queue_leg_bye(&target_leg) {
            return Err(anyhow!(
                "supervisor takeover: agent leg {} has no dialog to hang up",
                target_leg.0
            ));
        }
        self.update_leg_state(&target_leg, LegState::Ended);
        self.meta.supervisor_takeover_active = true;
        self.update_leg_state(&supervisor_leg, LegState::Connected);

        info!(session_id = %self.id,
            supervisor = %supervisor_leg,
            target = %target_leg,
            other = %other_leg,
            "Supervisor takeover activated"
        );
        Ok(())
    }

    pub(super) async fn handle_supervisor_stop(&mut self, supervisor_leg: LegId) -> Result<()> {
        self.require_leg(&supervisor_leg)?;

        self.update_leg_state(&supervisor_leg, LegState::Ended);
        info!(session_id = %self.id, "Supervisor mode stopped");
        Ok(())
    }

    /// Queue a SIP BYE for a single leg (used by takeover to kick the agent)
    /// without tearing down the rest of the session — the main loop's
    /// `pending_hangup` drain sends it on its next iteration.
    fn queue_leg_bye(&mut self, leg_id: &LegId) -> bool {
        if let Some(dialog) = self.legs.get_dialog(leg_id) {
            self.pending_hangup.insert(dialog.id());
            true
        } else {
            warn!(session_id = %self.id, %leg_id, "queue_leg_bye: no dialog for leg");
            false
        }
    }
}
