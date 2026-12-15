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
    ) -> Result<()> {
        if mode == SupervisorMode::Listen
            && let Some(ref sup_session_id) = supervisor_session_id
            && sup_session_id != &self.id.0
        {
            return self
                .handle_cross_session_supervisor_listen(sup_session_id, target_leg)
                .await;
        }

        self.require_leg(&supervisor_leg)?;
        let resolved_target_leg = if mode == SupervisorMode::Listen {
            self.resolve_supervisor_target(&target_leg, false)?
        } else {
            self.require_leg(&target_leg)?;
            target_leg
        };
        let kind = mode.as_str();
        self.start_supervisor_bridge_pair(kind, &supervisor_leg, &resolved_target_leg)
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
    /// Falls back to "callee" then "caller".
    pub(super) fn resolve_supervisor_target(
        &self,
        target_leg: &LegId,
        skip_exact: bool,
    ) -> Result<LegId> {
        if !skip_exact && self.legs.contains_key(target_leg) {
            return Ok(target_leg.clone());
        }
        if self.legs.contains_key(&LegId::new("callee")) {
            warn!(session_id = %self.id,
                requested_leg = %target_leg,
                "Supervisor target leg not found, falling back to callee"
            );
            Ok(LegId::new("callee"))
        } else if self.legs.contains_key(&LegId::new("caller")) {
            warn!(session_id = %self.id,
                requested_leg = %target_leg,
                "Supervisor target leg not found, falling back to caller"
            );
            Ok(LegId::new("caller"))
        } else {
            Err(anyhow!("Target leg not found: {}", target_leg))
        }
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

        if kind == "listen" {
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
        if kind == "listen" {
            let conf_id_obj = crate::call::runtime::ConferenceId::from(conf_id.as_str());
            let sup_participant = self.participant_leg(supervisor_leg);
            self.server
                .conference_server
                .manager_raw()
                .mute_participant(&conf_id_obj, &sup_participant)
                .await?;
        }

        self.update_leg_state(supervisor_leg, LegState::Connected);
        Ok(())
    }

    pub(super) async fn handle_supervisor_barge(
        &mut self,
        supervisor_leg: LegId,
        target_leg: LegId,
        _supervisor_session_id: Option<String>,
    ) -> Result<()> {
        self.require_leg(&supervisor_leg)?;
        self.require_leg(&target_leg)?;

        let conf_id = format!("supervisor-{}-barge", self.id.0);
        self.ensure_conference(&conf_id, Some(3)).await?;

        let leg_ids: Vec<LegId> = self.legs.keys().cloned().collect();

        for leg_id in &leg_ids {
            self.try_start_and_store_bridge(&conf_id, leg_id, "barge conference media bridge")
                .await?;
        }

        self.update_leg_state(&supervisor_leg, LegState::Connected);
        info!(session_id = %self.id,
            supervisor = %supervisor_leg,
            target = %target_leg,
            "Supervisor barge mode activated via conference bridge"
        );
        Ok(())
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
        self.ensure_conference(&conf_id, Some(3)).await?;

        // Mirror barge: bridge EVERY active media leg of the target session
        // into the supervisor mixer. Bridging only one leg unbridges the
        // session's P2P MediaBridge, orphaning the other leg (breaking call
        // audio) and starving the mixer of that leg's uplink.
        let mut leg_ids: Vec<LegId> = self
            .legs
            .iter()
            .filter(|(id, leg)| leg.state != LegState::Ended && self.media_leg(id).is_some())
            .map(|(id, _)| id.clone())
            .collect();
        if leg_ids.is_empty() {
            leg_ids.push(resolved_target_leg);
        }
        for leg_id in &leg_ids {
            self.try_start_and_store_bridge(
                &conf_id,
                leg_id,
                "supervisor conference media bridge",
            )
            .await?;
        }

        self.forward_command(
            supervisor_session_id,
            CallCommand::JoinMixer {
                mixer_id: conf_id.clone(),
                muted: true,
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
            // leg — resolve it to the real agent leg ("callee" then "caller"
            // fallback), mirroring the cross-session listen path.
            let target_is_session_id = target_leg.0 == self.id.0;
            let agent_leg = self.resolve_supervisor_target(&target_leg, target_is_session_id)?;
            let customer_leg = if agent_leg == LegId::new("caller") {
                LegId::new("callee")
            } else {
                LegId::new("caller")
            };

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
            self.conference_bridge.conf_id = Some(conf_id);
            // Kick the agent leg: mark it ended and queue the SIP BYE so the
            // agent softphone actually clears (merely flipping the leg state
            // leaves the remote party up). The takeover flag keeps the
            // B-leg-disconnect cascade from hanging up the customer.
            self.meta.supervisor_takeover_active = true;
            self.update_leg_state(&agent_leg, LegState::Ended);
            self.queue_leg_bye(&agent_leg);
            info!(session_id = %self.id, supervisor_session = %sup_session, agent = %agent_leg, customer = %customer_leg, "Supervisor takeover (cross-session) activated");
            return Ok(());
        }

        self.require_leg(&supervisor_leg)?;
        self.require_leg(&target_leg)?;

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

        self.update_leg_state(&target_leg, LegState::Ended);
        self.meta.supervisor_takeover_active = true;
        self.queue_leg_bye(&target_leg);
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
