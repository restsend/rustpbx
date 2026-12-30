//! Tests for the Queue application.
//!
//! Uses [`MockCallStack`] to drive a [`QueueApp`] through simulated events
//! without any SIP stack, media, or database.

#[cfg(test)]
pub(crate) mod tests {
    use crate::call::app::CallApp;
    use crate::call::app::agent_registry::AgentRegistry;
    use crate::call::app::queue::{QueueApp, QueueConfig};
    use crate::call::app::testing::MockCallStack;
    use crate::call::domain::CallCommand;
    use crate::call::{
        DialStrategy, FailureAction, Location, QueueFallbackAction, QueueHoldConfig, QueuePlan,
        VoicePrompts,
    };
    use rsipstack::sip::Uri;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Clone)]
    struct QueueLogWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for QueueLogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture_queue_logs() -> (
        QueueLogWriter,
        tracing::subscriber::DefaultGuard,
        tracing::Dispatch,
    ) {
        // With one dispatch, tracing-core caches first-callsite interest from
        // the registering thread, which may be an uncaptured parallel test.
        let interest_guard = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        let logs = QueueLogWriter(Arc::new(Mutex::new(Vec::new())));
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (logs, tracing::subscriber::set_default(subscriber), interest_guard)
    }

    fn assert_queue_log_call(logs: &QueueLogWriter, call_id: &str, messages: &[&str]) {
        let bytes = logs.0.lock().unwrap().clone();
        let text = String::from_utf8(bytes).unwrap();
        for message in messages {
            let line = text
                .lines()
                .find(|line| line.contains(message))
                .unwrap_or_else(|| panic!("Missing queue lifecycle log {message}: {text}"));
            assert!(
                line.split_whitespace().any(|field| field == format!("call_id={call_id}")),
                "Queue lifecycle log must identify its owning call: {line}"
            );
        }
    }

    /// Build a registered-agent [`Location`] for the given SIP URI.
    fn test_location(uri: &str) -> Location {
        Location {
            aor: Uri::try_from(uri).unwrap(),
            expires: 3600,
            ..Default::default()
        }
    }

    /// Build a minimal queue config with a single agent for testing.
    fn build_simple_queue_config() -> QueueConfig {
        let location = test_location("sip:agent1@example.com");

        QueueConfig {
            name: "test-queue".to_string(),
            accept_immediately: true,
            hold: Some(QueueHoldConfig {
                audio_file: Some("sounds/hold_music.wav".to_string()),
                loop_playback: true,
            }),
            fallback: Some(QueueFallbackAction::Failure(FailureAction::Hangup {
                code: Some(rsipstack::sip::StatusCode::TemporarilyUnavailable),
                reason: Some("All agents busy".to_string()),
            })),
            agents: vec![location.clone()],
            strategy: DialStrategy::Sequential(vec![location]),
            ring_timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        }
    }

    /// Build a minimal queue plan with a single agent for testing.
    fn build_simple_queue() -> QueuePlan {
        build_simple_queue_config().to_plan()
    }

    /// Build a queue config with multiple agents for sequential dialing.
    fn build_sequential_queue_config() -> QueueConfig {
        let agents: Vec<Location> = vec![
            "sip:agent1@example.com",
            "sip:agent2@example.com",
            "sip:agent3@example.com",
        ]
        .into_iter()
        .map(test_location)
        .collect();

        QueueConfig {
            name: "sequential-queue".to_string(),
            accept_immediately: true,
            hold: Some(QueueHoldConfig {
                audio_file: Some("sounds/hold_music.wav".to_string()),
                loop_playback: true,
            }),
            fallback: Some(QueueFallbackAction::Failure(FailureAction::Hangup {
                code: Some(rsipstack::sip::StatusCode::TemporarilyUnavailable),
                reason: Some("All agents busy".to_string()),
            })),
            agents: agents.clone(),
            strategy: DialStrategy::Sequential(agents),
            ring_timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        }
    }

    /// Build a queue plan with multiple agents for sequential dialing.
    fn build_sequential_queue() -> QueuePlan {
        build_sequential_queue_config().to_plan()
    }

    /// Build a queue config with parallel dialing.
    fn build_parallel_queue_config() -> QueueConfig {
        let agents: Vec<Location> = vec!["sip:agent1@example.com", "sip:agent2@example.com"]
            .into_iter()
            .map(test_location)
            .collect();

        QueueConfig {
            name: "parallel-queue".to_string(),
            accept_immediately: true,
            hold: Some(QueueHoldConfig {
                audio_file: Some("sounds/hold_music.wav".to_string()),
                loop_playback: true,
            }),
            fallback: Some(QueueFallbackAction::Failure(FailureAction::Hangup {
                code: Some(rsipstack::sip::StatusCode::TemporarilyUnavailable),
                reason: Some("All agents busy".to_string()),
            })),
            agents: agents.clone(),
            strategy: DialStrategy::Parallel(agents),
            ring_timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        }
    }

    fn queue_test_context(proxy_settings: &str) -> crate::call::app::ApplicationContext {
        let config: crate::config::Config = toml::from_str(&format!(
            "[proxy]\naddr = \"0.0.0.0\"\n{proxy_settings}"
        ))
        .unwrap();
        crate::call::app::ApplicationContext::new(
            sea_orm::DatabaseConnection::default(),
            crate::call::app::CallInfo {
                session_id: "test-session".into(),
                caller: "caller".into(),
                callee: "1000".into(),
                direction: "inbound".into(),
                started_at: chrono::Utc::now(),
                sip_headers: Default::default(),
                route_name: None,
            },
            Arc::new(config),
            reqwest::Client::new(),
        )
    }

    // ── 1. Basic queue enter with immediate answer and hold music ──

    #[tokio::test]
    async fn test_queue_basic_enter() {
        let plan = build_simple_queue();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_simple_queue_config())),
            "caller",
            "1000",
        );

        // Queue should answer on enter (accept_immediately = true)
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // Queue should start playing hold music
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 2. Queue without immediate answer ──

    #[tokio::test]
    async fn test_queue_no_immediate_answer() {
        let mut plan = build_simple_queue();
        plan.accept_immediately = false;

        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_simple_queue_config())),
            "caller",
            "1000",
        );

        // Queue should NOT answer immediately
        // It should start hold music without answering
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 3. Queue with no agents - fallback to hangup ──

    #[tokio::test]
    async fn test_queue_no_agents_fallback() {
        let mut plan = build_simple_queue();
        plan.dial_strategy = Some(DialStrategy::Sequential(vec![]));

        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_simple_queue_config())),
            "caller",
            "1000",
        );

        // Queue should detect no agents and execute fallback immediately
        // No AcceptCall is sent because there are no agents to dial
        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    // ── 3b. Queue with no agents and no fallback config - should return 486 busy ──

    #[tokio::test]
    async fn test_queue_no_agents_no_fallback_returns_busy() {
        let mut plan = build_simple_queue();
        plan.dial_strategy = Some(DialStrategy::Sequential(vec![]));
        plan.fallback = None; // No fallback configured

        let config = QueueConfig {
            name: "test-queue".to_string(),
            accept_immediately: true,
            hold: None,
            fallback: None,
            agents: vec![],
            strategy: DialStrategy::Sequential(vec![]),
            ..Default::default()
        };

        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        // Queue should detect no agents and return 486 Busy Here
        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    // ── 4. Queue fallback with play then hangup ──

    #[tokio::test]
    async fn test_queue_play_then_hangup_fallback() {
        let mut plan = build_simple_queue();
        plan.fallback = Some(QueueFallbackAction::Failure(
            FailureAction::PlayThenHangup {
                audio_file: "sounds/all_busy.wav".to_string(),
                use_early_media: false,
                status_code: rsipstack::sip::StatusCode::TemporarilyUnavailable,
                reason: Some("All agents are busy".to_string()),
            },
        ));
        plan.dial_strategy = Some(DialStrategy::Sequential(vec![]));

        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_simple_queue_config())),
            "caller",
            "1000",
        );

        // Queue detects no agents and executes fallback immediately
        // For PlayThenHangup, it currently just hangs up (play is skipped in current impl)
        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    // ── 5. Queue hold music loops ──

    #[tokio::test]
    async fn test_queue_hold_music_completes() {
        let plan = build_simple_queue();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_simple_queue_config())),
            "caller",
            "1000",
        );

        // Answer and start hold music
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        let hold_cmd = stack.next_cmd(2000).await.expect("hold music Play");
        let hold_tid = play_track_id(&hold_cmd);

        // Hold music completed with a matching track id → restarted.
        stack.audio_complete(hold_tid);
        stack
            .assert_cmd(2000, "PlayPrompt-restart", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // A completion with a foreign track id is ignored (no restart).
        stack.audio_complete("foreign-track");
        tokio::time::sleep(Duration::from_millis(50)).await;

        stack.cancel();
        let _ = stack.join().await;
    }

    #[tokio::test]
    async fn test_agent_ringing_preserves_hold_music_by_default() {
        let config = build_sequential_queue_config();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(config.to_plan(), config)),
            "caller",
            "1000",
        );

        stack
            .assert_cmd(2000, "Answer", |cmd| matches!(cmd, CallCommand::Answer { .. }))
            .await;
        let hold_cmd = stack.next_cmd(2000).await.expect("queue hold music");
        assert_eq!(play_path(&hold_cmd), "sounds/hold_music.wav");

        stack.custom("dial_next_agent", serde_json::json!({}));
        let dial_cmd = stack.next_cmd(2000).await.expect("first agent INVITE");
        let first_leg = match dial_cmd {
            CallCommand::LegAdd { leg_id, .. } => leg_id,
            other => panic!("expected agent leg, got {other:?}"),
        };

        stack.custom("agent_ringing", serde_json::json!({
            "leg_id": first_leg,
        }));
        assert!(
            stack.next_cmd(100).await.is_none(),
            "vendor default must keep the configured queue music"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    #[tokio::test]
    async fn test_agent_ringing_switches_hold_music_to_ringback_and_restores_on_retry() {
        let config = build_sequential_queue_config();
        let app = QueueApp::new(config.to_plan(), config);
        let ctx = queue_test_context("queue_agent_ringback_enabled = true\n");
        let mut stack = MockCallStack::run_with_context(Box::new(app), ctx);

        stack
            .assert_cmd(2000, "Answer", |cmd| matches!(cmd, CallCommand::Answer { .. }))
            .await;
        let hold_cmd = stack.next_cmd(2000).await.expect("queue hold music");
        assert_eq!(play_path(&hold_cmd), "sounds/hold_music.wav");

        stack.custom("dial_next_agent", serde_json::json!({}));
        let dial_cmd = stack.next_cmd(2000).await.expect("first agent INVITE");
        let first_leg = match dial_cmd {
            CallCommand::LegAdd { leg_id, .. } => leg_id,
            other => panic!("expected agent leg, got {other:?}"),
        };

        stack.custom("agent_ringing", serde_json::json!({
            "leg_id": first_leg,
        }));
        let ringback_cmd = stack.next_cmd(2000).await.expect("agent ringback");
        assert_eq!(play_path(&ringback_cmd), crate::call::DEFAULT_QUEUE_HOLD_AUDIO);
        assert!(
            matches!(&ringback_cmd, CallCommand::Play { options: Some(options), .. }
                if options.loop_playback),
            "agent ringback must loop until answer or ring timeout instead of completing into hold music"
        );

        // Repeated 180 responses for the same leg must not restart ringback.
        stack.custom("agent_ringing", serde_json::json!({
            "leg_id": first_leg,
        }));
        assert!(
            stack.next_cmd(100).await.is_none(),
            "duplicate ringing must not restart playback"
        );

        stack.custom("agent_busy", serde_json::json!({
            "leg_id": first_leg,
        }));
        let resumed_hold = stack.next_cmd(2000).await.expect("queue hold music resumes");
        assert_eq!(play_path(&resumed_hold), "sounds/hold_music.wav");
        stack
            .assert_cmd(2000, "second agent INVITE", |cmd| {
                matches!(cmd, CallCommand::LegAdd { .. })
            })
            .await;

        stack.cancel();
        let _ = stack.join().await;
    }

    #[tokio::test]
    async fn test_agent_ringing_releases_ringback_on_answer_or_timeout() {
        for answered in [true, false] {
            let config = build_sequential_queue_config();
            let app = QueueApp::new(config.to_plan(), config);
            let ctx = queue_test_context("queue_agent_ringback_enabled = true\n");
            let mut stack = MockCallStack::run_with_context(Box::new(app), ctx);

            stack
                .assert_cmd(2000, "Answer", |cmd| matches!(cmd, CallCommand::Answer { .. }))
                .await;
            let _ = stack.next_cmd(2000).await.expect("queue hold music");
            stack.custom("dial_next_agent", serde_json::json!({}));
            let leg_id = match stack.next_cmd(2000).await.expect("agent INVITE") {
                CallCommand::LegAdd { leg_id, .. } => leg_id.expect("agent leg ID"),
                other => panic!("expected agent leg, got {other:?}"),
            };
            stack.custom("agent_ringing", serde_json::json!({ "leg_id": leg_id }));
            let ringback = stack.next_cmd(2000).await.expect("agent ringback");
            assert!(matches!(&ringback, CallCommand::Play { options: Some(options), .. }
                if options.loop_playback));
            let ringback_track = play_track_id(&ringback);

            if answered {
                stack.custom("agent_connected", serde_json::json!({
                    "agent_uri": "sip:agent1@example.com", "leg_id": leg_id,
                }));
                stack
                    .assert_cmd(2000, "bridge replaces ringback", |cmd| {
                        matches!(cmd, CallCommand::Bridge { .. })
                    })
                    .await;
                stack.join().await.expect("connected queue exits");
            } else {
                stack.timeout("agent_ring_timeout");
                stack
                    .assert_cmd(2000, "cancel ringing agent", |cmd| {
                        matches!(cmd, CallCommand::LegRemove { leg_id: removed, .. } if removed == &leg_id)
                    })
                    .await;
                let hold = stack.next_cmd(2000).await.expect("hold replaces ringback");
                assert_eq!(play_path(&hold), "sounds/hold_music.wav");
                stack
                    .assert_cmd(2000, "next agent INVITE", |cmd| {
                        matches!(cmd, CallCommand::LegAdd { .. })
                    })
                    .await;
                // Replacement playback can report the old track's completion late.
                stack.audio_complete(ringback_track);
                assert!(stack.next_cmd(100).await.is_none());
                stack.cancel();
                let _ = stack.join().await;
            }
        }
    }

    #[tokio::test]
    async fn test_no_answer_prompt_can_be_disabled_without_skipping_fallback() {
        let mut config = build_simple_queue_config();
        config.voice_prompts = Some(VoicePrompts::zh());
        let app = QueueApp::new(config.to_plan(), config);
        let ctx = queue_test_context(
            "queue_transfer_prompt_enabled = false\nqueue_no_answer_prompt_enabled = false\n",
        );
        let mut stack = MockCallStack::run_with_context(Box::new(app), ctx);

        stack
            .assert_cmd(2000, "Answer", |cmd| matches!(cmd, CallCommand::Answer { .. }))
            .await;
        let _ = stack.next_cmd(2000).await.expect("queue hold music");
        stack.custom("dial_next_agent", serde_json::json!({}));
        let dial_cmd = stack.next_cmd(2000).await.expect("agent INVITE");
        let leg_id = match dial_cmd {
            CallCommand::LegAdd { leg_id, .. } => leg_id,
            other => panic!("expected agent leg, got {other:?}"),
        };
        stack.custom("agent_no_answer", serde_json::json!({ "leg_id": leg_id }));
        stack
            .assert_cmd(2000, "fallback hangup", |cmd| matches!(cmd, CallCommand::Hangup(_)))
            .await;

        stack.join().await.unwrap();
    }

    // ── 6. Remote hangup during queue ──

    #[tokio::test]
    async fn test_queue_remote_hangup() {
        let plan = build_simple_queue();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_simple_queue_config())),
            "caller",
            "1000",
        );

        // Answer and start hold music
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Remote party hangs up
        stack.remote_hangup();

        stack
            .join()
            .await
            .expect("should exit cleanly on remote hangup");
    }

    // ── 7. Queue with external agent connected event ──

    #[tokio::test]
    async fn test_queue_agent_connected_event() {
        let plan = build_simple_queue();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_simple_queue_config())),
            "caller",
            "1000",
        );

        // Answer and start hold music
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Simulate agent connected event
        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent1@example.com", "leg_id": "answered-agent"}),
        );
        stack.assert_cmd(2000, "Bridge winner", |c| {
            matches!(c, CallCommand::Bridge { leg_a, .. } if leg_a.as_str() == "caller")
        }).await;
        stack
            .assert_cmd(2000, "Resume caller", |c| {
                matches!(c, CallCommand::Unhold { leg_id } if leg_id.as_str() == "caller")
            })
            .await;

        // Should connect (app exits cleanly)
        stack
            .join()
            .await
            .expect("should exit after agent connected");
    }

    /// A registered browser Contact must not replace the answering agent identity.
    #[cfg(feature = "contact-center")]
    #[tokio::test]
    async fn test_browser_contact_preserves_answering_agent_reservation() {
        use crate::addons::cc::agent::AgentStatus;
        use crate::addons::cc::agent_registry_adapter::CcAgentRegistryAdapter;
        use std::sync::Arc;

        let cc = crate::addons::cc::CcAddonState::new();
        cc.agent_registry.register("agent1".into(), vec![], 1).await.unwrap();
        cc.agent_registry.update_status("agent1", AgentStatus::Idle).await.unwrap();
        cc.agent_registry.update_status("agent1", AgentStatus::Ringing {
            call_id: "test-session".into(), since: Instant::now(),
        }).await.unwrap();
        let registry = Arc::new(CcAgentRegistryAdapter::new(
            cc.agent_registry.clone(), cc.acd_engine.clone(), "pbx.invalid",
        ));
        let contact = "sip:browser-contact@browser.invalid;transport=WS";
        let mut config = build_simple_queue_config();
        config.hold = None;
        config.agents = vec![Location {
            aor: contact.parse().unwrap(),
            registered_aor: Some("sip:agent1@pbx.invalid".parse().unwrap()),
            registered_username: Some("agent1".into()),
            expires: 3600,
            ..Default::default()
        }];
        config.strategy = DialStrategy::Sequential(config.agents.clone());
        let queue = QueueApp::new(config.to_plan(), config)
            .with_agent_registry(registry)
            .with_call_id("test-session".into());
        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");
        stack.assert_cmd(2000, "Answer", |cmd| matches!(cmd, CallCommand::Answer { .. })).await;
        stack.custom("dial_next_agent", serde_json::json!({}));
        let dial = stack.next_cmd(2000).await.expect("agent INVITE");
        let leg_id = match dial {
            CallCommand::LegAdd { leg_id, .. } => leg_id,
            other => panic!("expected agent leg, got {other:?}"),
        };
        let pinned = stack.pinned_agent_meta.lock().unwrap().last().unwrap().0.clone();
        // Feed the SIP layer the identity actually produced by queue dispatch.
        stack.custom("agent_connected", serde_json::json!({
            "agent_uri": contact, "leg_id": leg_id, "agent_id": pinned,
        }));
        stack.assert_cmd(2000, "Bridge winner", |cmd| matches!(cmd, CallCommand::Bridge { .. })).await;
        stack.assert_cmd(2000, "Unhold caller", |cmd| matches!(cmd, CallCommand::Unhold { .. })).await;
        stack.join().await.expect("queue handoff");
        let agent = cc.agent_registry.get_agent("agent1").await.unwrap();
        assert!(matches!(agent.status, AgentStatus::Ringing { ref call_id, .. }
            if call_id == "test-session"),
            "queue must leave the answering agent bound for the connected hook, got {}", agent.status);
    }

    /// Caller cancels while the agent's phone is ringing: the queue exit must
    /// release the ringing reservation straight to Idle — NO wrapup for a call
    /// that was never answered (CC adapter release_call semantics; previously
    /// this landed in a 30 s Wrapup window).
    #[cfg(feature = "contact-center")]
    #[tokio::test]
    async fn test_caller_abandon_while_ringing_releases_agent_to_idle() {
        use crate::addons::cc::agent::AgentStatus;
        use crate::addons::cc::agent_registry_adapter::CcAgentRegistryAdapter;
        use std::sync::Arc;

        let cc = crate::addons::cc::CcAddonState::new();
        cc.agent_registry.register("agent1".into(), vec![], 1).await.unwrap();
        cc.agent_registry.update_status("agent1", AgentStatus::Idle).await.unwrap();
        let registry = Arc::new(CcAgentRegistryAdapter::new(
            cc.agent_registry.clone(), cc.acd_engine.clone(), "pbx.invalid",
        ));
        let mut config = build_simple_queue_config();
        config.hold = None;
        config.agents = vec![Location {
            aor: "sip:agent1@pbx.invalid".parse().unwrap(),
            ..Default::default()
        }];
        config.strategy = DialStrategy::Sequential(config.agents.clone());
        let queue = QueueApp::new(config.to_plan(), config)
            .with_agent_registry(registry.clone())
            .with_call_id("test-session".into());
        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");
        stack.assert_cmd(2000, "Answer", |cmd| matches!(cmd, CallCommand::Answer { .. })).await;
        stack.custom("dial_next_agent", serde_json::json!({}));
        let dial = stack.next_cmd(2000).await.expect("agent INVITE");
        let leg_id = match dial {
            CallCommand::LegAdd { leg_id, .. } => leg_id,
            other => panic!("expected agent leg, got {other:?}"),
        };

        // 180 Ringing from the agent leg binds the reservation via the
        // queue's real presence-update path (same as production). The custom
        // event is queued — give the app loop a beat to process it.
        stack.custom("agent_ringing", serde_json::json!({
            "leg_id": leg_id, "agent_uri": "sip:agent1@pbx.invalid",
            "agent_id": "agent1",
        }));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let agent = cc.agent_registry.get_agent("agent1").await.unwrap();
        assert!(
            matches!(agent.status, AgentStatus::Ringing { .. }),
            "agent must be Ringing while the leg rings, got {}", agent.status
        );

        // Caller abandons pre-answer → queue exits → phantom cleanup.
        stack.remote_hangup();
        stack.join().await.expect("queue exits on caller abandon");

        let agent = cc.agent_registry.get_agent("agent1").await.unwrap();
        assert!(
            matches!(agent.status, AgentStatus::Idle),
            "caller abandon while ringing must return the agent to Idle \
             immediately (no wrapup), got {}",
            agent.status
        );
        assert_eq!(agent.current_calls, 0, "no capacity leak");
    }

    /// Production-shape probes for the queue early-hangup review
    /// (vendor 2026-12-28): resource cleanup vs business abandonment.
    #[cfg(feature = "contact-center")]
    mod early_hangup {
        use super::*;
        use crate::addons::cc::agent_registry_adapter::CcAgentRegistryAdapter;
        use tokio_util::sync::CancellationToken;

        /// How the queue app's session command channel fails.
        enum SessionChannel {
            /// Receiver dropped: every command fails with "command channel
            /// closed" (session gone — no caller-hangup evidence by itself).
            Closed,
            /// Capacity-1 channel pre-filled with one command, receiver alive:
            /// every command fails with "command channel full" (vendor Q1).
            Full,
        }

        struct QueueRun {
            result: anyhow::Result<()>,
            tap: tokio::sync::broadcast::Receiver<crate::rwi::EventCacheEntry>,
            events: tokio::sync::mpsc::UnboundedReceiver<
                crate::addons::cc::agent_registry_adapter::SkillGroupEvent,
            >,
            metrics: Arc<crate::addons::cc::metrics::MetricsCollector>,
            /// The session's variable bag the entry records its terminal in.
            session_vars: Arc<dashmap::DashMap<String, String>>,
            /// Kept alive for `SessionChannel::Full`.
            _cmd_rx: Option<tokio::sync::mpsc::Receiver<CallCommand>>,
        }

        /// RWI events observed on the gateway tap, in arrival order:
        /// `(event_type, reason, cached_at)` — `cached_at` is the webhook
        /// `timestamp` source.
        fn drain_tap_entries(
            tap: &mut tokio::sync::broadcast::Receiver<crate::rwi::EventCacheEntry>,
        ) -> Vec<(String, Option<String>, chrono::DateTime<chrono::Utc>)> {
            let mut out = Vec::new();
            while let Ok(entry) = tap.try_recv() {
                let reason = entry
                    .event
                    .payload
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                out.push((entry.event.event_type.to_string(), reason, entry.cached_at));
            }
            out
        }

        /// Terminal RWI events on the tap as `(event_type, reason)`.
        fn drain_tap(
            tap: &mut tokio::sync::broadcast::Receiver<crate::rwi::EventCacheEntry>,
        ) -> Vec<(String, Option<String>)> {
            drain_tap_entries(tap)
                .into_iter()
                .map(|(kind, reason, _)| (kind, reason))
                .collect()
        }

        /// The `skill_group_call_abandoned` events the CC adapter translated, in
        /// arrival order: `(call_id, occurred_at)`.
        fn drain_abandoned_entries(
            events: &mut tokio::sync::mpsc::UnboundedReceiver<
                crate::addons::cc::agent_registry_adapter::SkillGroupEvent,
            >,
        ) -> Vec<(String, Option<chrono::DateTime<chrono::Utc>>)> {
            use crate::addons::cc::agent_registry_adapter::SkillGroupEvent;
            let mut out = Vec::new();
            while let Ok(event) = events.try_recv() {
                if let SkillGroupEvent::CallAbandoned {
                    call_id, occurred_at, ..
                } = event
                {
                    out.push((call_id, occurred_at));
                }
            }
            out
        }

        /// Call ids of the `skill_group_call_abandoned` events, in arrival order.
        fn drain_abandoned_events(
            events: &mut tokio::sync::mpsc::UnboundedReceiver<
                crate::addons::cc::agent_registry_adapter::SkillGroupEvent,
            >,
        ) -> Vec<String> {
            drain_abandoned_entries(events).into_iter().map(|(id, _)| id).collect()
        }

        /// Run a production-shaped QueueApp (external join, pre-reserved seat,
        /// hold music, skill group) against a failing session command channel.
        async fn run_queue_against_session(
            registry: CcAgentRegistryAdapter,
            channel: SessionChannel,
            cancel: CancellationToken,
            cancel_reason: Option<Arc<parking_lot::Mutex<Option<crate::call::app::ExitCause>>>>,
        ) -> QueueRun {
            use crate::call::app::{AppEventLoop, CallController};
            use crate::proxy::proxy_call::sip_session::SipSessionHandle;
            use crate::rwi::{RwiGateway, RwiGatewayRef};

            let gateway: RwiGatewayRef = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
            let tap = gateway.read().subscribe_events();
            let (event_tx, events) = tokio::sync::mpsc::unbounded_channel();
            let metrics = Arc::new(crate::addons::cc::metrics::MetricsCollector::new());
            let registry = Arc::new(
                registry
                    .with_skill_group_event_tx(event_tx)
                    .with_metrics(metrics.clone()),
            );

            let mut ctx = queue_test_context("");
            ctx.rwi_gateway = Some(gateway.clone());
            let session_vars = ctx.session_vars.clone();
            // `SipSession::start_queue_app` opens the entry before the app
            // starts; the harness mirrors it.
            session_vars.insert("queue_terminal".to_string(), "open".to_string());

            let mut config = build_simple_queue_config();
            // Production timing: the call was already answered upstream, so the
            // app dies starting hold music — not at the answer command.
            config.accept_immediately = false;
            config.skill_group = Some("sg-test".into());
            let queue = QueueApp::new(config.to_plan(), config)
                .with_agent_registry(registry)
                .with_call_id("test-session".into())
                // `queue_joined` was broadcast by `start_queue_app` — the app
                // must never emit a second join.
                .with_joined_emitted_externally()
                // Handed over at construction like `builtin_app_factory`
                // does, so a cancel before `on_enter` still finds it.
                .with_rwi_gateway(Some(gateway.clone()))
                .with_session_vars(session_vars.clone());

            let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(1);
            let cmd_rx = match channel {
                // Drop the receiver EXPLICITLY: a binding left untouched in a
                // match arm stays alive to the end of the function (which
                // awaits the loop) and the channel never closes.
                SessionChannel::Closed => {
                    drop(cmd_rx);
                    None
                }
                SessionChannel::Full => {
                    cmd_tx
                        .try_send(CallCommand::UpdateQueueMeta {
                            queue_name: None,
                            queue_label: None,
                            skill_group_id: None,
                        })
                        .expect("pre-fill the capacity-1 command channel");
                    Some(cmd_rx)
                }
            };
            let handle = SipSessionHandle::new_for_test("test-session", cmd_tx);
            let (_event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
            let (controller, timer_rx) = CallController::new(handle, event_rx);
            let mut event_loop =
                AppEventLoop::new(Box::new(queue), controller, ctx, cancel.child_token(), timer_rx);
            if let Some(reason) = cancel_reason {
                event_loop = event_loop.with_cancel_reason(reason);
            }
            let join = crate::utils::spawn(event_loop.run());
            let result = join.await.expect("event loop task panicked");

            QueueRun {
                result,
                tap,
                events,
                metrics,
                session_vars,
                _cmd_rx: cmd_rx,
            }
        }

        /// Fresh CC state with one seat reserved for this call BEFORE the queue
        /// app starts (production: the assign precedes the queue application).
        async fn cc_with_seat_reserved_for(call_id: &str) -> Arc<crate::addons::cc::CcAddonState> {
            use crate::addons::cc::agent::AgentStatus;
            let cc = Arc::new(crate::addons::cc::CcAddonState::new());
            cc.agent_registry
                .register("agent1".into(), vec![], 1)
                .await
                .unwrap();
            cc.agent_registry
                .update_status("agent1", AgentStatus::Idle)
                .await
                .unwrap();
            cc.agent_registry
                .update_status(
                    "agent1",
                    AgentStatus::Ringing {
                        call_id: call_id.into(),
                        since: Instant::now(),
                    },
                )
                .await
                .unwrap();
            cc
        }

        fn adapter_for(cc: &crate::addons::cc::CcAddonState) -> CcAgentRegistryAdapter {
            CcAgentRegistryAdapter::new(
                cc.agent_registry.clone(),
                cc.acd_engine.clone(),
                "pbx.invalid",
            )
        }

        /// Observe (never sleep-and-assume) the spawned abandoned-counter write.
        async fn wait_abandoned_count(
            metrics: &Arc<crate::addons::cc::metrics::MetricsCollector>,
            expected: u64,
        ) {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(m) = metrics.get_metrics("sg-test").await
                        && m.calls_abandoned == expected
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("abandoned counter must reach {expected}"));
        }

        /// Vendor Q1: the command channel is FULL and nobody hung up. The app
        /// must give the original error back, release the invalid reservation,
        /// and record NO abandonment — neither event, no counter increment.
        #[tokio::test]
        async fn command_channel_full_without_caller_hangup_cleans_up_without_abandoning() {
            use crate::addons::cc::agent::AgentStatus;
            use crate::call::app::queue::QUEUE_TERMINAL_VAR;

            let cc = cc_with_seat_reserved_for("test-session").await;
            let mut run = run_queue_against_session(
                adapter_for(&cc),
                SessionChannel::Full,
                CancellationToken::new(),
                None,
            )
            .await;

            let err = run
                .result
                .expect_err("the channel-full error must stay authoritative");
            assert!(
                err.to_string().contains("command channel full"),
                "original error must propagate, got: {err}"
            );
            let agent = cc.agent_registry.get_agent("agent1").await.unwrap();
            assert!(
                matches!(agent.status, AgentStatus::Idle),
                "invalid reservation must still be released, got {}",
                agent.status
            );
            // The join is still paired — with a NON-abandon terminal: the queue
            // app is gone and nobody will ever dispatch this caller, so the
            // entry ends here with reason `error`.
            assert_eq!(
                drain_tap(&mut run.tap),
                [("queue_left".to_string(), Some("error".to_string()))],
                "no caller hangup → exactly one non-abandon queue_left"
            );
            assert!(
                drain_abandoned_events(&mut run.events).is_empty(),
                "no caller hangup → no skill_group_call_abandoned"
            );
            assert_eq!(
                run.metrics
                    .get_metrics("sg-test")
                    .await
                    .map(|m| m.calls_abandoned)
                    .unwrap_or(0),
                0,
                "no caller hangup → no abandoned counter increment"
            );
            // The entry stays owed: when the caller DOES hang up later, the
            // session completes it as an abandonment exactly once (vendor
            // Q2, third shape).
            assert_eq!(
                run.session_vars
                    .get(QUEUE_TERMINAL_VAR)
                    .map(|v| v.value().to_string()),
                Some("open".to_string()),
                "the error terminal pairs the join without closing the entry"
            );
        }

        /// Session gone WITHOUT any recorded caller hangup (closed channel, no
        /// cancel, no BYE): cleanup only — original error, reservation released,
        /// zero abandonment. "closed" alone is not caller-hangup evidence.
        #[tokio::test]
        async fn session_death_without_caller_hangup_cleans_up_without_abandoning() {
            use crate::addons::cc::agent::AgentStatus;
            use crate::call::app::queue::QUEUE_TERMINAL_VAR;

            let cc = cc_with_seat_reserved_for("test-session").await;
            let mut run = run_queue_against_session(
                adapter_for(&cc),
                SessionChannel::Closed,
                CancellationToken::new(),
                None,
            )
            .await;

            let err = run
                .result
                .expect_err("the channel-closed error must stay authoritative");
            assert!(
                err.to_string().contains("command channel closed"),
                "original error must propagate, got: {err}"
            );
            let agent = cc.agent_registry.get_agent("agent1").await.unwrap();
            assert!(
                matches!(agent.status, AgentStatus::Idle),
                "reservation must be released, got {}",
                agent.status
            );
            assert_eq!(
                drain_tap(&mut run.tap),
                [("queue_left".to_string(), Some("error".to_string()))],
                "no hangup → the non-abandon pairing terminal only"
            );
            assert!(drain_abandoned_events(&mut run.events).is_empty());
            assert_eq!(
                run.session_vars
                    .get(QUEUE_TERMINAL_VAR)
                    .map(|v| v.value().to_string()),
                Some("open".to_string()),
                "entry still owed for a later caller hangup"
            );
            assert_eq!(
                run.metrics
                    .get_metrics("sg-test")
                    .await
                    .map(|m| m.calls_abandoned)
                    .unwrap_or(0),
                0
            );
        }

        /// A SYSTEM cancel with no recorded caller hangup (node shutdown,
        /// session drop, a server-side stop to re-route the call) is not an
        /// abandonment either: the join is paired with
        /// `queue_left{reason:"cancelled"}`, no skill_group_call_abandoned,
        /// no counter increment (before: counted as a caller abandon).
        #[tokio::test]
        async fn system_cancel_without_caller_hangup_pairs_the_join_without_abandoning() {
            use crate::addons::cc::agent::AgentStatus;
            use crate::call::app::queue::QUEUE_TERMINAL_VAR;

            let cc = cc_with_seat_reserved_for("test-session").await;
            let cancel = CancellationToken::new();
            cancel.cancel();
            let mut run = run_queue_against_session(
                adapter_for(&cc),
                SessionChannel::Closed,
                cancel,
                None,
            )
            .await;

            let agent = cc.agent_registry.get_agent("agent1").await.unwrap();
            assert!(
                matches!(agent.status, AgentStatus::Idle),
                "the reserved seat is released on a system cancel, got {}",
                agent.status
            );
            // Both select orders are legitimate: the cancel observed first
            // pairs with `cancelled` (entry closed); on_enter hitting the dead
            // session first pairs with `error` (entry left owed). Either way
            // it is NOT an abandonment.
            let terminals = drain_tap(&mut run.tap);
            assert_eq!(terminals.len(), 1, "exactly one pairing terminal: {terminals:?}");
            assert_eq!(terminals[0].0, "queue_left");
            assert!(
                matches!(terminals[0].1.as_deref(), Some("cancelled") | Some("error")),
                "non-abandon reason only, got {:?}",
                terminals[0].1
            );
            assert!(drain_abandoned_events(&mut run.events).is_empty());
            assert_eq!(
                run.metrics
                    .get_metrics("sg-test")
                    .await
                    .map(|m| m.calls_abandoned)
                    .unwrap_or(0),
                0,
                "a system cancel is not a caller abandonment"
            );
            assert_ne!(
                run.session_vars
                    .get(QUEUE_TERMINAL_VAR)
                    .map(|v| v.value().to_string()),
                Some("abandoned".to_string()),
                "the entry is never recorded as abandoned"
            );
        }

        /// Vendor Q2, third shape: the queue app dies with a bare error (the
        /// join is paired by `queue_left{error}`), the caller hangs up LATER.
        /// The session-side completion then emits the abandoned pair exactly
        /// once — the error terminal did not close the entry.
        #[tokio::test]
        async fn caller_hangup_after_a_bare_error_exit_completes_the_abandoned_pair_once() {
            use crate::call::app::agent_registry::AgentRegistry;
            use crate::call::app::queue;
            use crate::call::app::queue::QUEUE_TERMINAL_VAR;

            let cc = cc_with_seat_reserved_for("test-session").await;
            let gateway: crate::rwi::RwiGatewayRef = Arc::new(parking_lot::RwLock::new(
                crate::rwi::RwiGateway::new(),
            ));
            let mut run = run_queue_against_session(
                adapter_for(&cc),
                SessionChannel::Full,
                CancellationToken::new(),
                None,
            )
            .await;
            assert_eq!(
                drain_tap(&mut run.tap),
                [("queue_left".to_string(), Some("error".to_string()))]
            );
            assert_eq!(
                run.session_vars
                    .get(QUEUE_TERMINAL_VAR)
                    .map(|v| v.value().to_string()),
                Some("open".to_string())
            );
            // The run's own gateway already left scope inside the harness; the
            // completion below uses a fresh sink on the same entry marker.
            let mut tap = gateway.read().subscribe_events();
            let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
            let registry: Arc<dyn AgentRegistry> = Arc::new(
                adapter_for(&cc).with_skill_group_event_tx(tx),
            );
            assert!(
                queue::complete_open_entry_on_caller_hangup(
                    &run.session_vars,
                    Some(&gateway),
                    Some(&registry),
                    "test-session",
                    "sg-test",
                    Some("sg-test"),
                    &["sg-test".to_string()],
                    1,
                    chrono::Utc::now(),
                )
                .await,
                "a later caller hangup completes the still-owed entry"
            );
            let terminals = drain_tap(&mut tap);
            assert_eq!(
                terminals,
                [("queue_left".to_string(), Some("abandoned".to_string()))],
                "exactly one abandoned terminal after the error terminal"
            );
            let abandoned: Vec<_> = {
                let mut out = Vec::new();
                while let Ok(event) = events.try_recv() {
                    if matches!(
                        event,
                        crate::addons::cc::agent_registry_adapter::SkillGroupEvent::CallAbandoned { .. }
                    ) {
                        out.push(());
                    }
                }
                out
            };
            assert_eq!(abandoned.len(), 1, "exactly one skill_group_call_abandoned");
        }

        /// Vendor Q2: enqueued + seat reserved, the caller hangs up BEFORE the
        /// queue task's first poll (hangup reason recorded as ByCaller) and the
        /// session command channel is gone. Both `tokio::select!` orders at the
        /// first poll (cancel observed first / on_enter failing first) must give
        /// the SAME outcome: the abandoned pair exactly once, no second join, the
        /// seat released, the counter +1. Pre-fix the cancel-first order lost the
        /// queue_left and stranded the seat (~50% of rounds).
        #[tokio::test]
        async fn caller_hangup_before_first_poll_emits_paired_abandoned_terminal() {
            use crate::addons::cc::agent::AgentStatus;
            use crate::callrecord::CallRecordHangupReason;

            for round in 0..48 {
                let cc = cc_with_seat_reserved_for("test-session").await;
                let cancel = CancellationToken::new();
                cancel.cancel();
                let reason = Arc::new(parking_lot::Mutex::new(Some(
                    crate::call::app::ExitCause::nowless(
                        crate::call::app::ExitReason::RemoteHangup(Some(CallRecordHangupReason::ByCaller)),
                    ),
                )));
                let mut run = run_queue_against_session(
                    adapter_for(&cc),
                    SessionChannel::Closed,
                    cancel,
                    Some(reason),
                )
                .await;
                // Branch-dependent (Cancelled → Ok, on_enter Err → Err): never
                // assert on `run.result` here.

                let agent = cc.agent_registry.get_agent("agent1").await.unwrap();
                assert!(
                    matches!(agent.status, AgentStatus::Idle),
                    "round {round}: seat must be released, got {}",
                    agent.status
                );
                assert_eq!(
                    drain_tap(&mut run.tap),
                    [("queue_left".to_string(), Some("abandoned".to_string()))],
                    "round {round}: exactly one abandoned queue_left, no second join, no third event"
                );
                assert_eq!(
                    drain_abandoned_events(&mut run.events),
                    ["test-session"],
                    "round {round}: exactly one skill_group_call_abandoned"
                );
                wait_abandoned_count(&run.metrics, 1).await;
            }
        }

        /// Business time on the wire: with the hangup's instant recorded on the
        /// cause, BOTH abandon terminals carry it — `queue_left.cached_at`
        /// (the webhook `timestamp`) and `skill_group_call_abandoned`'s
        /// `occurred_at` — although they are emitted later, after the
        /// reservation release. Vendor 2026-12-28: a terminal stamped at
        /// emission time can land after the root hangup and lose the
        /// downstream routing-point terminal (1 µs was enough). The entry
        /// also records its terminal in the session variables so the session
        /// never completes it a second time.
        #[tokio::test]
        async fn abandoned_terminals_carry_the_recorded_hangup_time_not_the_emission_time() {
            use crate::callrecord::CallRecordHangupReason;
            use crate::call::app::queue::QUEUE_TERMINAL_VAR;

            let hungup_at = chrono::Utc::now() - chrono::Duration::seconds(5);
            let cc = cc_with_seat_reserved_for("test-session").await;
            let cancel = CancellationToken::new();
            cancel.cancel();
            let reason = Arc::new(parking_lot::Mutex::new(Some(
                crate::call::app::ExitCause {
                    reason: crate::call::app::ExitReason::RemoteHangup(Some(
                        CallRecordHangupReason::ByCaller,
                    )),
                    occurred_at: Some(hungup_at),
                },
            )));
            let mut run = run_queue_against_session(
                adapter_for(&cc),
                SessionChannel::Closed,
                cancel,
                Some(reason),
            )
            .await;

            let taps = drain_tap_entries(&mut run.tap);
            assert_eq!(taps.len(), 1, "exactly one terminal: {taps:?}");
            assert_eq!(taps[0].0, "queue_left");
            assert_eq!(taps[0].1.as_deref(), Some("abandoned"));
            assert_eq!(
                taps[0].2.timestamp_millis(),
                hungup_at.timestamp_millis(),
                "queue_left must carry the hangup's business time"
            );
            let abandoned = drain_abandoned_entries(&mut run.events);
            assert_eq!(abandoned.len(), 1);
            assert_eq!(
                abandoned[0].1.map(|t| t.timestamp_millis()),
                Some(hungup_at.timestamp_millis()),
                "skill_group_call_abandoned must carry the hangup's business time"
            );
            assert_eq!(
                run.session_vars
                    .get(QUEUE_TERMINAL_VAR)
                    .map(|v| v.value().to_string()),
                Some("abandoned".to_string()),
                "the entry records its terminal for the session"
            );
        }

        /// Reservation ownership: a seat already bound to ANOTHER call must not
        /// be released by this call's exit cleanup (vendor: a seat taken by the
        /// next call).
        #[tokio::test]
        async fn exit_cleanup_never_releases_a_seat_bound_to_another_call() {
            use crate::addons::cc::agent::AgentStatus;
            use crate::callrecord::CallRecordHangupReason;

            let cc = cc_with_seat_reserved_for("other-call").await;
            let cancel = CancellationToken::new();
            cancel.cancel();
            let reason = Arc::new(parking_lot::Mutex::new(Some(
                crate::call::app::ExitCause::nowless(
                    crate::call::app::ExitReason::RemoteHangup(Some(CallRecordHangupReason::ByCaller)),
                ),
            )));
            let mut run = run_queue_against_session(
                adapter_for(&cc),
                SessionChannel::Closed,
                cancel,
                Some(reason),
            )
            .await;

            let agent = cc.agent_registry.get_agent("agent1").await.unwrap();
            assert!(
                matches!(
                    &agent.status,
                    AgentStatus::Ringing { call_id, .. } if call_id == "other-call"
                ),
                "a seat bound to another call must stay reserved, got {}",
                agent.status
            );
            // No reservation of ours → the queue entry still closes exactly once.
            assert_eq!(
                drain_tap(&mut run.tap),
                [("queue_left".to_string(), Some("abandoned".to_string()))]
            );
        }
    }

    // ── 8. Queue with agent busy event - retry next agent ──

    #[tokio::test]
    async fn test_queue_agent_busy_retry() {
        let plan = build_sequential_queue();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_simple_queue_config())),
            "caller",
            "1000",
        );

        // Answer and start hold music
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // First agent is busy
        stack.custom("agent_busy", serde_json::json!({}));
        // Auto-dials agent 2
        stack
            .assert_cmd(2000, "LegAdd-agent2", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;

        // Should continue with next agent (no immediate action, continues waiting)
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Simulate second agent connected
        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent2@example.com"}),
        );
        stack.assert_cmd(2000, "Bridge winner", |c| {
            matches!(c, CallCommand::Bridge { leg_a, .. } if leg_a.as_str() == "caller")
        }).await;
        stack
            .assert_cmd(2000, "Resume caller", |c| {
                matches!(c, CallCommand::Unhold { leg_id } if leg_id.as_str() == "caller")
            })
            .await;

        // Should connect (app exits cleanly)
        stack
            .join()
            .await
            .expect("should exit after agent connected");
    }

    // ── 9. Queue with all agents busy - fallback ──

    #[tokio::test]
    async fn test_queue_all_agents_busy_fallback() {
        let plan = build_sequential_queue();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_simple_queue_config())),
            "caller",
            "1000",
        );

        // Answer and start hold music
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // All agents are busy
        stack.custom("all_agents_busy", serde_json::json!({}));

        // Should execute fallback (hangup)
        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    // ── 10. Queue with redirect fallback ──

    #[tokio::test]
    async fn test_queue_redirect_fallback() {
        let mut plan = build_simple_queue();
        plan.dial_strategy = Some(DialStrategy::Sequential(vec![]));
        plan.fallback = Some(QueueFallbackAction::Redirect {
            target: Uri::try_from("sip:backup@example.com").unwrap(),
        });

        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_simple_queue_config())),
            "caller",
            "1000",
        );

        // Queue detects no agents and executes redirect fallback
        stack
            .assert_cmd(
                200,
                "Transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "sip:backup@example.com"),
            )
            .await;

        stack.join().await.expect("should exit after redirect");
    }

    // ── 11. Queue with queue-to-queue fallback (via Transfer endpoint) ──

    #[tokio::test]
    async fn test_queue_to_queue_fallback() {
        let mut plan = build_simple_queue();
        plan.dial_strategy = Some(DialStrategy::Sequential(vec![]));
        plan.fallback = Some(QueueFallbackAction::Failure(FailureAction::Transfer(
            crate::call::TransferEndpoint::Queue("overflow".to_string()),
        )));

        let config = build_simple_queue_config();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        // Queue detects no agents and executes queue transfer fallback
        stack
            .assert_cmd(
                200,
                "Transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "queue:overflow"),
            )
            .await;

        stack
            .join()
            .await
            .expect("should exit after queue transfer");
    }

    /// Vendor acceptance 2026-12-28 ("an effectively transferred-out call
    /// adds no caller abandonment, no duplicate notification or count"):
    /// the no-agent busy fallback hands the call to another queue. The
    /// abandonment is decided ONCE at the unavailable decision - one
    /// `queue_left{abandoned}` and one dispatcher notification - and the
    /// loop's subsequent Transferred exit adds nothing (latch + entry
    /// marker).
    #[tokio::test]
    async fn test_fallback_transfer_records_the_abandonment_exactly_once() {
        use std::sync::Arc;
        let mut plan = build_simple_queue();
        plan.dial_strategy = Some(DialStrategy::Sequential(vec![]));
        plan.fallback = Some(QueueFallbackAction::Failure(FailureAction::Transfer(
            crate::call::TransferEndpoint::Queue("overflow".to_string()),
        )));
        let registry = Arc::new(HookRecordingRegistry::new().with_resolve_uris(vec![vec![]]));
        let gateway: crate::rwi::RwiGatewayRef = Arc::new(parking_lot::RwLock::new(
            crate::rwi::RwiGateway::new(),
        ));
        let mut tap = gateway.read().subscribe_events();
        // Skill events on (dispatcher notifications), wait retention off
        // (no skill group) so the busy fallback runs at once.
        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry.clone())
            .with_rwi_gateway(Some(gateway));

        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");
        stack
            .assert_cmd(
                2000,
                "Transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "queue:overflow"),
            )
            .await;
        stack
            .join()
            .await
            .expect("should exit after queue transfer");

        let abandoned = registry.abandoned.lock().unwrap().clone();
        assert_eq!(
            abandoned.len(),
            1,
            "exactly one dispatcher notification across the fallback and the exit: {abandoned:?}"
        );
        let mut abandoned_terminals = 0;
        let mut other_left = 0;
        while let Ok(entry) = tap.try_recv() {
            if entry.event.event_type == "queue_left" {
                if entry.event.payload.get("reason").and_then(|v| v.as_str()) == Some("abandoned") {
                    abandoned_terminals += 1;
                } else {
                    other_left += 1;
                }
            }
        }
        assert_eq!(abandoned_terminals, 1, "exactly one queue_left{{abandoned}}");
        assert_eq!(other_left, 0, "no other queue_left for the entry");
    }

    // ── 12. Queue with no hold music configured ──

    #[tokio::test]
    async fn test_queue_no_hold_music() {
        let mut plan = build_simple_queue();
        plan.hold = None;
        let config = build_simple_queue_config();

        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        // Answer
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // Should not play any hold music, just wait
        tokio::time::sleep(Duration::from_millis(50)).await;

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 13. Queue app name from label ──

    #[tokio::test]
    async fn test_queue_app_name() {
        let plan = build_simple_queue();
        let config = build_simple_queue_config();
        let app = QueueApp::new(plan.clone(), config);

        assert_eq!(app.name(), "test-queue");
        assert_eq!(app.app_type(), crate::call::app::CallAppType::Queue);
    }

    // ── 14. Queue app without label uses default ──

    #[tokio::test]
    async fn test_queue_app_name_default() {
        let mut plan = build_simple_queue();
        plan.label = None;
        let config = build_simple_queue_config();
        let app = QueueApp::new(plan, config);

        assert_eq!(app.name(), "queue");
    }

    // ── 15. Queue configuration validation ──

    #[test]
    fn test_queue_config_to_plan() {
        let config = QueueConfig {
            name: "sales".to_string(),
            accept_immediately: true,
            hold: Some(crate::call::QueueHoldConfig {
                audio_file: Some("hold.wav".to_string()),
                loop_playback: true,
            }),
            fallback: Some(QueueFallbackAction::Failure(FailureAction::Hangup {
                code: Some(rsipstack::sip::StatusCode::TemporarilyUnavailable),
                reason: None,
            })),
            agents: vec![test_location("sip:agent@example.com")],
            strategy: DialStrategy::Sequential(vec![]),
            ring_timeout: Some(Duration::from_secs(60)),
            ..Default::default()
        };

        let plan = config.to_plan();
        assert_eq!(plan.label, Some("sales".to_string()));
        assert!(plan.accept_immediately);
        assert_eq!(plan.ring_timeout, Some(Duration::from_secs(60)));
    }

    // ── 16. Complex queue scenario: busy, retry, connect ──

    #[tokio::test]
    async fn test_queue_complex_scenario() {
        let plan = build_sequential_queue();
        let config = build_sequential_queue_config();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        // Initial answer
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // Hold music starts
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Agent 1 is busy
        stack.custom("agent_busy", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd-agent2", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;

        // Agent 2 no answer
        stack.custom("agent_no_answer", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd-agent3", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;

        // Agent 3 connects
        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent3@example.com"}),
        );
        stack.assert_cmd(2000, "Bridge winner", |c| {
            matches!(c, CallCommand::Bridge { leg_a, .. } if leg_a.as_str() == "caller")
        }).await;
        stack
            .assert_cmd(2000, "Resume caller", |c| {
                matches!(c, CallCommand::Unhold { leg_id } if leg_id.as_str() == "caller")
            })
            .await;

        // The session bridge replaces hold music; the app must not stop it afterward.
        assert!(stack.next_cmd(2000).await.is_none(), "connect must not queue playback cleanup");

        stack
            .join()
            .await
            .expect("should exit after agent connected");
    }

    /// Test agent ring timeout handling (origin/0.5.1 semantics: the
    /// no-answer event fires, the ringing leg is CANCELLED, and the agent is
    /// released back to Idle — no Bridge: nothing answered).
    /// NOTE: origin uses DbRegistry (pruned here in 179c4bef) — the memory
    /// registry stands in with identical presence semantics.
    #[tokio::test]
    async fn test_agent_ring_timeout() {
        use crate::call::app::agent_registry::{MemoryRegistry, PresenceState};
        use std::sync::Arc;

        let registry = Arc::new(MemoryRegistry::new());
        registry
            .register(
                "agent-001".to_string(),
                "Alice".to_string(),
                "sip:agent1@example.com".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();
        registry
            .update_presence("agent-001", PresenceState::Idle)
            .await
            .unwrap();

        // Build queue config with short ring timeout
        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        config.skill_group = Some("support".to_string());
        config.ring_timeout = Some(Duration::from_millis(100));
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = None;

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-001".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");

        // Enter queue — agents resolve from the registry, sequential mode.
        stack.enter().await;

        // Should answer
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        // Kick the sequential dial of the resolved agent
        stack.custom("dial_next_agent", serde_json::json!({}));
        stack
            .assert_cmd(2000, "OriginateCall", |c| {
                matches!(c, CallCommand::LegAdd { target, .. } if target == "sip:agent1@example.com")
            })
            .await;

        // Let the dial settle, then trigger the ring timeout
        tokio::time::sleep(Duration::from_millis(200)).await;
        stack.timeout("agent_ring_timeout");
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Drain any pending commands (the timeout handler may send multiple)
        let cmds = stack.drain_cmds();

        // Should have NotifyEvent for no-answer
        let has_no_answer = cmds
            .iter()
            .any(|c| matches!(c, CallCommand::InjectAppEvent { .. }));
        assert!(has_no_answer, "Expected queue.agent_no_answer event");

        // The ringing leg must be CANCELLED at ring timeout.
        let removed_legs: Vec<_> = cmds
            .iter()
            .filter_map(|c| match c {
                CallCommand::LegRemove { leg_id, .. } => Some(leg_id),
                _ => None,
            })
            .collect();
        assert_eq!(
            removed_legs.len(),
            1,
            "ring timeout must CANCEL the ringing agent leg, got {removed_legs:?}"
        );

        // After a ring timeout the agent must be released back to Idle
        // (immediately schedulable — no-answer no longer costs a cooldown).
        let agent = registry.get_agent("agent-001").await.unwrap();
        assert!(
            matches!(agent.presence, PresenceState::Idle),
            "ring timeout must release the agent to Idle, got {:?}",
            agent.presence
        );
        stack.cancel();
        let _ = stack.join().await;
    }

    /// Test skill routing with no resolved agents plays busy prompt before fallback.
    #[tokio::test]
    async fn test_skill_routing_no_agents_plays_busy_prompt() {
        // Build queue config with skill routing enabled but no agents configured
        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        config.required_skills = vec!["support".to_string()];
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.voice_prompts = Some(VoicePrompts::zh());
        config.hold = None;

        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config);

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");

        stack.enter().await;

        // Should answer the call (for busy prompt audio playback)
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // Should play the busy prompt since no agents resolved
        let busy_cmd = stack.next_cmd(2000).await.expect("busy prompt Play");

        stack.audio_complete(play_track_id(&busy_cmd));

        // Should then execute fallback (hangup)
        stack
            .assert_cmd(2000, "Hangup-skill", |c| {
                matches!(c, CallCommand::Hangup(_))
            })
            .await;

        stack.join().await.expect("should complete successfully");
    }

    fn build_queue_config_with_prompts() -> QueueConfig {
        let mut config = build_simple_queue_config();
        config.voice_prompts = Some(VoicePrompts::zh());
        config
    }

    #[tokio::test]
    async fn test_queue_transfer_prompt() {
        let config = config_with_service_prompt("sounds/queue-service-zh.wav");
        let plan = config.to_plan();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt-hold", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Dialing starts → transfer prompt plays BEFORE any connection.
        stack.custom("dial_next_agent", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd", |c| matches!(c, CallCommand::LegAdd { .. }))
            .await;
        let transfer_cmd = stack.next_cmd(2000).await.expect("transfer prompt Play");
        assert!(
            play_path(&transfer_cmd).ends_with("queue-transfer-zh.wav"),
            "expected the ZH transfer prompt"
        );
        assert!(
            play_is_side_only(&transfer_cmd),
            "transfer prompt must be caller-only"
        );
        let transfer_tid = play_track_id(&transfer_cmd);

        // Agent answers mid-prompt → prompt cut, caller-only service prompt next.
        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent1@example.com"}),
        );
        stack.assert_cmd(2000, "Bridge winner", |c| {
            matches!(c, CallCommand::Bridge { leg_a, .. } if leg_a.as_str() == "caller")
        }).await;
        stack
            .assert_cmd(2000, "Resume caller", |c| {
                matches!(c, CallCommand::Unhold { leg_id } if leg_id.as_str() == "caller")
            })
            .await;
        let service_cmd = stack.next_cmd(2000).await.expect("service prompt Play");
        assert!(
            play_path(&service_cmd).ends_with("queue-service-zh.wav"),
            "expected the ZH service prompt"
        );
        assert!(
            play_is_side_only(&service_cmd),
            "service prompt must be caller-only"
        );
        let service_tid = play_track_id(&service_cmd);

        // A second answer during the service prompt must not replace the winner.
        stack.custom("agent_connected", serde_json::json!({
            "agent_uri": "sip:agent2@example.com", "leg_id": "late-agent",
        }));
        assert!(stack.next_cmd(100).await.is_none(), "late answer must not rebridge or restart the prompt");

        // Late natural completion of the cut transfer prompt must be ignored.
        stack.audio_complete(transfer_tid);

        stack.audio_complete(service_tid);

        stack
            .join()
            .await
            .expect("should exit after service prompt");
    }

    #[tokio::test]
    async fn test_queue_transfer_prompt_completes_before_agent_answers() {
        let config = config_with_service_prompt("sounds/queue-service-zh.wav");
        let plan = config.to_plan();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-hold", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.custom("dial_next_agent", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd", |c| matches!(c, CallCommand::LegAdd { .. }))
            .await;
        let transfer_cmd = stack.next_cmd(2000).await.expect("transfer prompt Play");
        let transfer_tid = play_track_id(&transfer_cmd);

        // Prompt finishes while the agent is still ringing → hold music resumes.
        stack.audio_complete(transfer_tid);
        let hold_cmd = stack.next_cmd(2000).await.expect("hold music resume Play");
        assert!(
            play_path(&hold_cmd).ends_with("hold_music.wav"),
            "hold music must resume after the transfer prompt"
        );

        // Agent answers later → connect with the service prompt.
        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent1@example.com"}),
        );
        stack.assert_cmd(2000, "Bridge winner", |c| {
            matches!(c, CallCommand::Bridge { leg_a, .. } if leg_a.as_str() == "caller")
        }).await;
        stack
            .assert_cmd(2000, "Resume caller", |c| {
                matches!(c, CallCommand::Unhold { leg_id } if leg_id.as_str() == "caller")
            })
            .await;
        let service_cmd = stack.next_cmd(2000).await.expect("service prompt Play");
        let service_tid = play_track_id(&service_cmd);
        stack.audio_complete(service_tid);

        stack
            .join()
            .await
            .expect("should exit after service prompt");
    }

    #[tokio::test]
    async fn test_no_service_prompt_connects_directly() {
        // Default prompts without service_prompt: bridging replaces the
        // transfer prompt, with no post-connect playback commands.
        let plan = build_simple_queue();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_queue_config_with_prompts())),
            "caller",
            "1000",
        );

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-hold", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.custom("dial_next_agent", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd", |c| matches!(c, CallCommand::LegAdd { .. }))
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-transfer", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent1@example.com"}),
        );
        stack.assert_cmd(2000, "Bridge winner", |c| {
            matches!(c, CallCommand::Bridge { leg_a, .. } if leg_a.as_str() == "caller")
        }).await;
        stack
            .assert_cmd(2000, "Resume caller", |c| {
                matches!(c, CallCommand::Unhold { leg_id } if leg_id.as_str() == "caller")
            })
            .await;
        assert!(stack.next_cmd(2000).await.is_none(),
            "agent answer must not enqueue a stop after the session has bridged the call");

        stack
            .join()
            .await
            .expect("should exit immediately without a service prompt");
    }

    #[tokio::test]
    async fn test_queue_no_prompts_transfers_directly() {
        let plan = build_simple_queue();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_simple_queue_config())),
            "caller",
            "1000",
        );

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent1@example.com", "leg_id": "answered-agent"}),
        );
        stack.assert_cmd(2000, "Bridge winner", |c| {
            matches!(c, CallCommand::Bridge { leg_a, .. } if leg_a.as_str() == "caller")
        }).await;
        stack
            .assert_cmd(2000, "Resume caller", |c| {
                matches!(c, CallCommand::Unhold { leg_id } if leg_id.as_str() == "caller")
            })
            .await;

        stack
            .join()
            .await
            .expect("should exit after agent connected");
    }

    #[tokio::test]
    async fn test_queue_busy_prompt_all_agents_busy() {
        let plan = build_sequential_queue();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_queue_config_with_prompts())),
            "caller",
            "1000",
        );

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.custom("all_agents_busy", serde_json::json!({}));

        let busy_cmd = stack.next_cmd(2000).await.expect("busy prompt Play");
        stack.audio_complete(play_track_id(&busy_cmd));

        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    #[tokio::test]
    async fn test_queue_busy_prompt_agent_exhaustion() {
        let plan = build_sequential_queue();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_queue_config_with_prompts())),
            "caller",
            "1000",
        );

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.custom("agent_busy", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd-agent2", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;
        // First originate starts the pre-connect transfer prompt.
        let transfer_cmd = stack.next_cmd(2000).await.expect("transfer prompt Play");
        assert!(play_is_side_only(&transfer_cmd));

        stack.custom("agent_busy", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd-agent3", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;
        // Retry must NOT replay the transfer prompt.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            stack.drain_cmds().is_empty(),
            "transfer prompt must play only once per queue entry"
        );

        stack.custom("agent_busy", serde_json::json!({}));

        let busy_cmd = stack.next_cmd(2000).await.expect("busy prompt Play");
        stack.audio_complete(play_track_id(&busy_cmd));

        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    #[tokio::test]
    async fn test_queue_transfer_prompt_english() {
        let mut config = build_simple_queue_config();
        config.voice_prompts = Some(VoicePrompts {
            service_prompt: Some("sounds/queue-service-en.wav".to_string()),
            ..VoicePrompts::en()
        });

        let plan = config.to_plan();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Dialing starts → EN transfer prompt before connect.
        stack.custom("dial_next_agent", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd", |c| matches!(c, CallCommand::LegAdd { .. }))
            .await;
        let transfer_cmd = stack.next_cmd(2000).await.expect("transfer prompt Play");
        assert!(
            play_path(&transfer_cmd).ends_with("queue-transfer-en.wav"),
            "expected the EN transfer prompt"
        );

        // Agent answers → EN service prompt after connect.
        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent1@example.com"}),
        );
        stack.assert_cmd(2000, "Bridge winner", |c| {
            matches!(c, CallCommand::Bridge { leg_a, .. } if leg_a.as_str() == "caller")
        }).await;
        stack
            .assert_cmd(2000, "Resume caller", |c| {
                matches!(c, CallCommand::Unhold { leg_id } if leg_id.as_str() == "caller")
            })
            .await;
        let service_cmd = stack.next_cmd(2000).await.expect("service prompt Play");
        assert!(
            play_path(&service_cmd).ends_with("queue-service-en.wav"),
            "expected the EN service prompt"
        );

        stack.audio_complete(play_track_id(&service_cmd));

        stack
            .join()
            .await
            .expect("should exit after english service prompt");
    }

    #[tokio::test]
    async fn test_queue_busy_prompt_max_wait_timeout() {
        let (logs, _log_guard, _interest_guard) = capture_queue_logs();
        let mut config = build_queue_config_with_prompts();
        config.max_wait_secs = 0;
        let plan = config.to_plan();

        let app = QueueApp::new(plan, config).with_call_id("call-timeout-1".to_string());

        let mut stack = MockCallStack::run(Box::new(app), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.timeout("max_wait_timeout");

        stack
            .assert_cmd(2000, "NotifyEvent", |c| {
                matches!(c, CallCommand::InjectAppEvent { .. })
            })
            .await;

        let busy_cmd = stack.next_cmd(2000).await.expect("busy prompt Play");
        stack.audio_complete(play_track_id(&busy_cmd));

        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
        stack.join().await.unwrap();
        assert_queue_log_call(
            &logs,
            "call-timeout-1",
            &[
                "Queue: entering queue application",
                "Queue: max wait timeout, executing fallback",
                "Queue: hangup fallback",
            ],
        );
    }

    #[tokio::test]
    async fn test_queue_no_answer_prompt_all_agents_noanswer() {
        let plan = build_sequential_queue();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_queue_config_with_prompts())),
            "caller",
            "1000",
        );

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // All agents no-answer
        stack.custom("agent_no_answer", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd-agent2", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;
        // First originate starts the pre-connect transfer prompt.
        stack
            .assert_cmd(2000, "PlayPrompt-transfer", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.custom("agent_no_answer", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd-agent3", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;
        stack.custom("agent_no_answer", serde_json::json!({}));

        // Should play no-answer prompt (not busy prompt)
        let na_cmd = stack.next_cmd(2000).await.expect("no-answer prompt Play");
        stack.audio_complete(play_track_id(&na_cmd));

        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    #[tokio::test]
    async fn test_queue_no_answer_prompt_fallback_to_busy_when_mixed() {
        let plan = build_sequential_queue();
        let mut stack = MockCallStack::run(
            Box::new(QueueApp::new(plan, build_queue_config_with_prompts())),
            "caller",
            "1000",
        );

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Agent 1 busy, Agent 2 no-answer, Agent 3 busy
        stack.custom("agent_busy", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd-agent2", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;
        // First originate starts the pre-connect transfer prompt.
        stack
            .assert_cmd(2000, "PlayPrompt-transfer", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.custom("agent_no_answer", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd-agent3", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;
        stack.custom("agent_busy", serde_json::json!({}));

        // Last one was busy, so should play busy prompt
        let busy_cmd = stack.next_cmd(2000).await.expect("busy prompt Play");
        stack.audio_complete(play_track_id(&busy_cmd));

        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    #[tokio::test]
    async fn test_queue_no_answer_prompt_without_config_fallsback_directly() {
        let mut config = build_simple_queue_config();
        config.voice_prompts = Some(VoicePrompts {
            no_answer_prompt: None,
            ..VoicePrompts::zh()
        });
        // Only set no_answer_prompt to None, keep transfer and busy prompts

        let plan = config.to_plan();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // All agents no-answer, no no_answer_prompt configured -> should go directly to fallback
        stack.custom("agent_no_answer", serde_json::json!({}));
        stack.custom("agent_no_answer", serde_json::json!({}));
        stack.custom("agent_no_answer", serde_json::json!({}));

        // Should NOT play any prompt, just hangup
        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    #[tokio::test]
    async fn test_queue_no_answer_prompt_ring_timeout() {
        let mut config = build_queue_config_with_prompts();
        config.max_wait_secs = 0;
        let plan = config.to_plan();

        let app = QueueApp::new(plan, config);

        let mut stack = MockCallStack::run(Box::new(app), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Ring timeout triggers no-answer path (only 1 agent in simple queue).
        // A dialled ringing leg is CANCELLED first (LegRemove), then the
        // no-answer prompt plays.
        stack.timeout("agent_ring_timeout");

        let na_cmd = loop {
            let cmd = stack
                .next_cmd(2000)
                .await
                .expect("no-answer prompt Play");
            if matches!(cmd, CallCommand::LegRemove { .. }) {
                continue;
            }
            break cmd;
        };
        stack.audio_complete(play_track_id(&na_cmd));

        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    // ── Parallel queue: originate all agents, cancel rest on first answer ──

    #[tokio::test]
    async fn test_queue_parallel_originate_all_cancel_rest() {
        let config = build_parallel_queue_config();
        let plan = config.to_plan();
        let agents = config.agents.clone();
        assert_eq!(agents.len(), 2, "parallel queue should have 2 agents");

        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        // Answer
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // Play hold music
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Should originate calls to ALL agents in parallel
        let cmd0 = stack.next_cmd(2000).await.expect("LegAdd for agent1");
        let leg_id_0 = match &cmd0 {
            CallCommand::LegAdd { leg_id, .. } => {
                leg_id.clone().expect("LegAdd should have leg_id")
            }
            _ => panic!("expected LegAdd, got {cmd0:?}"),
        };

        let cmd1 = stack.next_cmd(2000).await.expect("LegAdd for agent2");
        let leg_id_1 = match &cmd1 {
            CallCommand::LegAdd { leg_id, .. } => {
                leg_id.clone().expect("LegAdd should have leg_id")
            }
            _ => panic!("expected LegAdd, got {cmd1:?}"),
        };

        // Simulate agent 1 answering first
        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent1@example.com", "agent_id": "agent-001", "leg_id": leg_id_0.to_string()}),
        );
        stack.assert_cmd(2000, "Bridge winner", |c| {
            matches!(c, CallCommand::Bridge { leg_a, leg_b, .. } if leg_a.as_str() == "caller" && leg_b == &leg_id_0)
        }).await;
        stack
            .assert_cmd(2000, "Resume caller", |c| {
                matches!(c, CallCommand::Unhold { leg_id } if leg_id.as_str() == "caller")
            })
            .await;

        // Bridging replaces hold music; only the losing agent needs cleanup.
        // Should cancel agent 2's leg via LegRemove (NOT agent 1's leg)
        let remove = stack.next_cmd(2000).await.expect("LegRemove");
        match &remove {
            CallCommand::LegRemove { leg_id, .. } => {
                assert_eq!(
                    format!("{leg_id:?}"),
                    format!("{leg_id_1:?}"),
                    "should remove the non-answering agent (agent 2)"
                );
            }
            other => panic!("expected LegRemove, got {other:?}"),
        }

        // Should exit (agent connected via LegAdd, bridge handled by SipSession)
        stack
            .join()
            .await
            .expect("should exit after agent connected (parallel)");
    }

    #[tokio::test]
    async fn test_queue_parallel_all_agents_busy_fallback() {
        let mut config = build_parallel_queue_config();
        config.fallback = Some(QueueFallbackAction::Failure(FailureAction::Hangup {
            code: Some(rsipstack::sip::StatusCode::TemporarilyUnavailable),
            reason: Some("All agents busy".to_string()),
        }));
        let plan = config.to_plan();

        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        // Answer
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // Play hold music
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Should originate calls to both agents
        let cmd0 = stack.next_cmd(2000).await.expect("LegAdd for agent1");
        let leg_id_0 = match &cmd0 {
            CallCommand::LegAdd { target, leg_id, .. } => {
                assert_eq!(target, "sip:agent1@example.com");
                leg_id.clone().expect("LegAdd should have leg_id")
            }
            other => panic!("expected LegAdd, got {other:?}"),
        };
        let cmd1 = stack.next_cmd(2000).await.expect("LegAdd for agent2");
        let leg_id_1 = match &cmd1 {
            CallCommand::LegAdd { target, leg_id, .. } => {
                assert_eq!(target, "sip:agent2@example.com");
                leg_id.clone().expect("LegAdd should have leg_id")
            }
            other => panic!("expected LegAdd, got {other:?}"),
        };

        // Both agents fail - ring timeout. The ringing INVITEs are CANCELLED
        // (the call leaves the dialing phase; softphones must stop ringing),
        // then the queue falls through to the fallback.
        stack.timeout("agent_ring_timeout");

        // The two ringing legs must be cancelled.
        let mut removed = Vec::new();
        // Should hit no-answer fallback (may see InjectAppEvent for
        // queue.agent_no_answer first — drain until both LegRemoves and the
        // Hangup arrived).
        let mut saw_hangup = false;
        for _ in 0..20 {
            match stack.next_cmd(2000).await {
                Some(CallCommand::LegRemove { leg_id, .. }) => removed.push(leg_id),
                Some(CallCommand::Hangup(_)) => { saw_hangup = true; break; }
                Some(CallCommand::InjectAppEvent { .. }) => continue,
                Some(other) => panic!("expected Hangup/LegRemove/InjectAppEvent, got {other:?}"),
                None => break,
            }
        }
        assert!(saw_hangup, "expected fallback hangup after ring timeout");
        for leg in [&leg_id_0, &leg_id_1] {
            assert!(
                removed.contains(leg),
                "ring timeout must CANCEL ringing leg {leg}, removed {removed:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_queue_parallel_waits_until_every_agent_fails() {
        let mut config = build_parallel_queue_config();
        config.fallback = Some(QueueFallbackAction::Failure(FailureAction::Hangup {
            code: Some(rsipstack::sip::StatusCode::TemporarilyUnavailable),
            reason: Some("All agents busy".to_string()),
        }));
        let plan = config.to_plan();

        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        let first = stack.next_cmd(2000).await.expect("first parallel LegAdd");
        let first_leg = match first {
            CallCommand::LegAdd {
                leg_id: Some(leg_id),
                ..
            } => leg_id,
            other => panic!("expected first LegAdd, got {other:?}"),
        };
        let second = stack.next_cmd(2000).await.expect("second parallel LegAdd");
        let second_leg = match second {
            CallCommand::LegAdd {
                leg_id: Some(leg_id),
                ..
            } => leg_id,
            other => panic!("expected second LegAdd, got {other:?}"),
        };

        stack.custom("agent_busy", serde_json::json!({"leg_id": first_leg.0}));
        assert!(
            stack.next_cmd(50).await.is_none(),
            "one failed parallel agent must not trigger fallback"
        );

        stack.custom("agent_busy", serde_json::json!({"leg_id": second_leg.0}));
        stack
            .assert_cmd(2000, "FallbackHangup", |c| {
                matches!(c, CallCommand::Hangup(_))
            })
            .await;
    }

    // ── Final Destination Prompt ──

    #[tokio::test]
    async fn test_final_destination_prompt_no_agents_plays_prompt() {
        let mut config = QueueConfig::default(); // no agents
        config.voice_prompts = Some(VoicePrompts {
            busy_prompt: None,
            final_destination_prompt: Some("final-dest.wav".into()),
            ..VoicePrompts::zh()
        });
        let plan = config.to_plan();

        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        // No agents → busy prompt is none → final destination prompt
        let final_cmd = stack.next_cmd(2000).await.expect("final prompt Play");

        // Final prompt audio completes → fallback (hangup)
        stack.audio_complete(play_track_id(&final_cmd));
        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;

        stack.join().await.unwrap();
    }

    // ── Escalation ──

    /// Cumulative escalation over a skill-group union: the primary agent's
    /// leg is ringing when the threshold fires — the check must be SKIPPED
    /// (in-flight offer runs to its terminal first); after the ring terminal
    /// the re-armed timer resolves the widened union and dials the new agent.
    #[tokio::test]
    async fn test_cumulative_escalation_does_not_crash() {
        use std::sync::Arc;

        let mut config = build_simple_queue_config();
        config.escalation_mode = crate::call::app::queue::EscalationMode::Cumulative;
        config.escalation_timeline = vec![crate::call::app::queue::EscalationStep {
            threshold_secs: 1,
            add_skill_group: "support2".to_string(),
            fair: false,
        }];
        config.skill_group = Some("support".to_string());

        // The widened union resolves to one new agent for support2.
        let registry = Arc::new(
            HookRecordingRegistry::new()
                .with_escalation_uris(vec![vec!["sip:l2agent@example.com".to_string()]]),
        );

        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry.clone())
            .with_call_id("call-001".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");

        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        // Caller is held (comfort media) while waiting for the primary leg.
        stack
            .assert_cmd(2000, "Hold", |c| matches!(c, CallCommand::Play { .. }))
            .await;
        stack.custom("dial_next_agent", serde_json::json!({}));
        let primary_cmd = stack.next_cmd(2000).await.expect("primary agent INVITE");
        let primary_leg = match &primary_cmd {
            CallCommand::LegAdd { leg_id, target, .. }
                if target.to_string().contains("agent1@example.com") =>
            {
                leg_id.clone()
            }
            other => panic!("expected primary agent leg, got {other:?}"),
        };

        // 振铃中（在途 offer）阈值到点 → 溢出必须被跳过：不拨宽、不消费 step。
        // 旧行为（已废弃）会在主腿振铃时把扩宽坐席一起拨出。
        stack.timeout("escalation_check");
        assert!(
            stack.next_cmd(300).await.is_none(),
            "escalation must be SKIPPED while the primary leg is ringing"
        );
        assert!(
            registry.escalation_calls.lock().unwrap().is_empty(),
            "a skipped check must not reach the registry"
        );

        // Ring terminal（no-answer）→ 回等待态 → 重新武装的定时器触发扩宽。
        // The auto-armed escalation timer must resolve the widened group and
        // dial the new agent — NOT hang up, even though the widened group
        // came back as a fresh union.
        stack.custom(
            "agent_no_answer",
            serde_json::json!({
                "leg_id": primary_leg,
                "agent_uri": "sip:agent1@example.com",
                "agent_id": "agent1",
                "reason": "timeout",
            }),
        );
        let mut widened_seen = false;
        for _ in 0..5 {
            match stack.next_cmd(2000).await {
                Some(CallCommand::LegAdd { ref target, .. })
                    if target.to_string().contains("l2agent@example.com") =>
                {
                    widened_seen = true;
                    break;
                }
                Some(_) => continue, // hold music / prompts around the re-entry
                None => break,
            }
        }
        assert!(
            widened_seen,
            "after the ring terminal the re-armed check must dial the widened agent"
        );

        // No Hangup and no spurious dial after the escalation.
        assert!(
            stack.next_cmd(1200).await.is_none(),
            "no Hangup or spurious dial after cumulative escalation"
        );

        // The registry saw exactly one escalation resolve with the right
        // skill group and the non-fair flag propagated.
        let calls = registry.escalation_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1, "exactly one escalation resolve");
        assert_eq!(calls[0].0, "skill-group:support");
        assert_eq!(calls[0].1, vec!["support2".to_string()]);
        assert!(!calls[0].2, "fair flag must be propagated as configured");

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── Escalation: auto-armed timer + fair union widening ──────────────

    /// AgentRegistry double that delegates presence duties to
    /// [`MemoryRegistry`] and records the escalation + skill-group lifecycle
    /// hook invocations for assertions.
    pub(crate) struct HookRecordingRegistry {
        pub(crate) exit_gate: Option<(tokio::sync::Notify, tokio::sync::Notify)>,
        scans: std::sync::atomic::AtomicUsize,
        inner: crate::call::app::agent_registry::memory::MemoryRegistry,
        ring_timeout: Option<Duration>,
        escalation_calls: std::sync::Mutex<Vec<(String, Vec<String>, bool)>>,
        /// `include_primary` flag of each resolve_escalation_targets call
        /// (same order as `escalation_calls`).
        escalation_include_primary: std::sync::Mutex<Vec<bool>>,
        /// (from_group, to_group) of each notify_group_switch call.
        group_switches: std::sync::Mutex<Vec<(String, String)>>,
        /// Every `target_uri` seen by resolve_target_with_policy.
        resolve_targets: std::sync::Mutex<Vec<String>>,
        /// URIs returned by resolve_escalation_targets (rotated per call so
        /// repeated invocations can be distinguished).
        escalation_uris: Vec<Vec<String>>,
        /// URIs returned by `resolve_target` / `resolve_target_with_policy`
        /// (rotated per call). When empty, falls through to `inner`.
        resolve_uris: Vec<Vec<String>>,
        resolve_calls: std::sync::Mutex<usize>,
        /// Late retry admission: target, call, priority, excluded agent ids.
        retry_resolves: std::sync::Mutex<Vec<(String, String, i32, Vec<String>)>>,
        release_requests: std::sync::Mutex<Vec<(String, String)>>,
        pub(crate) abandoned: std::sync::Mutex<Vec<(String, String, u64)>>,
        timeouts: std::sync::Mutex<Vec<(String, String, u64)>>,
        fallbacks: std::sync::Mutex<Vec<(String, String, String, String)>>,
        /// strict-FIFO gate hook counters (register/begin/release call ids).
        /// `fifo_registers` entries carry the priority the app passed so
        /// tests can pin the config→gate priority flow.
        fifo_registers: std::sync::Mutex<Vec<(String, String, i32)>>,
        /// Callers seen by `fifo_register_wait` (same order as registers).
        fifo_callers: std::sync::Mutex<Vec<String>>,
        fifo_begins: std::sync::Mutex<Vec<String>>,
        fifo_releases: std::sync::Mutex<Vec<String>>,
        /// 486 reconciliations seen by `note_agent_rejected`:
        /// (agent_id, call_id, policy_present).
        rejects: std::sync::Mutex<Vec<(String, String, bool)>>,
        /// Alerts seen by `emit_assign_failed_alert`.
        assign_alerts: std::sync::Mutex<Vec<crate::call::app::agent_registry::AssignFailedAlert>>,
        /// Whether the mock declares full skill-group dispatch support
        /// (`supports_skill_group_dispatch`). Mirrors the CC adapter — the
        /// queue app's `resolve_agents` re-resolve takes the adapter route
        /// only when this is set.
        skill_group_dispatch: bool,
    }

    impl HookRecordingRegistry {
        pub(crate) fn new() -> Self {
            Self {
                exit_gate: None,
                scans: Default::default(),
                inner: crate::call::app::agent_registry::memory::MemoryRegistry::new(),
                ring_timeout: None,
                escalation_calls: std::sync::Mutex::new(Vec::new()),
                escalation_include_primary: std::sync::Mutex::new(Vec::new()),
                group_switches: std::sync::Mutex::new(Vec::new()),
                resolve_targets: std::sync::Mutex::new(Vec::new()),
                escalation_uris: Vec::new(),
                resolve_uris: Vec::new(),
                resolve_calls: std::sync::Mutex::new(0),
                retry_resolves: std::sync::Mutex::new(Vec::new()),
                release_requests: std::sync::Mutex::new(Vec::new()),
                abandoned: std::sync::Mutex::new(Vec::new()),
                timeouts: std::sync::Mutex::new(Vec::new()),
                fallbacks: std::sync::Mutex::new(Vec::new()),
                fifo_registers: std::sync::Mutex::new(Vec::new()),
                fifo_callers: std::sync::Mutex::new(Vec::new()),
                fifo_begins: std::sync::Mutex::new(Vec::new()),
                fifo_releases: std::sync::Mutex::new(Vec::new()),
                rejects: std::sync::Mutex::new(Vec::new()),
                assign_alerts: std::sync::Mutex::new(Vec::new()),
                skill_group_dispatch: false,
            }
        }

        fn with_skill_group_dispatch(mut self, supported: bool) -> Self {
            self.skill_group_dispatch = supported;
            self
        }

        fn with_escalation_uris(mut self, uris: Vec<Vec<String>>) -> Self {
            self.escalation_uris = uris;
            self
        }

        fn with_resolve_uris(mut self, uris: Vec<Vec<String>>) -> Self {
            self.resolve_uris = uris;
            self
        }

        fn next_resolve_uris(&self) -> Option<Vec<String>> {
            if self.resolve_uris.is_empty() {
                return None;
            }
            let mut n = self.resolve_calls.lock().unwrap();
            let idx = (*n).min(self.resolve_uris.len() - 1);
            *n += 1;
            Some(self.resolve_uris[idx].clone())
        }
    }

    #[async_trait::async_trait]
    impl AgentRegistry for HookRecordingRegistry {
        async fn agents_ringing_for_call(&self, _: &str) -> Vec<String> {
            if let Some((entered, resume)) = &self.exit_gate
                && self
                    .scans
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    == 1
            {
                entered.notify_one();
                resume.notified().await;
            }
            Vec::new()
        }

        fn agent_ring_timeout(&self) -> Option<Duration> {
            self.ring_timeout
        }

        async fn register(
            &self,
            agent_id: String,
            display_name: String,
            uri: String,
            skills: Vec<String>,
            max_concurrency: u32,
        ) -> anyhow::Result<()> {
            self.inner
                .register(agent_id, display_name, uri, skills, max_concurrency)
                .await
        }

        async fn unregister(&self, agent_id: &str) -> anyhow::Result<()> {
            self.inner.unregister(agent_id).await
        }

        async fn release_call(&self, agent_id: &str, call_id: &str) -> bool {
            self.release_requests
                .lock()
                .unwrap()
                .push((agent_id.to_owned(), call_id.to_owned()));
            false
        }

        async fn get_agent(
            &self,
            agent_id: &str,
        ) -> Option<crate::call::app::agent_registry::AgentRecord> {
            self.inner.get_agent(agent_id).await
        }

        async fn list_agents(&self) -> Vec<crate::call::app::agent_registry::AgentRecord> {
            self.inner.list_agents().await
        }

        async fn update_presence(
            &self,
            agent_id: &str,
            new_state: crate::call::app::agent_registry::PresenceState,
        ) -> anyhow::Result<()> {
            self.inner.update_presence(agent_id, new_state).await
        }

        async fn find_available_agents(
            &self,
            required_skills: &[String],
        ) -> Vec<crate::call::app::agent_registry::AgentRecord> {
            self.inner.find_available_agents(required_skills).await
        }

        async fn select_agent(
            &self,
            required_skills: &[String],
            strategy: crate::call::app::agent_registry::RoutingStrategy,
        ) -> Option<crate::call::app::agent_registry::AgentRecord> {
            self.inner.select_agent(required_skills, strategy).await
        }

        async fn resolve_target(&self, target_uri: &str) -> Vec<String> {
            if let Some(uris) = self.next_resolve_uris() {
                return uris;
            }
            self.inner.resolve_target(target_uri).await
        }

        async fn resolve_target_with_policy(
            &self,
            target_uri: &str,
            _policy: Option<&str>,
            _call_id: &str,
        ) -> Vec<String> {
            self.resolve_targets
                .lock()
                .unwrap()
                .push(target_uri.to_string());
            if let Some(uris) = self.next_resolve_uris() {
                return uris;
            }
            self.inner
                .resolve_target_with_policy(target_uri, _policy, _call_id)
                .await
        }

        fn supports_skill_group_dispatch(&self) -> bool {
            self.skill_group_dispatch
        }

        async fn resolve_target_with_exclusions(
            &self,
            target_uri: &str,
            policy: Option<&str>,
            call_id: &str,
            priority: i32,
            excluded_agent_ids: &[String],
        ) -> Vec<String> {
            self.retry_resolves.lock().unwrap().push((
                target_uri.to_string(),
                call_id.to_string(),
                priority,
                excluded_agent_ids.to_vec(),
            ));
            let targets = self
                .resolve_target_with_priority(target_uri, policy, call_id, priority)
                .await;
            let mut admitted = Vec::new();
            for uri in targets {
                let agent_id = self
                    .inner
                    .find_agent_by_uri(&uri)
                    .await
                    .map(|agent| agent.agent_id)
                    .unwrap_or_else(|| uri.clone());
                if !excluded_agent_ids.contains(&agent_id) {
                    admitted.push(uri);
                }
            }
            admitted
        }

        async fn resolve_escalation_targets(
            &self,
            primary_target_uri: &str,
            add_group_ids: &[String],
            _call_id: &str,
            fair: bool,
            include_primary: bool,
            excluded_agent_ids: &[String],
        ) -> Vec<String> {
            self.escalation_calls.lock().unwrap().push((
                primary_target_uri.to_string(),
                add_group_ids.to_vec(),
                fair,
            ));
            self.escalation_include_primary
                .lock()
                .unwrap()
                .push(include_primary);
            let calls = self.escalation_calls.lock().unwrap().len();
            self.escalation_uris
                .get(calls - 1)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|uri| {
                    let id = crate::models::call_record::extract_sip_username(uri)
                        .unwrap_or_else(|| uri.clone());
                    !excluded_agent_ids.contains(&id)
                })
                .collect()
        }

        async fn fifo_register_wait(
            &self,
            queue_id: &str,
            call_id: &str,
            caller: &str,
            priority: i32,
        ) {
            self.fifo_registers
                .lock()
                .unwrap()
                .push((queue_id.to_string(), call_id.to_string(), priority));
            self.fifo_callers
                .lock()
                .unwrap()
                .push(caller.to_string());
        }

        async fn fifo_begin_dispatch(&self, call_id: &str) {
            self.fifo_begins.lock().unwrap().push(call_id.to_string());
        }

        async fn fifo_release_dispatch(&self, call_id: &str) {
            self.fifo_releases.lock().unwrap().push(call_id.to_string());
        }

        async fn notify_call_abandoned(
            &self,
            call_id: &str,
            queue_id: &str,
            waited_secs: u64,
            _skill_groups: &[String],
        ) {
            self.abandoned.lock().unwrap().push((
                call_id.to_string(),
                queue_id.to_string(),
                waited_secs,
            ));
        }

        async fn notify_group_switch(&self, _call_id: &str, from_group: &str, to_group: &str) {
            self.group_switches
                .lock()
                .unwrap()
                .push((from_group.to_string(), to_group.to_string()));
        }

        async fn notify_call_timeout(&self, call_id: &str, queue_id: &str, waited_secs: u64) {
            self.timeouts.lock().unwrap().push((
                call_id.to_string(),
                queue_id.to_string(),
                waited_secs,
            ));
        }

        async fn notify_call_fallback(
            &self,
            call_id: &str,
            queue_id: &str,
            reason: &str,
            action: &str,
        ) {
            self.fallbacks.lock().unwrap().push((
                call_id.to_string(),
                queue_id.to_string(),
                reason.to_string(),
                action.to_string(),
            ));
        }

        async fn note_agent_rejected(
            &self,
            agent_id: &str,
            call_id: &str,
            policy: Option<&crate::call::app::agent_registry::AgentRingPolicy>,
        ) -> crate::call::app::agent_registry::AgentRejectOutcome {
            self.rejects.lock().unwrap().push((
                agent_id.to_string(),
                call_id.to_string(),
                policy.is_some(),
            ));
            self.inner
                .note_agent_rejected(agent_id, call_id, policy)
                .await
        }

        async fn emit_assign_failed_alert(
            &self,
            info: &crate::call::app::agent_registry::AssignFailedAlert,
        ) {
            self.assign_alerts.lock().unwrap().push(info.clone());
        }
    }

    /// The escalation timer must arm itself in `on_enter` and fire WITHOUT
    /// any manual `stack.timeout("escalation_check")` — the dormant-path
    /// regression (timer only ever re-armed after firing) is exactly what
    /// this test forbids. While the primary leg is ringing the check is
    /// skipped; the re-armed timer fires after the ring terminal.
    #[tokio::test]
    async fn test_escalation_timer_auto_arms_and_widens_fairly() {
        use std::sync::Arc;
        let (logs, _log_guard, _interest_guard) = capture_queue_logs();

        let mut config = build_simple_queue_config();
        config.escalation_mode = crate::call::app::queue::EscalationMode::Cumulative;
        config.escalation_timeline = vec![crate::call::app::queue::EscalationStep {
            threshold_secs: 1,
            add_skill_group: "support_l2".to_string(),
            fair: true,
        }];
        config.skill_group = Some("support".to_string());

        // Union resolve returns the already-dialled primary FIRST plus one
        // widened agent — cumulative escalation must skip the duplicate
        // primary leg and dial only the new agent.
        let registry = Arc::new(HookRecordingRegistry::new().with_escalation_uris(vec![vec![
            "sip:agent1@example.com".to_string(), // primary, already ringing
            "sip:l2agent@example.com".to_string(), // widened fair pick
        ]]));

        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry.clone())
            .with_call_id("call-esc-1".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");

        // on_enter: answer + hold music + dial the primary agent (no manual
        // timer fire). Sequential dialing is kicked off by the production
        // execute_flow's "dial_next_agent" injection.
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "Hold", |c| matches!(c, CallCommand::Play { .. }))
            .await;
        stack.custom("dial_next_agent", serde_json::json!({}));
        let primary_cmd = stack.next_cmd(2000).await.expect("primary agent INVITE");
        let primary_leg = match &primary_cmd {
            CallCommand::LegAdd { leg_id, target, .. }
                if target.to_string().contains("agent1@example.com") =>
            {
                leg_id.clone()
            }
            other => panic!("expected primary agent leg, got {other:?}"),
        };

        // The auto-armed timer fires after the 1s threshold — but the primary
        // leg is RINGING: the check must be skipped (in-flight offer runs to
        // its terminal), no resolve, no widened dial.
        assert!(
            stack.next_cmd(1200).await.is_none(),
            "escalation must be SKIPPED while the primary leg is ringing"
        );
        assert!(
            registry.escalation_calls.lock().unwrap().is_empty(),
            "a skipped check must not reach the registry"
        );

        // Ring terminal (no-answer) → back to wait retention → the re-armed
        // timer resolves the widened union and dials ONLY the new agent (the
        // duplicate primary leg is filtered out).
        stack.custom(
            "agent_no_answer",
            serde_json::json!({
                "leg_id": primary_leg,
                "agent_uri": "sip:agent1@example.com",
                "agent_id": "agent1",
                "reason": "timeout",
            }),
        );
        let mut widened_seen = false;
        for _ in 0..5 {
            match stack.next_cmd(2000).await {
                Some(CallCommand::LegAdd { ref target, .. })
                    if target.to_string().contains("l2agent@example.com") =>
                {
                    widened_seen = true;
                    break;
                }
                Some(_) => continue,
                None => break,
            }
        }
        assert!(
            widened_seen,
            "after the ring terminal the re-armed timer must widen fairly"
        );

        // No further LegAdd beyond the two above within a quiet window.
        assert!(
            stack.next_cmd(1200).await.is_none(),
            "no duplicate primary leg or spurious dial after escalation"
        );

        // The addon saw the fair union resolve with the primary group + step.
        let calls = registry.escalation_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1, "exactly one escalation resolve");
        assert_eq!(calls[0].0, "skill-group:support");
        assert_eq!(calls[0].1, vec!["support_l2".to_string()]);
        assert!(calls[0].2, "fair flag must reach the registry");

        assert_queue_log_call(
            &logs,
            "call-esc-1",
            &[
                "Queue: entering queue application",
                "Queue: escalation triggered",
            ],
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// Once every timeline step has triggered the escalation timer stops
    /// re-arming — no idle wake-ups for the rest of the call. While the
    /// primary leg is ringing the check is skipped; the step is consumed
    /// only after the ring terminal returns the call to wait retention.
    #[tokio::test]
    async fn test_escalation_timer_stops_after_all_steps() {
        use std::sync::Arc;

        let mut config = build_simple_queue_config();
        config.escalation_mode = crate::call::app::queue::EscalationMode::Cumulative;
        config.escalation_timeline = vec![crate::call::app::queue::EscalationStep {
            threshold_secs: 1,
            add_skill_group: "support_l2".to_string(),
            fair: true,
        }];
        config.skill_group = Some("support".to_string());

        let registry = Arc::new(
            HookRecordingRegistry::new()
                .with_escalation_uris(vec![vec!["sip:l2agent@example.com".to_string()]]),
        );

        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry.clone())
            .with_call_id("call-esc-2".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "Hold", |c| matches!(c, CallCommand::Play { .. }))
            .await;
        stack.custom("dial_next_agent", serde_json::json!({}));
        let primary_cmd = stack.next_cmd(2000).await.expect("primary agent INVITE");
        let primary_leg = match &primary_cmd {
            CallCommand::LegAdd { leg_id, .. } => leg_id.clone(),
            other => panic!("expected primary agent leg, got {other:?}"),
        };

        // The primary leg is ringing: the 1s threshold fires while the offer
        // is in flight — the check must be SKIPPED.
        assert!(
            stack.next_cmd(1200).await.is_none(),
            "escalation must be SKIPPED while the primary leg is ringing"
        );
        assert!(
            registry.escalation_calls.lock().unwrap().is_empty(),
            "a skipped check must not reach the registry"
        );

        // Ring terminal → wait retention → the re-armed timer consumes the
        // step (widened dial).
        stack.custom(
            "agent_no_answer",
            serde_json::json!({
                "leg_id": primary_leg,
                "agent_uri": "sip:agent1@example.com",
                "agent_id": "agent1",
                "reason": "timeout",
            }),
        );
        let mut widened_seen = false;
        for _ in 0..5 {
            match stack.next_cmd(2000).await {
                Some(CallCommand::LegAdd { ref target, .. })
                    if target.to_string().contains("l2agent@example.com") =>
                {
                    widened_seen = true;
                    break;
                }
                Some(_) => continue,
                None => break,
            }
        }
        assert!(
            widened_seen,
            "after the ring terminal the re-armed timer must consume the step"
        );

        // The historical behavior re-armed a 10s wake-up forever even after
        // the last step; give the timer ample time to misfire.
        assert!(
            stack.next_cmd(2000).await.is_none(),
            "escalation must not re-check after the last step triggered"
        );
        assert_eq!(
            registry.escalation_calls.lock().unwrap().len(),
            1,
            "no additional escalation resolves after the timeline is done"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// Replace-mode escalation over a skill-group union: while the primary
    /// leg is ringing the check is SKIPPED; after the ring terminal the
    /// widened resolve returns the already-dialled primary agent plus a new
    /// agent — Replace must (1) skip the duplicate primary and (2) dial ONLY
    /// the new agent (the ring terminal already released the primary leg).
    #[tokio::test]
    async fn test_escalation_replace_mode_defers_while_ringing_then_dials_union() {
        use std::sync::Arc;

        let mut config = build_simple_queue_config();
        config.escalation_mode = crate::call::app::queue::EscalationMode::Replace;
        config.escalation_timeline = vec![crate::call::app::queue::EscalationStep {
            threshold_secs: 1,
            add_skill_group: "support_l2".to_string(),
            fair: true,
        }];
        config.skill_group = Some("support".to_string());

        let registry = Arc::new(HookRecordingRegistry::new().with_escalation_uris(vec![vec![
            "sip:agent1@example.com".to_string(), // primary, already ringing
            "sip:l2agent@example.com".to_string(), // widened fair pick
        ]]));

        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry.clone())
            .with_call_id("call-esc-replace".to_string());

        let ctx = queue_test_context("queue_agent_ringback_enabled = true\n");
        let mut stack = MockCallStack::run_with_context(Box::new(queue), ctx);

        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "Hold", |c| matches!(c, CallCommand::Play { .. }))
            .await;
        stack.custom("dial_next_agent", serde_json::json!({}));
        let primary_cmd = stack.next_cmd(2000).await.expect("primary agent INVITE");
        let primary_leg = match primary_cmd {
            CallCommand::LegAdd { leg_id, .. } => leg_id,
            other => panic!("expected primary agent leg, got {other:?}"),
        };
        stack.custom("agent_ringing", serde_json::json!({ "leg_id": primary_leg }));
        let ringback = stack.next_cmd(2000).await.expect("agent ringback");
        assert_eq!(play_path(&ringback), crate::call::DEFAULT_QUEUE_HOLD_AUDIO);

        // Replace escalation fires while the primary leg is RINGING: the
        // check must be SKIPPED — no LegRemove, no widened dial (an in-flight
        // offer runs to its terminal first).
        stack.timeout("escalation_check");
        assert!(
            stack.next_cmd(300).await.is_none(),
            "replace escalation must be SKIPPED while the primary leg is ringing"
        );
        assert!(
            registry.escalation_calls.lock().unwrap().is_empty(),
            "a skipped check must not reach the registry"
        );

        // Ring terminal (no-answer) → back to wait retention → the re-armed
        // timer runs the Replace step: the (now released) primary has no
        // pending leg left, the widened agent is dialled.
        stack.custom(
            "agent_no_answer",
            serde_json::json!({
                "leg_id": primary_leg,
                "agent_uri": "sip:agent1@example.com",
                "agent_id": "agent1",
                "reason": "timeout",
            }),
        );
        let mut widened_seen = false;
        for _ in 0..5 {
            match stack.next_cmd(2000).await {
                Some(CallCommand::LegAdd { ref target, .. })
                    if target.to_string().contains("l2agent@example.com") =>
                {
                    widened_seen = true;
                    break;
                }
                Some(_) => continue, // hold music / prompts around the re-entry
                None => break,
            }
        }
        assert!(
            widened_seen,
            "after the ring terminal the re-armed timer must dial the widened agent"
        );
        assert!(
            stack.next_cmd(1200).await.is_none(),
            "replace escalation must not re-dial the removed primary"
        );
        assert_eq!(
            registry.escalation_calls.lock().unwrap().len(),
            1,
            "exactly one union resolve for the replace step"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    #[tokio::test]
    async fn test_post_escalation_grace_uses_registry_ring_timeout() {
        for backend_timeout in [None, Some(Duration::from_millis(600))] {
            let mut config = build_simple_queue_config();
            config.ring_timeout = Some(Duration::from_millis(100));
            config.max_wait_secs = 999;
            let mut registry = HookRecordingRegistry::new();
            registry.ring_timeout = backend_timeout;
            let mut queue = QueueApp::new(config.to_plan(), config)
                .with_agent_registry(Arc::new(registry));
            queue.escalated_groups = vec!["overflow".into()];
            let mut stack = MockCallStack::run(Box::new(queue), "caller", "support");
            stack.enter().await;
            stack.assert_cmd(2000, "answer", |c| matches!(c, CallCommand::Answer { .. })).await;
            stack.drain_cmds();
            stack.timeout("max_wait_timeout");
            let started = Instant::now();
            loop {
                if matches!(stack.next_cmd(1500).await, Some(CallCommand::Hangup { .. })) {
                    break;
                }
                assert!(started.elapsed() < Duration::from_secs(2), "grace must eventually fall back");
            }
            if backend_timeout.is_some() {
                assert!(started.elapsed() >= Duration::from_millis(500),
                    "the route timeout must not cut short the backend ring window");
            } else {
                assert!(started.elapsed() < Duration::from_millis(500),
                    "a backend without a timeout must retain the route window");
            }
            stack.cancel();
            let _ = stack.join().await;
        }
    }

    /// `next_escalation_check_delay` clamps long thresholds to the 10s
    /// polling cadence, floors short ones at 1s, and stops (None) once every
    /// step has triggered.
    #[tokio::test]
    async fn test_next_escalation_check_delay_clamps_and_stops() {
        let mut config = build_simple_queue_config();
        config.escalation_timeline = vec![
            crate::call::app::queue::EscalationStep {
                threshold_secs: 1,
                add_skill_group: "l1".to_string(),
                fair: false,
            },
            crate::call::app::queue::EscalationStep {
                threshold_secs: 3600,
                add_skill_group: "far_away".to_string(),
                fair: false,
            },
        ];

        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config.clone());
        // Freshly enqueued: the earliest un-triggered threshold is 1s away.
        assert_eq!(
            queue.next_escalation_check_delay(),
            Some(Duration::from_secs(1)),
            "1s threshold must fire at the 1s floor"
        );

        // Only a far step left: degrade to the 10s polling cadence.
        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config.clone());
        queue.escalated_groups = vec!["l1".to_string()];
        assert_eq!(
            queue.next_escalation_check_delay(),
            Some(Duration::from_secs(10)),
            "3600s threshold must clamp to 10s"
        );

        // Every step triggered: the timer stops re-arming.
        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue.escalated_groups = vec!["l1".to_string(), "far_away".to_string()];
        assert_eq!(
            queue.next_escalation_check_delay(),
            None,
            "no wake-up after every step has triggered"
        );
    }

    /// Sequential mode measures stage-relative dwell: after a stage switch
    /// the NEXT threshold is evaluated against `stage_started_at`, not
    /// `enqueued_at`. The two timings diverge when enqueue is old but the
    /// stage just reset — entry-relative would fire immediately.
    #[tokio::test]
    async fn test_sequential_stage_timer_is_stage_relative() {
        let mut config = build_simple_queue_config();
        config.escalation_mode = crate::call::app::queue::EscalationMode::Sequential;
        config.escalation_timeline = vec![
            crate::call::app::queue::EscalationStep {
                threshold_secs: 1,
                add_skill_group: "stage_b".to_string(),
                fair: false,
            },
            crate::call::app::queue::EscalationStep {
                threshold_secs: 60,
                add_skill_group: "stage_c".to_string(),
                fair: false,
            },
        ];

        // Sequential: enqueue happened 120s ago, but stage_c's dwell timer
        // JUST reset at the switch to stage_b → 60s stage dwell clamps to the
        // 10s poll (entry-relative would compute 60-120 → fire in 1s).
        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config.clone());
        queue.enqueued_at = Some(Instant::now() - Duration::from_secs(120));
        queue.stage_started_at = Some(Instant::now());
        queue.escalated_groups = vec!["stage_b".to_string()];
        assert_eq!(
            queue.next_escalation_check_delay(),
            Some(Duration::from_secs(10)),
            "stage-relative dwell (60s from reset) clamps to the 10s poll"
        );

        // Regression guard: Replace keeps ENTRY-relative semantics — the same
        // 120s-old enqueue must fire the 60s threshold at the 1s floor.
        let mut replace_config = config.clone();
        replace_config.escalation_mode = crate::call::app::queue::EscalationMode::Replace;
        let plan = replace_config.to_plan();
        let mut queue = QueueApp::new(plan, replace_config);
        queue.enqueued_at = Some(Instant::now() - Duration::from_secs(120));
        queue.escalated_groups = vec!["stage_b".to_string()];
        assert_eq!(
            queue.next_escalation_check_delay(),
            Some(Duration::from_secs(1)),
            "replace mode keeps entry-relative timeline"
        );
    }

    /// Sequential overflow: after the stage dwell elapses the call LEAVES the
    /// current group (queue_left{overflow}) and re-queues into the next one
    /// (queue_overflow_joined), the dispatcher sees the paired group switch,
    /// and the session meta moves to the newly joined group
    /// ("排了哪个队列就设置哪个").
    #[tokio::test]
    async fn test_sequential_overflow_switches_stage() {
        use crate::rwi::auth::RwiIdentity;
        use std::sync::Arc;

        let mut gw = crate::rwi::gateway::RwiGateway::new();
        let sid = gw
            .create_session(RwiIdentity {
                token: "t".into(),
                scopes: vec![],
            })
            .read()
            .id
            .clone();
        let (gws_tx, mut gws_rx) = tokio::sync::mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, gws_tx);
        let gw = Arc::new(parking_lot::RwLock::new(gw));

        let mut config = build_simple_queue_config();
        config.escalation_mode = crate::call::app::queue::EscalationMode::Sequential;
        config.escalation_timeline = vec![crate::call::app::queue::EscalationStep {
            threshold_secs: 0,
            add_skill_group: "support_l2".to_string(),
            fair: false,
        }];
        config.skill_group = Some("support".to_string());
        config.skill_routing_enabled = true;
        // No dialable agents → the app enters wait retention and stays there
        // across the stage switch (the switch itself needs no candidates).
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);

        let registry = Arc::new(HookRecordingRegistry::new());
        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry.clone())
            .with_call_id("call-seq-1".to_string());

        let mut ctx = crate::call::app::ApplicationContext::new(
            sea_orm::DatabaseConnection::default(),
            crate::call::app::CallInfo {
                session_id: "test-session".into(),
                caller: "1001".into(),
                callee: "1002".into(),
                direction: "inbound".into(),
                started_at: chrono::Utc::now(),
                sip_headers: Default::default(),
                route_name: None,
            },
            Arc::new(crate::config::Config::default()),
            reqwest::Client::new(),
        );
        ctx.rwi_gateway = Some(gw);

        let mut stack = MockCallStack::run_with_context(Box::new(queue), ctx);
        stack.enter().await;
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        // Dwell elapsed → fire the escalation check.
        stack.timeout("escalation_check");
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Consume pending commands (records UpdateQueueMeta, skips it).
        stack.drain_cmds();

        // Dispatcher saw the paired switch (primary → overflow stage).
        assert_eq!(
            registry.group_switches.lock().unwrap().clone(),
            vec![("support".to_string(), "support_l2".to_string())],
            "sequential switch must notify the dispatcher (from, to)"
        );
        // Resolution dials ONLY the new group — the previous stage is left.
        assert_eq!(
            registry.escalation_include_primary.lock().unwrap().clone(),
            vec![false],
            "sequential resolve must exclude the primary group"
        );
        // Session meta now reports the newly joined group.
        assert_eq!(
            stack.queue_meta_updates.lock().unwrap().clone(),
            vec![(None, None, Some("support_l2".to_string()))],
            "UpdateQueueMeta must move the session to the overflow group"
        );
        // An overflow re-dispatch is NOT an abandonment (vendor acceptance
        // 2026-12-28): no dispatcher notification, and the RWI audit below
        // pins the only queue_left to the {overflow} stage change.
        assert!(
            registry.abandoned.lock().unwrap().is_empty(),
            "an overflow re-dispatch must not notify abandoned"
        );

        // RWI event order: queue_left{overflow} THEN queue_overflow_joined.
        let mut events: Vec<(String, serde_json::Value)> = Vec::new();
        for _ in 0..40 {
            while let Ok(v) = gws_rx.try_recv() {
                let t = v.get("event_type").and_then(|e| e.as_str()).unwrap_or("");
                if t == "queue_left" || t == "queue_overflow_joined" {
                    events.push((t.to_string(), v));
                }
            }
            if events.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            events.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
            vec!["queue_left", "queue_overflow_joined"],
            "leave-current then join-overflow, in that order: {events:?}"
        );
        assert_eq!(
            events[0].1["reason"].as_str(),
            Some("overflow"),
            "stage switch leaves with reason=overflow"
        );
        assert_eq!(
            events[0].1["skill_groups"],
            serde_json::json!(["support"]),
            "the leave event lists groups queued SO FAR (primary only)"
        );
        assert_eq!(
            events[1].1["skill_group"].as_str(),
            Some("support_l2"),
            "overflow join announces the newly queued group"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// Sequential stage timer resets at every switch: right after switching
    /// to stage B (60s dwell), the next check must NOT advance to stage C —
    /// entry-relative timing would have advanced immediately.
    #[tokio::test]
    async fn test_sequential_no_immediate_second_switch() {
        use std::sync::Arc;
        let mut config = build_simple_queue_config();
        config.escalation_mode = crate::call::app::queue::EscalationMode::Sequential;
        config.escalation_timeline = vec![
            crate::call::app::queue::EscalationStep {
                threshold_secs: 0,
                add_skill_group: "stage_b".to_string(),
                fair: false,
            },
            crate::call::app::queue::EscalationStep {
                threshold_secs: 60,
                add_skill_group: "stage_c".to_string(),
                fair: false,
            },
        ];
        config.skill_group = Some("support".to_string());
        config.skill_routing_enabled = true;
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);

        let registry = Arc::new(HookRecordingRegistry::new());
        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry.clone())
            .with_call_id("call-seq-2".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack.enter().await;
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        stack.timeout("escalation_check");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            registry.group_switches.lock().unwrap().len(),
            1,
            "first switch (support → stage_b)"
        );

        // Fire again IMMEDIATELY: stage_c's 60s dwell just reset, so nothing
        // may switch. (Entry-relative timing would switch here — that is the
        // regression this test forbids.)
        stack.timeout("escalation_check");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            registry.group_switches.lock().unwrap().len(),
            1,
            "stage timer reset — no immediate second switch"
        );
        // current_group moved to stage_b; wait retention polls resolve THAT.
        assert_eq!(
            registry.resolve_targets.lock().unwrap().last().is_none()
                || registry.resolve_targets.lock().unwrap().is_empty(),
            true,
            "precondition: nothing polled yet"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// After sequential switches, a later wait-retention poll must resolve
    /// the CURRENT stage group (skill-group:stage_b), not the primary.
    #[tokio::test]
    async fn test_sequential_wait_retention_polls_current_stage() {
        use std::sync::Arc;
        let mut config = build_simple_queue_config();
        config.escalation_mode = crate::call::app::queue::EscalationMode::Sequential;
        config.escalation_timeline = vec![crate::call::app::queue::EscalationStep {
            threshold_secs: 0,
            add_skill_group: "stage_b".to_string(),
            fair: false,
        }];
        config.skill_group = Some("support".to_string());
        config.skill_routing_enabled = true;
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);

        let registry = Arc::new(HookRecordingRegistry::new());
        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry.clone())
            .with_call_id("call-seq-3".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack.enter().await;
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        // Switch to stage_b.
        stack.timeout("escalation_check");
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Wait-retention poll after the switch.
        stack.timeout("queue_retry");
        tokio::time::sleep(Duration::from_millis(150)).await;
        let targets = registry.resolve_targets.lock().unwrap().clone();
        assert!(
            targets.iter().any(|t| t == "skill-group:stage_b"),
            "retention poll must target the CURRENT stage group, got {targets:?}"
        );
        assert!(
            targets
                .iter()
                .all(|t| t != "skill-group:support"),
            "after a sequential switch the departed stage must NEVER be polled again, got {targets:?}"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// Cumulative escalation consumes its step ONE-SHOT even when the widened
    /// resolve came back empty (overflow group all busy at the trigger), and
    /// the escalation timer stops re-arming after the last step. The
    /// wait-retention poll must therefore WIDEN to the escalated overflow
    /// group: once its agents turn schedulable, the poll offers them instead
    /// of waiting on the primary group forever. Regression for the
    /// one-shot-consumption gap ("overflow fired but nobody ever rang").
    #[tokio::test]
    async fn test_wait_retention_polls_escalated_group_after_trigger() {
        use std::sync::Arc;
        let mut config = build_simple_queue_config();
        config.escalation_mode = crate::call::app::queue::EscalationMode::Cumulative;
        config.escalation_timeline = vec![crate::call::app::queue::EscalationStep {
            threshold_secs: 0,
            add_skill_group: "support_l2".to_string(),
            fair: true,
        }];
        config.skill_group = Some("support".to_string());
        config.skill_routing_enabled = true;
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);

        // Overflow resolve AT the trigger returns NOTHING (the group was all
        // busy). Poll resolves: the 1st wait-retention poll of the primary
        // group is empty; every later poll returns the overflow agent —
        // modelling the overflow agent turning Idle after the trigger.
        let registry = Arc::new(
            HookRecordingRegistry::new()
                .with_resolve_uris(vec![vec![], vec!["sip:l2agent@example.com".to_string()]]),
        );
        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry.clone())
            .with_call_id("call-ovf-recovery".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack.enter().await;
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        // Trigger the escalation: the widened union resolves EMPTY — the step
        // is consumed, the timer stops, and NO leg is dialed from it.
        stack.timeout("escalation_check");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            registry.escalation_calls.lock().unwrap().len(),
            1,
            "escalation fired exactly once"
        );
        assert!(
            registry
                .escalation_include_primary
                .lock()
                .unwrap()
                .first()
                .copied()
                .unwrap_or(false),
            "cumulative widening must include the primary group"
        );
        stack.drain_cmds();

        // Wait-retention poll: primary group still empty → the widened poll
        // hits the escalated overflow group and offers its now-idle agent.
        stack.timeout("queue_retry");
        let mut dial = None;
        for _ in 0..4 {
            match stack.next_cmd(2000).await {
                Some(cmd) => {
                    if matches!(&cmd, CallCommand::LegAdd { target, .. }
                        if target.contains("l2agent@example.com"))
                    {
                        dial = Some(cmd);
                        break;
                    }
                }
                None => break,
            }
        }
        let dial = dial.expect("overflow agent must be offered from the escalated group");
        assert!(
            matches!(&dial, CallCommand::LegAdd { target, .. }
                if target.contains("l2agent@example.com")),
            "wait retention must dial the escalated overflow group's agent, got {dial:?}"
        );
        let targets = registry.resolve_targets.lock().unwrap().clone();
        assert!(
            targets.iter().any(|t| t == "skill-group:support_l2"),
            "retention poll must widen to the escalated overflow group, got {targets:?}"
        );
        assert!(
            targets.first().map(String::as_str) == Some("skill-group:support"),
            "the call's own group must still be polled first, got {targets:?}"
        );

        let CallCommand::LegAdd { leg_id, .. } = dial else {
            unreachable!();
        };
        stack.custom("agent_connected", serde_json::json!({
            "leg_id": leg_id,
            "agent_uri": "sip:l2agent@example.com",
            "agent_id": "l2agent",
        }));
        while stack.next_cmd(2000).await.is_some() {}
        let offer = stack.trace_events.iter()
            .find(|event| event.message.starts_with("Offering call to agent l2agent"))
            .expect("overflow offer trace was written");
        let connected = stack.trace_events.iter()
            .find(|event| event.message == "Agent l2agent connected")
            .expect("overflow answer trace was written");
        for event in [offer, connected] {
            let detail = event.detail.as_ref().unwrap();
            assert_eq!(detail["skill_group"], "support_l2");
            assert_eq!(detail["attempt"], 1);
        }
        stack.join().await.unwrap();
    }

    async fn overflow_offer_blocks_retry_and_next_escalation_before_180(
        mode: crate::call::app::queue::EscalationMode,
    ) {
        use crate::call::app::queue::EscalationStep;
        {
            let mut config = build_simple_queue_config();
            config.skill_group = Some("primary".into());
            config.skill_routing_enabled = true;
            config.agents.clear();
            config.strategy = DialStrategy::Sequential(vec![]);
            config.retry_interval_secs = 3600;
            config.escalation_mode = mode.clone();
            config.escalation_timeline = vec![
                EscalationStep {
                    threshold_secs: 0,
                    add_skill_group: "overflow".into(),
                    fair: false,
                },
                EscalationStep {
                    threshold_secs: 0,
                    add_skill_group: "last".into(),
                    fair: false,
                },
            ];
            let registry = Arc::new(
                HookRecordingRegistry::new()
                    .with_resolve_uris(vec![vec![]])
                    .with_escalation_uris(vec![
                        vec!["sip:overflow@example.com".into()],
                        vec!["sip:last@example.com".into()],
                    ]),
            );
            let queue = QueueApp::new(config.to_plan(), config)
                .with_agent_registry(registry.clone())
                .with_call_id("overflow-before-180".into());
            let mut stack = MockCallStack::run(Box::new(queue), "caller", "primary");
            stack
                .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
                .await;
            stack.timeout("escalation_check");
            let offered_leg = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(CallCommand::LegAdd {
                        target,
                        leg_id: Some(leg),
                        ..
                    }) = stack.next_cmd(100).await
                    {
                        assert!(target.contains("overflow@"));
                        break leg;
                    }
                }
            })
            .await
            .expect("overflow offer");
            let resolves = registry.resolve_targets.lock().unwrap().len();
            stack.timeout("queue_retry");
            stack.timeout("escalation_check");
            assert!(
                stack.next_cmd(200).await.is_none(),
                "{mode:?}: an offer before 180 must remain the only leg"
            );
            assert_eq!(
                registry.escalation_calls.lock().unwrap().len(),
                1,
                "{mode:?}: no second reservation"
            );
            assert_eq!(
                registry.resolve_targets.lock().unwrap().len(),
                resolves,
                "{mode:?}: retry must not resolve while dialing"
            );
            stack.timeout("agent_ring_timeout");
            stack.assert_cmd(2000, "original overflow ring timer", |c| matches!(c, CallCommand::LegRemove { leg_id, .. } if leg_id == &offered_leg)).await;
            stack.cancel();
            let _ = stack.join().await;
        }
    }

    #[tokio::test]
    async fn adversarial_cumulative_offer_before_180() {
        overflow_offer_blocks_retry_and_next_escalation_before_180(
            crate::call::app::queue::EscalationMode::Cumulative,
        )
        .await;
    }
    #[tokio::test]
    async fn adversarial_replace_offer_before_180() {
        overflow_offer_blocks_retry_and_next_escalation_before_180(
            crate::call::app::queue::EscalationMode::Replace,
        )
        .await;
    }
    #[tokio::test]
    async fn adversarial_sequential_offer_before_180() {
        overflow_offer_blocks_retry_and_next_escalation_before_180(
            crate::call::app::queue::EscalationMode::Sequential,
        )
        .await;
    }

    #[tokio::test]
    async fn adversarial_comfort_completion_keeps_inflight_offer_exclusive() {
        use crate::call::app::queue::EscalationStep;
        let mut config = build_simple_queue_config();
        config.skill_group = Some("primary".into());
        config.escalation_timeline = vec![EscalationStep {
            threshold_secs: 0,
            add_skill_group: "overflow".into(),
            fair: false,
        }];
        config.voice_prompts = Some(VoicePrompts {
            comfort_prompts: vec![crate::call::ComfortPrompt {
                audio_file: "comfort.wav".into(),
                interval_secs: 0,
            }],
            ..Default::default()
        });
        let registry = Arc::new(
            HookRecordingRegistry::new()
                .with_resolve_uris(vec![vec![]])
                .with_escalation_uris(vec![vec!["sip:overflow@example.com".into()]]),
        );
        let queue = QueueApp::new(config.to_plan(), config)
            .with_call_id("comfort-offer-call".into())
            .with_agent_registry(registry.clone());
        let mut stack = MockCallStack::run_with_context(
            Box::new(queue),
            queue_test_context(
                "queue_comfort_prompt_enabled = true\nqueue_transfer_prompt_enabled = false",
            ),
        );
        stack
            .assert_cmd(2000, "answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        let hold = stack.next_cmd(2000).await.expect("hold music");
        stack.custom("dial_next_agent", serde_json::json!({}));
        stack
            .assert_cmd(2000, "primary INVITE", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;
        stack.audio_complete(play_track_id(&hold));
        let comfort = stack.next_cmd(2000).await.expect("comfort prompt");
        assert_eq!(play_path(&comfort), "comfort.wav");
        stack.audio_complete(play_track_id(&comfort));
        let hold = stack
            .next_cmd(2000)
            .await
            .expect("hold resumes after comfort");
        assert_eq!(play_path(&hold), "sounds/hold_music.wav");
        let resolves = registry.resolve_targets.lock().unwrap().len();
        stack.timeout("queue_retry");
        stack.timeout("escalation_check");
        assert!(
            stack.next_cmd(200).await.is_none(),
            "comfort playback must preserve the only in-flight leg"
        );
        assert_eq!(registry.resolve_targets.lock().unwrap().len(), resolves);
        assert!(registry.escalation_calls.lock().unwrap().is_empty());
        stack.cancel();
        let _ = stack.join().await;
    }

    async fn stale_terminal_keeps_next_offer(terminal: &str) {
        let mut config = build_sequential_queue_config();
        config.hold = None;
        let queue = QueueApp::new(config.to_plan(), config)
            .with_call_id("same-call-delayed-terminal".into());
        let mut stack = MockCallStack::run_with_context(
            Box::new(queue),
            queue_test_context("queue_transfer_prompt_enabled = false"),
        );
        stack
            .assert_cmd(2000, "answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack.custom("dial_next_agent", serde_json::json!({}));
        let Some(CallCommand::LegAdd {
            leg_id: Some(first),
            ..
        }) = stack.next_cmd(2000).await
        else {
            panic!("first offer")
        };
        let failure = serde_json::json!({"agent_id": "agent1", "agent_uri": "sip:agent1@example.com", "leg_id": first.0});
        stack.custom("agent_no_answer", failure.clone());
        let Some(CallCommand::LegAdd {
            target,
            leg_id: Some(second),
            ..
        }) = stack.next_cmd(2000).await
        else {
            panic!("second offer")
        };
        assert!(target.contains("agent2@"));
        stack.custom(terminal, failure);
        assert!(
            stack.next_cmd(200).await.is_none(),
            "late {terminal} of A must not advance B to C"
        );
        stack.timeout("agent_ring_timeout");
        stack
            .assert_cmd(
                2000,
                "original B ring timer",
                |c| matches!(c, CallCommand::LegRemove { leg_id, .. } if leg_id == &second),
            )
            .await;
        stack.cancel();
        let _ = stack.join().await;
    }

    #[tokio::test]
    async fn adversarial_delayed_no_answer_preserves_current_offer() {
        stale_terminal_keeps_next_offer("agent_no_answer").await;
    }
    #[tokio::test]
    async fn adversarial_delayed_reject_preserves_current_offer() {
        stale_terminal_keeps_next_offer("agent_busy").await;
    }

    /// Sequential overflow must NOT touch a call whose agent leg is ringing:
    /// at the threshold the check is skipped (no leg cancel, no group
    /// switch, no resolve); after the ring terminal returns the call to wait
    /// retention, the re-armed check performs the stage switch and dials the
    /// new stage's agent. Regression for "已分配坐席等待振铃的呼叫被溢出重新分配".
    #[tokio::test]
    async fn test_sequential_escalation_skipped_while_leg_ringing() {
        use std::sync::Arc;

        let mut config = build_simple_queue_config();
        config.escalation_mode = crate::call::app::queue::EscalationMode::Sequential;
        config.escalation_timeline = vec![crate::call::app::queue::EscalationStep {
            threshold_secs: 0,
            add_skill_group: "stage_b".to_string(),
            fair: false,
        }];
        config.skill_group = Some("support".to_string());
        // The primary agent IS dialable (a real ringing leg), unlike the
        // wait-retention-only sequential tests.
        config.skill_routing_enabled = false;

        let registry = Arc::new(
            HookRecordingRegistry::new()
                .with_escalation_uris(vec![vec!["sip:l2agent@example.com".to_string()]]),
        );
        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry.clone())
            .with_call_id("call-seq-ring".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "Hold", |c| matches!(c, CallCommand::Play { .. }))
            .await;
        stack.custom("dial_next_agent", serde_json::json!({}));
        let primary_cmd = stack.next_cmd(2000).await.expect("primary agent INVITE");
        let primary_leg = match &primary_cmd {
            CallCommand::LegAdd { leg_id, .. } => leg_id.clone(),
            other => panic!("expected primary agent leg, got {other:?}"),
        };
        stack.custom("agent_ringing", serde_json::json!({ "leg_id": primary_leg }));
        stack.drain_cmds();

        // Threshold fires while the leg is ringing → the whole stage switch
        // must be skipped.
        stack.timeout("escalation_check");
        assert!(
            stack.next_cmd(300).await.is_none(),
            "sequential stage switch must be SKIPPED while the agent leg is ringing"
        );
        assert!(
            registry.group_switches.lock().unwrap().is_empty(),
            "no group switch may happen while the offer is in flight"
        );
        assert!(
            registry.escalation_calls.lock().unwrap().is_empty(),
            "a skipped check must not reach the registry"
        );

        // Ring terminal → wait retention → the re-armed check switches the
        // stage: the departed leg was already released, ONLY the new stage's
        // agent is dialled.
        stack.custom(
            "agent_no_answer",
            serde_json::json!({
                "leg_id": primary_leg,
                "agent_uri": "sip:agent1@example.com",
                "agent_id": "agent1",
                "reason": "timeout",
            }),
        );
        let mut switched = false;
        for _ in 0..5 {
            match stack.next_cmd(2000).await {
                Some(CallCommand::LegAdd { ref target, .. })
                    if target.to_string().contains("l2agent@example.com") =>
                {
                    switched = true;
                    break;
                }
                // The stale pending entry of the DEAD primary leg may be
                // cleaned up at the switch (harmless remove of a leg the
                // ring terminal already killed). Cancelling anything else is
                // forbidden.
                Some(CallCommand::LegRemove { leg_id, .. })
                    if primary_leg.as_ref() == Some(&leg_id) =>
                continue,
                Some(CallCommand::LegRemove { leg_id, .. }) => {
                    panic!("stage switch cancelled a LIVE leg: {leg_id:?}")
                }
                Some(_) => continue,
                None => break,
            }
        }
        assert!(
            switched,
            "after the ring terminal the re-armed check must dial the new stage's agent"
        );
        assert_eq!(
            registry.group_switches.lock().unwrap().clone(),
            vec![("support".to_string(), "stage_b".to_string())],
            "the stage switch must be paired-accounted exactly once"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// Cumulative escalation announces the overflow-group join
    /// (queue_overflow_joined + UpdateQueueMeta) while the call STAYS queued
    /// in the primary group — no queue_left is emitted.
    #[tokio::test]
    async fn test_cumulative_escalation_announces_overflow_join() {
        use crate::rwi::auth::RwiIdentity;
        use std::sync::Arc;

        let mut gw = crate::rwi::gateway::RwiGateway::new();
        let sid = gw
            .create_session(RwiIdentity {
                token: "t".into(),
                scopes: vec![],
            })
            .read()
            .id
            .clone();
        let (gws_tx, mut gws_rx) = tokio::sync::mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, gws_tx);
        let gw = Arc::new(parking_lot::RwLock::new(gw));

        let mut config = build_simple_queue_config();
        config.escalation_mode = crate::call::app::queue::EscalationMode::Cumulative;
        config.escalation_timeline = vec![crate::call::app::queue::EscalationStep {
            threshold_secs: 0,
            add_skill_group: "support_l2".to_string(),
            fair: true,
        }];
        config.skill_group = Some("support".to_string());
        config.skill_routing_enabled = true;
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);

        let registry = Arc::new(HookRecordingRegistry::new());
        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry.clone())
            .with_call_id("call-cum-1".to_string());

        let mut ctx = crate::call::app::ApplicationContext::new(
            sea_orm::DatabaseConnection::default(),
            crate::call::app::CallInfo {
                session_id: "test-session".into(),
                caller: "1001".into(),
                callee: "1002".into(),
                direction: "inbound".into(),
                started_at: chrono::Utc::now(),
                sip_headers: Default::default(),
                route_name: None,
            },
            Arc::new(crate::config::Config::default()),
            reqwest::Client::new(),
        );
        ctx.rwi_gateway = Some(gw);

        let mut stack = MockCallStack::run_with_context(Box::new(queue), ctx);
        stack.enter().await;
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        stack.timeout("escalation_check");
        tokio::time::sleep(Duration::from_millis(150)).await;
        stack.drain_cmds();

        // Meta moved to the overflow group; dispatcher accounting untouched
        // (cumulative keeps the call queued in the primary group too).
        assert_eq!(
            stack.queue_meta_updates.lock().unwrap().clone(),
            vec![(None, None, Some("support_l2".to_string()))],
        );
        assert!(
            registry.group_switches.lock().unwrap().is_empty(),
            "cumulative mode never leaves the primary queue"
        );

        let mut saw_join = false;
        let mut saw_leave = false;
        for _ in 0..40 {
            while let Ok(v) = gws_rx.try_recv() {
                let t = v.get("event_type").and_then(|e| e.as_str()).unwrap_or("");
                if t == "queue_overflow_joined" && v["skill_group"].as_str() == Some("support_l2") {
                    saw_join = true;
                }
                if t == "queue_left" {
                    saw_leave = true;
                }
            }
            if saw_join {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            saw_join,
            "cumulative escalation must emit queue_overflow_joined"
        );
        assert!(!saw_leave, "cumulative escalation must NOT leave the queue");

        stack.cancel();
        let _ = stack.join().await;
    }

    /// Terminal queue_left after sequential switches carries ALL groups the
    /// call was queued in (primary + every overflow stage, join order).
    #[tokio::test]
    async fn test_sequential_exit_carries_all_skill_groups() {
        use crate::rwi::auth::RwiIdentity;
        use std::sync::Arc;

        let mut gw = crate::rwi::gateway::RwiGateway::new();
        let sid = gw
            .create_session(RwiIdentity {
                token: "t".into(),
                scopes: vec![],
            })
            .read()
            .id
            .clone();
        let (gws_tx, mut gws_rx) = tokio::sync::mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, gws_tx);
        let gw = Arc::new(parking_lot::RwLock::new(gw));

        let mut config = build_simple_queue_config();
        config.escalation_mode = crate::call::app::queue::EscalationMode::Sequential;
        config.escalation_timeline = vec![
            crate::call::app::queue::EscalationStep {
                threshold_secs: 0,
                add_skill_group: "stage_b".to_string(),
                fair: false,
            },
            crate::call::app::queue::EscalationStep {
                threshold_secs: 0,
                add_skill_group: "stage_c".to_string(),
                fair: false,
            },
        ];
        config.skill_group = Some("support".to_string());
        config.skill_routing_enabled = true;
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);

        let registry = Arc::new(HookRecordingRegistry::new());
        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry.clone())
            .with_call_id("call-seq-4".to_string());

        let mut ctx = crate::call::app::ApplicationContext::new(
            sea_orm::DatabaseConnection::default(),
            crate::call::app::CallInfo {
                session_id: "test-session".into(),
                caller: "1001".into(),
                callee: "1002".into(),
                direction: "inbound".into(),
                started_at: chrono::Utc::now(),
                sip_headers: Default::default(),
                route_name: None,
            },
            Arc::new(crate::config::Config::default()),
            reqwest::Client::new(),
        );
        ctx.rwi_gateway = Some(gw);

        let mut stack = MockCallStack::run_with_context(Box::new(queue), ctx);
        stack.enter().await;
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        // Advance both stages.
        stack.timeout("escalation_check");
        tokio::time::sleep(Duration::from_millis(150)).await;
        stack.timeout("escalation_check");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            registry.group_switches.lock().unwrap().len(),
            2,
            "both stages switched (support→stage_b→stage_c)"
        );

        // Caller hangs up → on_exit emits the terminal queue_left.
        stack.remote_hangup();
        let mut terminal: Option<serde_json::Value> = None;
        for _ in 0..40 {
            while let Ok(v) = gws_rx.try_recv() {
                let t = v.get("event_type").and_then(|e| e.as_str()).unwrap_or("");
                if t == "queue_left" && v["reason"].as_str() == Some("abandoned") {
                    terminal = Some(v);
                }
            }
            if terminal.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let terminal = terminal.expect("terminal queue_left{abandoned} must be emitted");
        assert_eq!(
            terminal["skill_groups"],
            serde_json::json!(["support", "stage_b", "stage_c"]),
            "terminal queue_left carries the FULL skill-group history"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// `agent_availability`: unknown agent → None (legacy dial), own-call
    /// Ringing reservation → available, other-call Ringing → unavailable.
    #[tokio::test]
    async fn test_agent_availability_reservation_semantics() {
        use crate::call::app::agent_registry::{AgentRegistry, PresenceState};

        let registry = HookRecordingRegistry::new();
        registry
            .register(
                "agent1".to_string(),
                "Agent One".to_string(),
                "sip:agent1@example.com".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();

        // Idle agent with capacity: available.
        registry
            .update_presence("agent1", PresenceState::Idle)
            .await
            .unwrap();
        assert_eq!(
            QueueApp::agent_availability(&registry, "sip:agent1@example.com", "call-a").await,
            Some(true)
        );

        // Reserved for OUR call (Idle → Ringing{call-a}): still dialable —
        // the double-dial fix must not strand the call that reserved it.
        registry
            .update_presence(
                "agent1",
                PresenceState::Ringing {
                    call_id: Some("call-a".to_string()),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            QueueApp::agent_availability(&registry, "sip:agent1@example.com", "call-a").await,
            Some(true),
            "Ringing reserved for the same call must stay available"
        );
        assert_eq!(
            QueueApp::agent_availability(&registry, "sip:agent1@example.com", "call-b").await,
            Some(false),
            "Ringing reserved for another call must be unavailable"
        );

        // Busy on another call: unavailable.
        registry
            .update_presence(
                "agent1",
                PresenceState::Busy {
                    call_id: Some("call-b".to_string()),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            QueueApp::agent_availability(&registry, "sip:agent1@example.com", "call-a").await,
            Some(false)
        );

        // Unknown agent (not in registry, not resolvable by user part): the
        // caller keeps the legacy dial behavior.
        assert_eq!(
            QueueApp::agent_availability(&registry, "sip:ghost@example.com", "call-a").await,
            None
        );
        // Empty registry path: also None (no false negatives).
        let empty = HookRecordingRegistry::new();
        assert_eq!(
            QueueApp::agent_availability(&empty, "sip:agent1@example.com", "call-a").await,
            None
        );
    }

    // ── Audio path resolution + action rules (online / offline scenarios) ──
    //
    // The tests below guard the regression where the queue emitted a
    // `CallCommand::Play` whose path was never resolved by `handle_play` on
    // the SipSession side, so the caller heard no hold music and no
    // transfer/busy/no-answer prompts even though the queue logic ran the
    // correct branch for the agent status.
    //
    // They verify two things together:
    //   1. The queue picks the right prompt for the agent-status branch
    //      (online → transfer; all busy → busy; all no-answer → no-answer;
    //      no agents → busy fallback).
    //   2. The emitted path actually resolves to a decodable WAV — i.e. it
    //      would reach the speaker if executed by a real SipSession.

    use crate::call::domain::MediaSource;

    /// Extract the file path from a `CallCommand::Play`, panicking otherwise.
    fn play_path(cmd: &CallCommand) -> String {
        match cmd {
            CallCommand::Play {
                source: MediaSource::File { path },
                ..
            } => path.clone(),
            other => panic!("expected CallCommand::Play with File source, got {other:?}"),
        }
    }

    fn play_url(cmd: &CallCommand) -> String {
        match cmd {
            CallCommand::Play {
                source: MediaSource::Url { url },
                ..
            } => url.clone(),
            other => panic!("expected CallCommand::Play with Url source, got {other:?}"),
        }
    }

    fn play_track_id(cmd: &CallCommand) -> String {
        match cmd {
            CallCommand::Play { options, .. } => options
                .as_ref()
                .and_then(|o| o.track_id.clone())
                .expect("Play command without track_id"),
            other => panic!("expected CallCommand::Play, got {other:?}"),
        }
    }

    fn play_is_side_only(cmd: &CallCommand) -> bool {
        match cmd {
            CallCommand::Play { options, .. } => options.as_ref().is_some_and(|o| o.side_only),
            other => panic!("expected CallCommand::Play, got {other:?}"),
        }
    }

    /// True when the shipped `config/sounds/` tree is present (i.e. the test
    /// runs from a workspace checkout). Tests that need real audio skip
    /// otherwise — the resolution logic itself is covered in
    /// `sip_session::tests`.
    fn packaged_sounds_available() -> bool {
        std::path::Path::new("config/sounds").is_dir()
    }

    /// Resolve a `sounds/…` spec the same way `SipSession::handle_play` does,
    /// then prove the result is decodable by `FileAudioSource` — the exact
    /// gate that gates real playback.
    async fn assert_spec_is_playable(label: &str, spec: &str) {
        use crate::media::audio_source::{AudioSource, FileAudioSource};
        use crate::proxy::proxy_call::sip_session::SipSession;
        let resolved = SipSession::resolve_audio_file_path(spec);
        let src = FileAudioSource::new(resolved.clone(), false)
            .await
            .unwrap_or_else(|e| {
                panic!("[{label}] {spec} did not resolve to a playable file ({resolved}): {e}")
            });
        assert!(
            src.has_data(),
            "[{label}] resolved file decoded to zero samples: {resolved}"
        );
        let _ = AudioSource::has_data(&src);
    }

    /// Queue config wired to the *real* shipped ZH prompts so the assertion
    /// `assert_spec_is_playable` is meaningful.
    fn build_queue_config_with_default_prompts() -> QueueConfig {
        let mut config = build_simple_queue_config();
        config.hold = Some(QueueHoldConfig {
            audio_file: Some(crate::call::DEFAULT_QUEUE_HOLD_AUDIO.to_string()),
            loop_playback: true,
        });
        config.voice_prompts = Some(VoicePrompts::zh());
        config
    }

    /// Build (plan, config) where both halves reference the shipped default
    /// audio paths. The queue reads hold music from `plan.hold`, so the plan
    /// must be rebuilt from the default-wired config (not `build_simple_queue`,
    /// which carries the synthetic `sounds/hold_music.wav` fixture).
    fn build_plan_and_config_with_default_audio() -> (QueuePlan, QueueConfig) {
        let config = build_queue_config_with_default_prompts();
        let plan = config.to_plan();
        (plan, config)
    }

    #[tokio::test]
    async fn test_queue_hold_music_path_is_playable() {
        if !packaged_sounds_available() {
            eprintln!("skipping: config/sounds/ not present");
            return;
        }
        let (plan, config) = build_plan_and_config_with_default_audio();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        let hold_cmd = stack
            .next_cmd(2000)
            .await
            .expect("expected hold-music Play command");
        let path = play_path(&hold_cmd);
        assert!(
            path.ends_with("phone-calling.wav"),
            "hold music should reference the default hold audio, got {path}"
        );
        assert_spec_is_playable("hold", &path).await;

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── skill-group lifecycle notify hooks ──────────────────────────────────

    /// A skill-routed queue with no agents available must notify the dispatcher
    /// of the abandoned call and the executed fallback.
    #[tokio::test]
    async fn test_queue_skill_abandon_notifies_registry() {
        use std::sync::Arc;
        let registry = Arc::new(HookRecordingRegistry::new());
        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = None;

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-001".to_string());

        let stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack.join().await.unwrap();

        let abandoned = registry.abandoned.lock().unwrap();
        assert!(
            abandoned
                .iter()
                .any(|(c, q, _)| c == "call-001" && q == "test-queue"),
            "notify_call_abandoned must be called for an abandoned skill-routed call, got {abandoned:?}"
        );
        let fallbacks = registry.fallbacks.lock().unwrap();
        assert!(
            fallbacks
                .iter()
                .any(|(c, q, _, _)| c == "call-001" && q == "test-queue"),
            "notify_call_fallback must be called when the call could not be serviced, got {fallbacks:?}"
        );
    }

    /// A non-skill-routed queue must NOT notify the skill-group dispatcher.
    #[tokio::test]
    async fn test_queue_non_skill_routing_does_not_notify() {
        use std::sync::Arc;
        let registry = Arc::new(HookRecordingRegistry::new());
        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = false;
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = None;

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-001".to_string());

        let stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack.join().await.unwrap();

        assert!(registry.abandoned.lock().unwrap().is_empty());
        assert!(registry.timeouts.lock().unwrap().is_empty());
        assert!(registry.fallbacks.lock().unwrap().is_empty());
    }

    /// Skill-group with no Idle agents enters wait retention (hold), not
    /// immediate busy fallback; hangup notifies abandoned with skill_group id.
    #[tokio::test]
    async fn test_queue_wait_retention_abandon_notifies() {
        use std::sync::Arc;
        let registry =
            Arc::new(HookRecordingRegistry::new().with_resolve_uris(vec![vec![], vec![]]));
        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        config.skill_group = Some("support".to_string());
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = Some(QueueHoldConfig {
            audio_file: Some("sounds/hold_music.wav".to_string()),
            loop_playback: true,
        });
        config.retry_interval_secs = 5;
        config.max_wait_secs = 300;
        config.voice_prompts = Some(crate::call::VoicePrompts {
            busy_prompt: Some("sounds/queue-busy-zh.wav".to_string()),
            comfort_prompts: vec![crate::call::ComfortPrompt {
                audio_file: "sounds/queue-busy-zh.wav".to_string(),
                interval_secs: 30,
            }],
            ..Default::default()
        });

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-wait-1".to_string());
        queue = queue.with_skill_group("support".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        let hold_cmd = stack
            .next_cmd(2000)
            .await
            .expect("expected hold music while waiting");
        assert!(
            matches!(hold_cmd, CallCommand::Play { .. }),
            "wait retention must play hold/comfort, got {hold_cmd:?}"
        );
        // A real caller hangup (RemoteHangup). `stack.cancel()` models a
        // SYSTEM cancel with no recorded hangup, which pairs the join with
        // `queue_left{cancelled}` and is not an abandonment (operator
        // decision 2026-12-28) — the earlier form of this test pinned the
        // defect as the contract.
        stack.remote_hangup();
        let _ = stack.join().await;

        let abandoned = registry.abandoned.lock().unwrap();
        assert!(
            abandoned
                .iter()
                .any(|(c, q, _)| c == "call-wait-1" && q == "support"),
            "wait-retention hangup must notify abandoned for skill group, got {abandoned:?}"
        );
    }

    /// Wait retention poll (`queue_retry`) dials when resolve returns an Idle agent.
    #[tokio::test]
    async fn test_queue_wait_retention_retry_dials_when_idle() {
        use std::sync::Arc;
        let registry = Arc::new(
            HookRecordingRegistry::new()
                .with_resolve_uris(vec![vec![], vec!["sip:agent-1@localhost".to_string()]]),
        );
        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        config.skill_group = Some("support".to_string());
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = Some(QueueHoldConfig {
            audio_file: Some("sounds/hold_music.wav".to_string()),
            loop_playback: true,
        });
        config.retry_interval_secs = 1;
        config.max_wait_secs = 300;
        config.accept_immediately = true;

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-wait-2".to_string());
        queue = queue.with_skill_group("support".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        let _hold = stack.next_cmd(2000).await.expect("hold while waiting");

        stack.timeout("queue_retry");

        let mut saw_originate = false;
        for _ in 0..5 {
            if let Some(cmd) = stack.next_cmd(300).await {
                if matches!(cmd, CallCommand::LegAdd { .. }) {
                    saw_originate = true;
                    break;
                }
            }
        }
        assert!(
            saw_originate,
            "queue_retry with Idle agent must originate a dial"
        );
        stack.cancel();
        let _ = stack.join().await;
    }

    /// A1 regression: in a skill-group queue, after the resolved agent round
    /// is exhausted (single agent rings, times out), the call must return to
    /// wait retention — hold music restarts, `queue_retry` re-arms, and the
    /// next empty poll keeps waiting — instead of falling through to the busy
    /// prompt / hangup. `max_wait_timeout` must NOT be re-armed (the caller's
    /// promised deadline is preserved across failed dial rounds).
    #[tokio::test]
    async fn test_queue_ring_timeout_after_wait_assignment_returns_to_wait_retention() {
        use std::sync::Arc;
        let registry = Arc::new(HookRecordingRegistry::new().with_resolve_uris(vec![
            vec!["sip:agent-001@localhost".to_string()],
            vec![],
            vec![],
        ]));
        registry
            .inner
            .register(
                "agent-001".to_string(),
                "Alice".to_string(),
                "sip:agent-001@localhost".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();
        registry
            .inner
            .update_presence(
                "agent-001",
                crate::call::app::agent_registry::PresenceState::Idle,
            )
            .await
            .unwrap();

        let mut config = build_simple_queue_config();
        // skill_group (not skill_routing_enabled) — wait retention polls the
        // skill-group target; resolve_agents at on_enter must NOT eagerly pick
        // up the registered Idle agent (the poll is what drives assignment).
        config.skill_routing_enabled = false;
        config.skill_group = Some("support".to_string());
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = Some(QueueHoldConfig {
            audio_file: Some("sounds/hold_music.wav".to_string()),
            loop_playback: true,
        });
        config.retry_interval_secs = 1;
        config.max_wait_secs = 300;
        config.accept_immediately = true;
        config.ring_timeout = Some(Duration::from_secs(5));

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-wait-3".to_string());
        queue = queue.with_skill_group("support".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        let _hold = stack.next_cmd(2000).await.expect("hold while waiting");

        // Poll #1 resolves an Idle agent → dial.
        stack.timeout("queue_retry");
        let mut dialed_leg = None;
        for _ in 0..10 {
            if let Some(cmd) = stack.next_cmd(300).await {
                if let CallCommand::LegAdd { leg_id, .. } = cmd {
                    dialed_leg = leg_id;
                    break;
                }
            }
        }
        let dialed_leg = dialed_leg.expect("wait-retention poll must dial the resolved agent");

        // The dial must be preceded by the agent pin (PinAgentMeta).
        let pins = stack.pinned_agent_meta.lock().unwrap().clone();
        assert_eq!(
            pins,
            vec![(Some("agent-001".to_string()), Some("Alice".to_string()))],
            "exactly one agent pin (id + display name) must precede the dial, got {pins:?}"
        );

        // The agent never answers → ring timeout → round exhausted → the app
        // must go back to waiting (hold restarts), not hang up.
        stack.timeout("agent_ring_timeout");
        // The ringing INVITE is CANCELLED (LegRemove) before the queue falls
        // back to wait retention.
        let mut removed_legs = Vec::new();
        let mut hold_restarted = false;
        let mut hung_up = false;
        for _ in 0..10 {
            match stack.next_cmd(300).await {
                Some(CallCommand::LegRemove { leg_id, .. }) => removed_legs.push(leg_id),
                Some(CallCommand::Play { .. }) => {
                    hold_restarted = true;
                    break;
                }
                Some(CallCommand::Hangup(_)) => {
                    hung_up = true;
                    break;
                }
                _ => continue,
            }
        }
        assert_eq!(
            removed_legs,
            vec![dialed_leg],
            "ring timeout must CANCEL exactly the dialled agent leg"
        );
        assert!(hold_restarted, "must restart hold music in wait retention");
        assert!(
            !hung_up,
            "exhausted round must NOT hang up a skill-group call"
        );

        // Poll #2 resolves nothing → keep waiting (no hangup).
        stack.timeout("queue_retry");
        tokio::time::sleep(Duration::from_millis(80)).await;
        for cmd in stack.drain_cmds() {
            assert!(
                !matches!(cmd, CallCommand::Hangup(_)),
                "empty poll must keep the call waiting, got {cmd:?}"
            );
        }

        stack.cancel();
        let _ = stack.join().await;
    }

    /// strict-FIFO hook timing: entering wait retention registers the shared
    /// row (and releases any stale claim), starting a dial episode claims it,
    /// and an exhausted dial round back in wait retention releases the claim —
    /// preserving the call's original queue position.
    #[tokio::test]
    async fn test_fifo_gate_hooks_fire_on_dial_and_return_to_wait() {
        use std::sync::Arc;
        let registry = Arc::new(
            HookRecordingRegistry::new()
                .with_resolve_uris(vec![vec!["sip:agent-001@localhost".to_string()], vec![]]),
        );
        registry
            .inner
            .register(
                "agent-001".to_string(),
                "Alice".to_string(),
                "sip:agent-001@localhost".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();
        registry
            .inner
            .update_presence(
                "agent-001",
                crate::call::app::agent_registry::PresenceState::Idle,
            )
            .await
            .unwrap();

        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = false;
        config.skill_group = Some("support".to_string());
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = Some(QueueHoldConfig {
            audio_file: Some("sounds/hold_music.wav".to_string()),
            loop_playback: true,
        });
        config.retry_interval_secs = 1;
        config.max_wait_secs = 300;
        config.accept_immediately = true;
        config.ring_timeout = Some(Duration::from_secs(5));

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-fifo-1".to_string());
        queue = queue.with_skill_group("support".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        let _hold = stack.next_cmd(2000).await.expect("hold while waiting");

        // Wait entry registered the row under the skill group. The entry
        // path also emits an idempotent release (clearing stale claims) —
        // at most one so far.
        let registers = registry.fifo_registers.lock().unwrap().clone();
        assert!(
            registers.contains(&("support".to_string(), "call-fifo-1".to_string(), 0)),
            "wait entry must fifo_register_wait with the default priority, got {registers:?}"
        );
        assert!(
            registry.fifo_releases.lock().unwrap().len() <= 1,
            "entry release must be a single idempotent call"
        );

        // Poll dials the agent → dial episode claims the call.
        stack.timeout("queue_retry");
        let mut saw_dial = false;
        for _ in 0..10 {
            if let Some(cmd) = stack.next_cmd(300).await {
                if matches!(cmd, CallCommand::LegAdd { .. }) {
                    saw_dial = true;
                    break;
                }
            }
        }
        assert!(saw_dial, "poll must dial the resolved agent");
        assert_eq!(
            registry.fifo_begins.lock().unwrap().as_slice(),
            ["call-fifo-1"],
            "dial start must fifo_begin_dispatch"
        );

        // Agent never answers → round exhausted → back to wait retention
        // with the claim released.
        stack.timeout("agent_ring_timeout");
        let mut hold_restarted = false;
        for _ in 0..10 {
            if let Some(CallCommand::Play { .. }) = stack.next_cmd(300).await {
                hold_restarted = true;
                break;
            }
        }
        assert!(hold_restarted, "must return to wait retention");
        assert!(
            registry
                .fifo_releases
                .lock()
                .unwrap()
                .contains(&"call-fifo-1".to_string()),
            "return to wait retention must fifo_release_dispatch"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// The queue app's configured priority MUST flow into `fifo_register_wait`:
    /// the shared-queue row written there is what the cross-node strict-FIFO
    /// gate orders by (priority DESC, enqueued_at ASC). A revert to the
    /// hardcoded `0` would silently demote every high-priority caller back to
    /// the default tier — this test pins the flow.
    #[tokio::test]
    async fn test_fifo_gate_registers_configured_priority() {
        use std::sync::Arc;
        let registry = Arc::new(
            HookRecordingRegistry::new()
                .with_resolve_uris(vec![vec!["sip:agent-001@localhost".to_string()], vec![]]),
        );
        registry
            .inner
            .register(
                "agent-001".to_string(),
                "Alice".to_string(),
                "sip:agent-001@localhost".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();
        registry
            .inner
            .update_presence(
                "agent-001",
                crate::call::app::agent_registry::PresenceState::Idle,
            )
            .await
            .unwrap();

        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = false;
        config.skill_group = Some("support".to_string());
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = Some(QueueHoldConfig {
            audio_file: Some("sounds/hold_music.wav".to_string()),
            loop_playback: true,
        });
        config.retry_interval_secs = 1;
        config.max_wait_secs = 300;
        config.accept_immediately = true;
        config.ring_timeout = Some(Duration::from_secs(5));
        config.priority = 5;

        let plan = config.to_plan();
        assert_eq!(plan.priority, 5, "config→plan must carry the priority");
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-prio-5".to_string());
        queue = queue.with_skill_group("support".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        let _hold = stack.next_cmd(2000).await.expect("hold while waiting");

        let registers = registry.fifo_registers.lock().unwrap().clone();
        assert!(
            registers.contains(&("support".to_string(), "call-prio-5".to_string(), 5)),
            "wait entry must register the configured priority 5, got {registers:?}"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// Wait-retention row writes must carry the CALLER id: the monitor's
    /// queued list shows `caller_number`, and a row written with an empty
    /// caller degrades the board to raw call ids. (Row writes themselves are
    /// unconditional — the `strict_fifo` gate no longer suppresses them; see
    /// the adapter test `test_fifo_register_wait_writes_row_even_with_strict_fifo_off`.)
    #[tokio::test]
    async fn test_fifo_gate_registers_caller_id() {
        use std::sync::Arc;
        let registry = Arc::new(
            HookRecordingRegistry::new()
                .with_resolve_uris(vec![vec![], vec![]]),
        );
        // No agents at all: every resolution comes back empty → wait
        // retention immediately, no dispatch episode.

        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        config.skill_group = Some("support".to_string());
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = Some(QueueHoldConfig {
            audio_file: Some("sounds/hold_music.wav".to_string()),
            loop_playback: true,
        });
        config.retry_interval_secs = 1;
        config.max_wait_secs = 300;
        config.accept_immediately = true;
        config.ring_timeout = Some(Duration::from_secs(5));

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-caller-1".to_string());
        queue = queue.with_skill_group("support".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        let _hold = stack.next_cmd(2000).await.expect("hold while waiting");

        let registers = registry.fifo_registers.lock().unwrap().clone();
        assert_eq!(
            registers,
            vec![("support".to_string(), "call-caller-1".to_string(), 0)],
            "wait entry must register the shared row, got {registers:?}"
        );
        assert_eq!(
            registry.fifo_callers.lock().unwrap().as_slice(),
            ["1001"],
            "the caller id must ride the shared-queue row"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// Agent ring timeout must emit the `queue_agent_no_answer` RWI event via
    /// the gateway.
    #[tokio::test]
    async fn test_queue_agent_ring_timeout_emits_no_answer() {
        use crate::rwi::auth::RwiIdentity;
        use std::sync::Arc;

        let mut gw = crate::rwi::gateway::RwiGateway::new();
        let sid = gw
            .create_session(RwiIdentity {
                token: "t".into(),
                scopes: vec![],
            })
            .read()
            .id
            .clone();
        let (gws_tx, mut gws_rx) = tokio::sync::mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, gws_tx);
        let gw = Arc::new(parking_lot::RwLock::new(gw));

        let registry = Arc::new(
            HookRecordingRegistry::new()
                .with_resolve_uris(vec![vec!["sip:agent1@example.com".to_string()]]),
        );
        registry
            .inner
            .register(
                "agent-001".to_string(),
                "Alice".to_string(),
                "sip:agent1@example.com".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();
        registry
            .inner
            .update_presence(
                "agent-001",
                crate::call::app::agent_registry::PresenceState::Idle,
            )
            .await
            .unwrap();

        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        config.skill_group = Some("support".to_string());
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = None;

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-001".to_string());

        let mut ctx = crate::call::app::ApplicationContext::new(
            sea_orm::DatabaseConnection::default(),
            crate::call::app::CallInfo {
                session_id: "test-session".into(),
                caller: "1001".into(),
                callee: "1002".into(),
                direction: "inbound".into(),
                started_at: chrono::Utc::now(),
                sip_headers: Default::default(),
                route_name: None,
            },
            Arc::new(crate::config::Config::default()),
            reqwest::Client::new(),
        );
        ctx.rwi_gateway = Some(gw);

        let mut stack = MockCallStack::run_with_context(Box::new(queue), ctx);
        stack.enter().await;

        // accept_immediately → Answer first, then the sequential dial kick
        // originates to the registry-resolved agent.
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack.custom("dial_next_agent", serde_json::json!({}));
        stack
            .assert_cmd(2000, "OriginateCall", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;
        stack.timeout("agent_ring_timeout");

        // The no-answer event is broadcast synchronously from the handler; poll briefly.
        let mut saw = false;
        for _ in 0..20 {
            while let Ok(v) = gws_rx.try_recv() {
                if v.get("event_type").and_then(|e| e.as_str()) == Some("queue_agent_no_answer") {
                    assert_eq!(
                        v["agent_id"], "agent-001",
                        "queue_agent_no_answer must name the agent"
                    );
                    saw = true;
                }
            }
            if saw {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            saw,
            "queue_agent_no_answer event must be emitted on ring timeout"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// Skill-group RE-ENTRY: an assigned agent misses (ring timeout → PBX
    /// cancels) and the call keeps queuing on the NEXT candidate in the SAME
    /// group. The re-entry must announce itself with a second `queue_joined`
    /// carrying `attempt: 2` (first join keeps the pre-field wire payload) —
    /// ordered AFTER the miss (`queue_agent_no_answer`) and BEFORE the next
    /// offer. Before the fix the re-entry was invisible: only the miss event
    /// fired, no joined.
    #[tokio::test]
    async fn test_agent_miss_reentry_emits_queue_joined_with_attempt() {
        use crate::call::app::agent_registry::PresenceState;
        use crate::rwi::auth::RwiIdentity;
        use std::sync::Arc;

        let mut gw = crate::rwi::gateway::RwiGateway::new();
        let sid = gw
            .create_session(RwiIdentity {
                token: "t".into(),
                scopes: vec![],
            })
            .read()
            .id
            .clone();
        let (gws_tx, mut gws_rx) = tokio::sync::mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, gws_tx);
        let gw = Arc::new(parking_lot::RwLock::new(gw));

        let registry = Arc::new(
            HookRecordingRegistry::new().with_resolve_uris(vec![vec![
                "sip:agent1@example.com".to_string(),
                "sip:agent2@example.com".to_string(),
            ]]),
        );
        for (id, name, uri) in [
            ("agent-001", "Alice", "sip:agent1@example.com"),
            ("agent-002", "Bob", "sip:agent2@example.com"),
        ] {
            registry
                .inner
                .register(id.to_string(), name.to_string(), uri.to_string(), vec!["support".to_string()], 1)
                .await
                .unwrap();
            registry
                .inner
                .update_presence(id, PresenceState::Idle)
                .await
                .unwrap();
        }

        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        config.skill_group = Some("support".to_string());
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = None;

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-reentry".to_string());

        let mut ctx = crate::call::app::ApplicationContext::new(
            sea_orm::DatabaseConnection::default(),
            crate::call::app::CallInfo {
                session_id: "test-session".into(),
                caller: "1001".into(),
                callee: "1002".into(),
                direction: "inbound".into(),
                started_at: chrono::Utc::now(),
                sip_headers: Default::default(),
                route_name: None,
            },
            Arc::new(crate::config::Config::default()),
            reqwest::Client::new(),
        );
        ctx.rwi_gateway = Some(gw);

        let mut stack = MockCallStack::run_with_context(Box::new(queue), ctx);
        stack.enter().await;
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        // Kick the sequential dial of the first resolved candidate (the kick
        // path is what registers the leg as ringing in the app), then fire
        // the ring timeout — the PBX cancels and moves to the next candidate.
        stack.custom("dial_next_agent", serde_json::json!({}));
        stack
            .assert_cmd(2000, "OriginateCall", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        stack.timeout("agent_ring_timeout");

        // Collect the queue lifecycle events in order: the first join, the
        // miss, and (the fix) the re-entry join with attempt = 2.
        let mut events: Vec<(String, serde_json::Value)> = Vec::new();
        for _ in 0..40 {
            while let Ok(v) = gws_rx.try_recv() {
                let t = v.get("event_type").and_then(|e| e.as_str()).unwrap_or("");
                if matches!(t, "queue_joined" | "queue_agent_no_answer") {
                    events.push((t.to_string(), v));
                }
            }
            if events.iter().any(|(t, v)| {
                t == "queue_joined" && v.get("attempt").and_then(|a| a.as_u64()) == Some(2)
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let types: Vec<&str> = events.iter().map(|(t, _)| t.as_str()).collect();
        let joins: Vec<&serde_json::Value> = events
            .iter()
            .filter(|(t, _)| t == "queue_joined")
            .map(|(_, v)| v)
            .collect();

        assert!(
            types.contains(&"queue_agent_no_answer"),
            "the miss must be announced, got {types:?}"
        );
        assert!(
            types.contains(&"queue_joined"),
            "the first join must be announced, got {types:?}"
        );
        // Contract: exactly two joins — first without attempt, re-entry with
        // attempt = 2 — and the re-entry AFTER the miss.
        assert_eq!(
            joins.len(),
            2,
            "re-entry must emit a second queue_joined, got {types:?}"
        );
        assert!(
            joins[0].get("attempt").is_none(),
            "first join keeps the wire-compatible payload, got {joins:?}"
        );
        assert_eq!(
            joins[1]["attempt"], 2,
            "re-entry join carries attempt = 2, got {joins:?}"
        );
        let miss_pos = types.iter().position(|t| *t == "queue_agent_no_answer").unwrap();
        let rejoin_pos = types.iter().rposition(|t| *t == "queue_joined").unwrap();
        assert!(
            rejoin_pos > miss_pos,
            "re-entry join must follow the miss (no_answer → joined), got {types:?}"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// A 486-busy rejection must emit the documented `queue_agent_rejected`
    /// RWI event (leg_role "agent", bound to the dialed leg). Before the fix
    /// the event was defined and documented but never broadcast.
    #[tokio::test]
    async fn test_queue_agent_reject_emits_rejected_event() {
        use crate::call::app::agent_registry::MemoryRegistry;
        use crate::rwi::auth::RwiIdentity;
        use std::sync::Arc;

        let mut gw = crate::rwi::gateway::RwiGateway::new();
        let sid = gw
            .create_session(RwiIdentity {
                token: "t".into(),
                scopes: vec![],
            })
            .read()
            .id
            .clone();
        let (gws_tx, mut gws_rx) = tokio::sync::mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, gws_tx);
        let gw = Arc::new(parking_lot::RwLock::new(gw));

        let registry = Arc::new(MemoryRegistry::new());
        registry
            .register(
                "agent-001".to_string(),
                "Alice".to_string(),
                "sip:agent1@example.com".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();
        registry
            .update_presence(
                "agent-001",
                crate::call::app::agent_registry::PresenceState::Idle,
            )
            .await
            .unwrap();

        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        config.skill_group = Some("support".to_string());
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = None;

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-001".to_string());

        let mut ctx = crate::call::app::ApplicationContext::new(
            sea_orm::DatabaseConnection::default(),
            crate::call::app::CallInfo {
                session_id: "test-session".into(),
                caller: "1001".into(),
                callee: "1002".into(),
                direction: "inbound".into(),
                started_at: chrono::Utc::now(),
                sip_headers: Default::default(),
                route_name: None,
            },
            Arc::new(crate::config::Config::default()),
            reqwest::Client::new(),
        );
        ctx.rwi_gateway = Some(gw);

        let mut stack = MockCallStack::run_with_context(Box::new(queue), ctx);
        stack.enter().await;
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack.custom("dial_next_agent", serde_json::json!({}));
        let offered_leg = match stack.next_cmd(2000).await.expect("OriginateCall") {
            CallCommand::LegAdd {
                target,
                leg_id: Some(leg),
                ..
            } if target == "sip:agent1@example.com" => leg,
            other => panic!("expected actual first agent offer, got {other:?}"),
        };

        // The agent rejects with 486 → the SIP session reports agent_busy.
        stack.custom(
            "agent_busy",
            serde_json::json!({
                "leg_id": offered_leg,
                "agent_uri": "sip:agent1@example.com",
                "agent_id": "agent-001",
                "reason": "Rejected with 486",
            }),
        );

        // The rejection event is broadcast synchronously from the handler;
        // poll briefly before the fallback tears the caller down.
        let mut saw: Option<serde_json::Value> = None;
        for _ in 0..20 {
            while let Ok(v) = gws_rx.try_recv() {
                if v.get("event_type").and_then(|e| e.as_str()) == Some("queue_agent_rejected") {
                    saw = Some(v);
                }
            }
            if saw.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let rejected = saw.expect("queue_agent_rejected event must be emitted on agent busy");
        assert_eq!(rejected["call_id"], "call-001");
        assert_eq!(rejected["queue_id"], "test-queue");
        assert_eq!(rejected["agent_id"], "agent-001");
        assert_eq!(
            rejected["leg_id"].as_str(), Some(offered_leg.as_str()),
            "rejection must bind to the dialed leg"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// A 486 rejection drives the full anti-loop contract:
    /// `note_agent_rejected` reconciliation, the round exclusion set (the
    /// same agent is NOT re-dialed within the round), the terminal CDR
    /// trace entry, and the instant assigned-not-answered alert.
    #[tokio::test]
    async fn test_queue_agent_reject_reconciles_excludes_and_alerts() {
        use crate::call::app::agent_registry::AssignFailReason;
        use std::sync::Arc;

        let registry = Arc::new(HookRecordingRegistry::new());
        registry
            .inner
            .register(
                "agent-001".to_string(),
                "Alice".to_string(),
                "sip:agent1@example.com".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();
        registry
            .inner
            .register(
                "agent-002".to_string(),
                "Bob".to_string(),
                "sip:agent2@example.com".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();
        for id in ["agent-001", "agent-002"] {
            registry
                .inner
                .update_presence(id, crate::call::app::agent_registry::PresenceState::Idle)
                .await
                .unwrap();
        }

        let mut config = build_sequential_queue_config();
        config.fallback = Some(QueueFallbackAction::Failure(FailureAction::Hangup {
            code: Some(rsipstack::sip::StatusCode::TemporarilyUnavailable),
            reason: Some("All agents busy".to_string()),
        }));

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-001".to_string());

        let ctx = crate::call::app::ApplicationContext::new(
            sea_orm::DatabaseConnection::default(),
            crate::call::app::CallInfo {
                session_id: "test-session".into(),
                caller: "1001".into(),
                callee: "1002".into(),
                direction: "inbound".into(),
                started_at: chrono::Utc::now(),
                sip_headers: Default::default(),
                route_name: None,
            },
            Arc::new(crate::config::Config::default()),
            reqwest::Client::new(),
        );
        let mut stack = MockCallStack::run_with_context(Box::new(queue), ctx);
        stack.enter().await;
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| matches!(c, CallCommand::Play { .. }))
            .await;
        stack.custom("dial_next_agent", serde_json::json!({}));
        let offered_leg = match stack.next_cmd(2000).await.expect("OriginateCall") {
            CallCommand::LegAdd {
                target,
                leg_id: Some(leg),
                ..
            } if target == "sip:agent1@example.com" => leg,
            other => panic!("expected actual first agent offer, got {other:?}"),
        };

        // The agent rejects with 486.
        stack.custom(
            "agent_busy",
            serde_json::json!({
                "leg_id": offered_leg,
                "agent_uri": "sip:agent1@example.com",
                "agent_id": "agent-001",
                "reason": "Rejected with 486",
            }),
        );

        // Reconciliation + alert are dispatched synchronously in the handler.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let rejected = !registry.rejects.lock().unwrap().is_empty();
            let alerted = !registry.assign_alerts.lock().unwrap().is_empty();
            if (rejected && alerted) || std::time::Instant::now() > deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let rejects = registry.rejects.lock().unwrap().clone();
        assert_eq!(
            rejects,
            vec![("agent-001".to_string(), "call-001".to_string(), false)],
            "the 486 must drive note_agent_rejected exactly once"
        );
        let alerts = registry.assign_alerts.lock().unwrap().clone();
        assert_eq!(alerts.len(), 1, "one instant assigned-not-answered alert");
        assert_eq!(alerts[0].agent_id, "agent-001");
        assert_eq!(alerts[0].queue_id, "sequential-queue");
        assert_eq!(alerts[0].reason, AssignFailReason::Rejected);
        assert_eq!(alerts[0].sip_status, Some(486));

        // The sequential re-dial offers the NEXT agent (never the rejecting
        // one); notify-event echoes may interleave — drain them.
        let mut redial_target = None;
        for _ in 0..20 {
            match stack.next_cmd(2000).await {
                Some(CallCommand::InjectAppEvent { .. }) => continue,
                Some(CallCommand::LegAdd { target, .. }) => {
                    redial_target = Some(target);
                    break;
                }
                Some(other) => panic!("expected re-dial LegAdd, got {other:?}"),
                None => break,
            }
        }
        assert_eq!(
            redial_target.as_deref(),
            Some("sip:agent2@example.com"),
            "the rejecting agent must be skipped in the same round"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    #[tokio::test]
    async fn test_skill_group_busy_retry_resolves_before_dialing_stale_suffix() {
        use crate::call::app::agent_registry::PresenceState;

        for skill_group_dispatch in [true, false] {
            let (logs, _log_guard, _interest_guard) = capture_queue_logs();
            let registry = Arc::new(
                HookRecordingRegistry::new()
                    .with_skill_group_dispatch(skill_group_dispatch)
                    .with_resolve_uris(vec![vec![
                        "sip:agent1@example.com".into(),
                        "sip:agent3@example.com".into(),
                    ]]),
            );
            for (id, uri) in [
                ("agent-001", "sip:agent1@example.com"),
                ("agent-002", "sip:agent2@example.com"),
                ("agent-003", "sip:agent3@example.com"),
            ] {
                registry
                    .register(id.into(), id.into(), uri.into(), vec!["support".into()], 1)
                    .await
                    .unwrap();
            }
            let call_id = "late-busy-retry-call";
            registry
                .update_presence(
                    "agent-001",
                    PresenceState::Ringing {
                        call_id: Some(call_id.into()),
                    },
                )
                .await
                .unwrap();
            let mut config = build_sequential_queue_config();
            config.hold = None;
            config.priority = 7;
            if skill_group_dispatch {
                config.skill_group = Some("support".into());
            }
            let queue = QueueApp::new(config.to_plan(), config)
                .with_agent_registry(registry.clone())
                .with_call_id(call_id.into());
            let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");
            stack
                .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
                .await;
            stack.custom("dial_next_agent", serde_json::json!({}));
            let first_leg = match stack.next_cmd(2000).await.expect("primary dial") {
                CallCommand::LegAdd { target, leg_id, .. } => {
                    assert_eq!(target, "sip:agent1@example.com");
                    leg_id.unwrap().to_string()
                }
                other => panic!("expected primary LegAdd, got {other:?}"),
            };
            assert!(
                registry.retry_resolves.lock().unwrap().is_empty(),
                "the reserved primary must not be selected twice"
            );

            // The original suffix is stale: agent2 is still Idle, but its
            // current definition no longer has the group's required skill.
            registry.unregister("agent-002").await.unwrap();
            registry
                .register(
                    "agent-002".into(),
                    "Bob".into(),
                    "sip:agent2@example.com".into(),
                    vec![],
                    1,
                )
                .await
                .unwrap();
            stack.custom(
                "agent_busy",
                serde_json::json!({
                    "agent_id": "agent-001", "agent_uri": "sip:agent1@example.com", "leg_id": first_leg,
                }),
            );
            let target = loop {
                match stack.next_cmd(2000).await.expect("retry dial") {
                    CallCommand::LegAdd { target, .. } => break target,
                    CallCommand::InjectAppEvent { .. } => continue,
                    other => panic!("expected retry LegAdd, got {other:?}"),
                }
            };
            if skill_group_dispatch {
                assert_eq!(
                    target, "sip:agent3@example.com",
                    "late skill-group retry must use fresh admission, not its stale suffix"
                );
                assert_eq!(
                    *registry.retry_resolves.lock().unwrap(),
                    vec![(
                        "skill-group:support".into(),
                        call_id.into(),
                        7,
                        vec!["agent-001".into()],
                    )],
                    "one retry selection must carry exclusions before reservation/assignment"
                );
                assert_eq!(
                    *registry.resolve_calls.lock().unwrap(),
                    1,
                    "do not advance routing twice for one retry"
                );
                assert_queue_log_call(&logs, call_id, &["Queue: re-resolved sequential retry"]);
            } else {
                assert_eq!(
                    target, "sip:agent2@example.com",
                    "static queues keep their configured sequential order"
                );
                assert!(registry.retry_resolves.lock().unwrap().is_empty());
            }
            stack.cancel();
            let _ = stack.join().await;
        }
    }

    #[tokio::test]
    async fn test_skill_group_originate_failure_resolves_with_exclusion_before_waiting() {
        use crate::call::app::agent_registry::PresenceState;

        let registry = Arc::new(
            HookRecordingRegistry::new()
                .with_skill_group_dispatch(true)
                .with_resolve_uris(vec![vec!["sip:agent1@example.com".into()]]),
        );
        for (id, uri) in [
            ("agent-001", "sip:agent1@example.com"),
            ("agent-002", "sip:agent2@example.com"),
        ] {
            registry
                .register(id.into(), id.into(), uri.into(), vec!["support".into()], 1)
                .await
                .unwrap();
        }
        let call_id = "late-originate-retry-call";
        registry
            .update_presence(
                "agent-001",
                PresenceState::Ringing {
                    call_id: Some(call_id.into()),
                },
            )
            .await
            .unwrap();
        let mut config = build_sequential_queue_config();
        config.skill_group = Some("support".into());
        config.hold = None;
        config.priority = 7;
        config.retry_interval_secs = 60;
        let mut queue = QueueApp::new(config.to_plan(), config)
            .with_agent_registry(registry.clone())
            .with_call_id(call_id.into());
        // Real session backpressure: PinAgentMeta + Trace fill the channel,
        // so the primary LegAdd fails before any SIP INVITE is sent.
        let (commands, mut command_rx) = tokio::sync::mpsc::channel(2);
        let handle =
            crate::proxy::proxy_call::sip_session::SipSessionHandle::new_for_test(call_id, commands);
        let (_events, events_rx) = tokio::sync::mpsc::unbounded_channel();
        let (mut ctrl, _timers) = crate::call::app::CallController::new(handle, events_rx);
        let ctx = queue_test_context("");
        queue.on_enter(&mut ctrl, &ctx).await.unwrap();
        assert!(matches!(
            command_rx.try_recv().unwrap(),
            CallCommand::Answer { .. }
        ));
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            queue.on_external_event(
                crate::call::app::AppEvent::Custom {
                    name: "dial_next_agent".into(),
                    data: serde_json::json!({}),
                },
                &mut ctrl,
                &ctx,
            ),
        )
        .await
        .expect("failed primary must not synchronously retry forever");
        assert!(
            ctrl.timeout_is_armed("queue_retry"),
            "failed originate must retain the caller instead of burning the stale suffix/fallback: {result:?}"
        );
        result.unwrap();
        assert_eq!(
            *registry.retry_resolves.lock().unwrap(),
            vec![(
                "skill-group:support".into(),
                call_id.into(),
                7,
                vec!["agent-001".into()],
            )]
        );
        assert_eq!(
            *registry.resolve_calls.lock().unwrap(),
            1,
            "exhausted exclusions wait for a later rotation poll"
        );
        // This core test observes the cleanup request at the registry boundary.
        // The CC adapter tests verify the actual bound Ringing -> Idle transition.
        assert_eq!(
            registry.release_requests.lock().unwrap().first(),
            Some(&("agent-001".into(), call_id.into())),
            "the unsent offer must request release of its own reservation"
        );
    }

    /// `queue_joined` must be emitted exactly once per queue entry:
    /// `on_enter` emits it normally, and must NOT emit a duplicate when
    /// `SipSession::start_queue_app` already broadcast it before agent
    /// resolution (strict "joined first" ordering, flag
    /// `with_joined_emitted_externally`).
    #[tokio::test]
    async fn test_queue_joined_emitted_once_per_entry() {
        use crate::rwi::auth::RwiIdentity;
        use std::sync::Arc;

        for expect_joined in [true, false] {
            let mut gw = crate::rwi::gateway::RwiGateway::new();
            let sid = gw
                .create_session(RwiIdentity {
                    token: "t".into(),
                    scopes: vec![],
                })
                .read()
                .id
                .clone();
            let (gws_tx, mut gws_rx) = tokio::sync::mpsc::unbounded_channel();
            gw.set_session_event_sender(&sid, gws_tx);
            let gw = Arc::new(parking_lot::RwLock::new(gw));

            let config = build_simple_queue_config();
            let plan = config.to_plan();
            let mut queue = QueueApp::new(plan, config);
            queue = queue.with_call_id("call-joined".to_string());
            if !expect_joined {
                queue = queue.with_joined_emitted_externally();
            }

            let mut ctx = crate::call::app::ApplicationContext::new(
                sea_orm::DatabaseConnection::default(),
                crate::call::app::CallInfo {
                    session_id: "test-session".into(),
                    caller: "1001".into(),
                    callee: "1002".into(),
                    direction: "inbound".into(),
                    started_at: chrono::Utc::now(),
                    sip_headers: Default::default(),
                    route_name: None,
                },
                Arc::new(crate::config::Config::default()),
                reqwest::Client::new(),
            );
            ctx.rwi_gateway = Some(gw);

            let mut stack = MockCallStack::run_with_context(Box::new(queue), ctx);
            stack.enter().await;

            // The broadcast is synchronous; give the channel a moment.
            for _ in 0..20 {
                if !gws_rx.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }

            let mut joined = 0usize;
            while let Ok(v) = gws_rx.try_recv() {
                if v.get("event_type").and_then(|e| e.as_str()) == Some("queue_joined") {
                    joined += 1;
                }
            }

            stack.cancel();
            let _ = stack.join().await;

            if expect_joined {
                assert_eq!(joined, 1, "on_enter must emit queue_joined exactly once");
            } else {
                assert_eq!(
                    joined, 0,
                    "start_queue_app already broadcast queue_joined — on_enter must not duplicate it"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_queue_online_agent_plays_transfer_prompt_that_is_playable() {
        if !packaged_sounds_available() {
            eprintln!("skipping: config/sounds/ not present");
            return;
        }
        let (_, mut config) = build_plan_and_config_with_default_audio();
        config.voice_prompts = Some(VoicePrompts {
            service_prompt: Some(crate::call::DEFAULT_QUEUE_SERVICE_PROMPT_ZH.to_string()),
            ..VoicePrompts::zh()
        });
        let plan = config.to_plan();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        // discard hold music
        let _ = stack.next_cmd(2000).await.expect("hold music");

        // Dialing starts → pre-connect transfer prompt.
        stack.custom("dial_next_agent", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd", |c| matches!(c, CallCommand::LegAdd { .. }))
            .await;

        let transfer_cmd = stack
            .next_cmd(2000)
            .await
            .expect("expected transfer-prompt Play command");
        let path = play_path(&transfer_cmd);
        assert!(
            path.ends_with("queue-transfer-zh.wav"),
            "dialing an online agent should trigger the ZH transfer prompt, got {path}"
        );
        assert_spec_is_playable("transfer", &path).await;
        assert!(play_is_side_only(&transfer_cmd));

        // Agent answers → caller-only service prompt after connect.
        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent1@example.com"}),
        );
        stack.assert_cmd(2000, "Bridge winner", |c| {
            matches!(c, CallCommand::Bridge { leg_a, .. } if leg_a.as_str() == "caller")
        }).await;
        stack
            .assert_cmd(2000, "Resume caller", |c| {
                matches!(c, CallCommand::Unhold { leg_id } if leg_id.as_str() == "caller")
            })
            .await;
        let service_cmd = stack
            .next_cmd(2000)
            .await
            .expect("expected service-prompt Play command");
        let path = play_path(&service_cmd);
        assert!(
            path.ends_with("queue-service-zh.wav"),
            "connect should trigger the ZH service prompt, got {path}"
        );
        assert_spec_is_playable("service", &path).await;
        assert!(play_is_side_only(&service_cmd));

        stack.audio_complete(play_track_id(&service_cmd));
        let _ = stack.join().await;
    }

    #[tokio::test]
    async fn test_queue_all_agents_offline_plays_busy_prompt_that_is_playable() {
        if !packaged_sounds_available() {
            eprintln!("skipping: config/sounds/ not present");
            return;
        }
        // Sequential plan with multiple agents — every one will report busy,
        // mirroring the all-agents-offline / no-agents-available case.
        let mut config = build_queue_config_with_default_prompts();
        // Reuse the sequential agent list but keep default prompts/audio.
        let seq = build_sequential_queue_config();
        config.agents = seq.agents.clone();
        config.strategy = seq.strategy.clone();
        let plan = config.to_plan();

        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        // discard hold music
        let _ = stack.next_cmd(2000).await.expect("hold music");

        // Every agent is reported busy (offline-equivalent exhaustion path).
        stack.custom("all_agents_busy", serde_json::json!({}));

        let busy_cmd = stack
            .next_cmd(2000)
            .await
            .expect("expected busy-prompt Play command");
        let path = play_path(&busy_cmd);
        assert!(
            path.ends_with("queue-busy-zh.wav"),
            "all-agents-unavailable should trigger the ZH busy prompt, got {path}"
        );
        assert_spec_is_playable("busy", &path).await;

        stack.audio_complete(play_track_id(&busy_cmd));
        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    #[tokio::test]
    async fn test_queue_no_answer_agents_plays_no_answer_prompt_that_is_playable() {
        if !packaged_sounds_available() {
            eprintln!("skipping: config/sounds/ not present");
            return;
        }
        let mut config = build_queue_config_with_default_prompts();
        let seq = build_sequential_queue_config();
        config.agents = seq.agents.clone();
        config.strategy = seq.strategy.clone();
        let plan = config.to_plan();

        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        let _ = stack.next_cmd(2000).await.expect("hold music");

        // Sequential no-answer across every agent.
        stack.custom("agent_no_answer", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd-agent2", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;
        // First originate starts the pre-connect transfer prompt.
        stack
            .assert_cmd(2000, "PlayPrompt-transfer", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.custom("agent_no_answer", serde_json::json!({}));
        stack
            .assert_cmd(2000, "LegAdd-agent3", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;
        stack.custom("agent_no_answer", serde_json::json!({}));

        let na_cmd = stack
            .next_cmd(2000)
            .await
            .expect("expected no-answer-prompt Play command");
        let path = play_path(&na_cmd);
        assert!(
            path.ends_with("queue-no-answer-zh.wav"),
            "all-agents-no-answer should trigger the ZH no-answer prompt, got {path}"
        );
        assert_spec_is_playable("no-answer", &path).await;

        stack.audio_complete(play_track_id(&na_cmd));
        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    fn config_with_service_prompt(service_prompt: &str) -> QueueConfig {
        let mut config = build_simple_queue_config();
        config.voice_prompts = Some(VoicePrompts {
            service_prompt: Some(service_prompt.to_string()),
            ..VoicePrompts::zh()
        });
        config
    }

    async fn drive_to_service_prompt(stack: &mut MockCallStack) -> CallCommand {
        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent1@example.com", "leg_id": "answered-agent"}),
        );
        stack.assert_cmd(2000, "Bridge winner", |c| {
            matches!(c, CallCommand::Bridge { leg_a, .. } if leg_a.as_str() == "caller")
        }).await;
        stack
            .assert_cmd(2000, "Resume caller", |c| {
                matches!(c, CallCommand::Unhold { leg_id } if leg_id.as_str() == "caller")
            })
            .await;
        stack
            .next_cmd(2000)
            .await
            .expect("expected service-prompt Play command")
    }

    #[tokio::test]
    async fn test_service_prompt_agent_name_from_registry() {
        use crate::call::app::agent_registry::memory::MemoryRegistry;
        use std::sync::Arc;

        let registry = Arc::new(MemoryRegistry::new());
        registry
            .register(
                "agent-001".into(),
                "小张".into(),
                "sip:agent1@example.com".into(),
                vec![],
                1,
            )
            .await
            .unwrap();

        let config = config_with_service_prompt("sounds/agents/{agent}-service.wav");
        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config).with_agent_registry(registry);
        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        let service_cmd = drive_to_service_prompt(&mut stack).await;
        assert_eq!(play_path(&service_cmd), "sounds/agents/小张-service.wav");
        assert!(play_is_side_only(&service_cmd));

        stack.audio_complete(play_track_id(&service_cmd));
        stack
            .join()
            .await
            .expect("should exit after service prompt");
    }

    #[tokio::test]
    async fn test_service_prompt_url_template_percent_encodes_name() {
        use crate::call::app::agent_registry::memory::MemoryRegistry;
        use std::sync::Arc;

        let registry = Arc::new(MemoryRegistry::new());
        registry
            .register(
                "agent-001".into(),
                "张 三".into(),
                "sip:agent1@example.com".into(),
                vec![],
                1,
            )
            .await
            .unwrap();

        let config = config_with_service_prompt("http://tts.local/say?text={agent}为您服务");
        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config).with_agent_registry(registry);
        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        let service_cmd = drive_to_service_prompt(&mut stack).await;
        let url = play_url(&service_cmd);
        assert!(
            url.starts_with("http://tts.local/say?text="),
            "URL template must be kept intact, got {url}"
        );
        assert!(
            url.contains("%E5%BC%A0%20%E4%B8%89"),
            "agent name must be percent-encoded inside URLs, got {url}"
        );

        stack.audio_complete(play_track_id(&service_cmd));
        stack
            .join()
            .await
            .expect("should exit after service prompt");
    }

    #[tokio::test]
    async fn test_service_prompt_without_registry_uses_uri_user() {
        let config = config_with_service_prompt("sounds/agents/{agent}-service.wav");
        let plan = config.to_plan();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        let service_cmd = drive_to_service_prompt(&mut stack).await;
        assert_eq!(play_path(&service_cmd), "sounds/agents/agent1-service.wav");

        stack.audio_complete(play_track_id(&service_cmd));
        stack
            .join()
            .await
            .expect("should exit after service prompt");
    }

    #[tokio::test]
    async fn test_interrupted_prompt_event_after_connect_is_ignored() {
        let config = config_with_service_prompt("sounds/svc.wav");
        let plan = config.to_plan();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        let service_cmd = drive_to_service_prompt(&mut stack).await;
        let service_tid = play_track_id(&service_cmd);

        // Bridge-cut interruption of the (never started) transfer prompt and
        // foreign completions must not disturb the service-prompt state.
        stack.audio_interrupted("transfer-track");
        stack.audio_complete("foreign-track");
        tokio::time::sleep(Duration::from_millis(50)).await;

        stack.audio_complete(service_tid);
        stack
            .join()
            .await
            .expect("should exit after service prompt");
    }

    #[tokio::test]
    async fn test_parallel_dial_plays_transfer_prompt_once() {
        let mut config = build_parallel_queue_config();
        config.voice_prompts = Some(VoicePrompts {
            service_prompt: Some("sounds/queue-service-zh.wav".to_string()),
            ..VoicePrompts::zh()
        });
        let plan = config.to_plan();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "LegAdd-agent1", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "LegAdd-agent2", |c| {
                matches!(c, CallCommand::LegAdd { .. })
            })
            .await;

        let transfer_cmd = stack.next_cmd(2000).await.expect("transfer prompt Play");
        assert!(play_is_side_only(&transfer_cmd));

        // No further prompt commands while both agents ring.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            stack.drain_cmds().is_empty(),
            "transfer prompt must play once"
        );

        // First answer connects; the other leg is cancelled, prompt cut.
        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent1@example.com"}),
        );
        stack.assert_cmd(2000, "Bridge winner", |c| {
            matches!(c, CallCommand::Bridge { leg_a, .. } if leg_a.as_str() == "caller")
        }).await;
        stack
            .assert_cmd(2000, "Resume caller", |c| {
                matches!(c, CallCommand::Unhold { leg_id } if leg_id.as_str() == "caller")
            })
            .await;
        stack
            .assert_cmd(2000, "LegRemove-agent2", |c| {
                matches!(c, CallCommand::LegRemove { .. })
            })
            .await;
        let service_cmd = stack.next_cmd(2000).await.expect("service prompt Play");
        assert!(play_is_side_only(&service_cmd));

        stack.audio_complete(play_track_id(&service_cmd));
        stack
            .join()
            .await
            .expect("should exit after service prompt");
    }

    // ── Regression: a late ring timeout after the agent answered must not
    // dial the next fallback agent into the already-bridged call. ──

    #[tokio::test]
    async fn test_ring_timeout_after_connect_does_not_dial_next_agent() {
        let config = config_with_service_prompt("sounds/queue-service-zh.wav");
        let plan = config.to_plan();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Agent answers; queue plays the caller-only service prompt and
        // stays alive in PlayingServicePrompt (the window where the stale
        // ring timer used to fire).
        let service_cmd = drive_to_service_prompt(&mut stack).await;
        let service_tid = play_track_id(&service_cmd);

        // Stale ring-timeout fire must be ignored: no new LegAdd for the
        // next fallback agent, no Hangup, no fallback prompt.
        stack.timeout("agent_ring_timeout");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            stack.drain_cmds().is_empty(),
            "stale ring timeout after connect must not produce any command"
        );

        // The connected call still completes normally.
        stack.audio_complete(service_tid);
        stack
            .join()
            .await
            .expect("should exit after service prompt");
    }

    // ── Regression: stale leg-failure events (e.g. parallel legs cancelled
    // by agent_connected) must not touch the connected call. ──

    #[tokio::test]
    async fn test_agent_failure_events_after_connect_are_ignored() {
        let config = config_with_service_prompt("sounds/queue-service-zh.wav");
        let plan = config.to_plan();
        let mut stack = MockCallStack::run(Box::new(QueueApp::new(plan, config)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        let service_cmd = drive_to_service_prompt(&mut stack).await;
        let service_tid = play_track_id(&service_cmd);

        // Stale leg failures after connect must be ignored entirely.
        stack.custom(
            "agent_busy",
            serde_json::json!({"agent_id": "agent-001", "leg_id": "leg-x"}),
        );
        stack.custom(
            "agent_no_answer",
            serde_json::json!({"agent_id": "agent-001", "leg_id": "leg-y"}),
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            stack.drain_cmds().is_empty(),
            "stale agent failure events after connect must not produce any command"
        );

        stack.audio_complete(service_tid);
        stack
            .join()
            .await
            .expect("should exit after service prompt");
    }

    // ── Ring timeout CANCEL + stale-signal guards ──────────────────────────

    /// Ring timeout must CANCEL the ringing leg, and a no-answer signal for
    /// that cancelled leg (the 487 racing the CANCEL) must be swallowed:
    /// the timeout handler already moved the call on, and a second round of
    /// handle_agent_unavailable would skip the next sequential agent.
    #[tokio::test]
    async fn test_ring_timeout_cancels_leg_and_swallows_stale_no_answer() {
        use std::sync::Arc;

        let registry = Arc::new(
            HookRecordingRegistry::new().with_resolve_uris(vec![
                vec!["sip:agent1@example.com".to_string()],
                vec![],
            ]),
        );
        registry
            .inner
            .register(
                "agent-001".to_string(),
                "agent-001".to_string(),
                "sip:agent1@example.com".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();
        registry
            .inner
            .update_presence(
                "agent-001",
                crate::call::app::agent_registry::PresenceState::Idle,
            )
            .await
            .unwrap();

        let mut config = build_sequential_queue_config();
        config.skill_routing_enabled = false;
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.skill_group = Some("support".to_string());
        config.hold = Some(QueueHoldConfig {
            audio_file: Some("sounds/hold_music.wav".to_string()),
            loop_playback: true,
        });
        config.retry_interval_secs = 60;
        config.max_wait_secs = 300;

        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry)
            .with_call_id("call-stale-na".to_string())
            .with_skill_group("support".to_string());
        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        let _hold = stack.next_cmd(2000).await.expect("hold music");

        // Wait-retention poll resolves Idle agent1 → dial.
        stack.timeout("queue_retry");
        let mut leg = None;
        for _ in 0..10 {
            match stack.next_cmd(1000).await {
                Some(CallCommand::LegAdd { leg_id, .. }) => {
                    leg = leg_id.clone();
                    break;
                }
                Some(_) => continue,
                None => break,
            }
        }
        let leg = leg.expect("poll must originate the agent leg");

        // Ring timeout: the leg is cancelled, the round is exhausted, the
        // call returns to wait retention (hold restarts).
        stack.timeout("agent_ring_timeout");
        let mut removed = Vec::new();
        let mut hold_restarted = false;
        for _ in 0..10 {
            match stack.next_cmd(1000).await {
                Some(CallCommand::LegRemove { leg_id, .. }) => removed.push(leg_id),
                Some(CallCommand::Play { .. }) => {
                    hold_restarted = true;
                    break;
                }
                _ => continue,
            }
        }
        assert_eq!(removed, vec![leg.clone()], "the dialled leg must be cancelled");
        assert!(hold_restarted, "must return to wait retention");

        // The cancelled leg's 487 lands as a stale agent_no_answer — it must
        // NOT advance the dialing state machine again (no new LegAdd, no
        // fallback, no double hold/prompt).
        stack.custom(
            "agent_no_answer",
            serde_json::json!({"agent_id": "agent-001", "leg_id": leg.to_string()}),
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        let cmds = stack.drain_cmds();
        assert!(
            cmds.iter().all(|c| !matches!(c, CallCommand::LegAdd { .. })),
            "stale no-answer for a cancelled leg must not dial the next agent, got {cmds:?}"
        );
        assert!(
            cmds.iter().all(|c| !matches!(c, CallCommand::Hangup(_))),
            "stale no-answer for a cancelled leg must not trigger the fallback"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// A late answer (200 OK racing the ring-timeout CANCEL) for an already
    /// cancelled leg must not steal the bridge: the queue tears the stale leg
    /// down instead of bridging it, and the call keeps waiting.
    #[tokio::test]
    async fn test_late_answer_for_timed_out_leg_is_not_bridged() {
        use std::sync::Arc;

        let registry = Arc::new(
            HookRecordingRegistry::new().with_resolve_uris(vec![
                vec!["sip:agent1@example.com".to_string()],
                vec![],
            ]),
        );
        registry
            .inner
            .register(
                "agent-001".to_string(),
                "agent-001".to_string(),
                "sip:agent1@example.com".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();
        registry
            .inner
            .update_presence(
                "agent-001",
                crate::call::app::agent_registry::PresenceState::Idle,
            )
            .await
            .unwrap();

        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = false;
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.skill_group = Some("support".to_string());
        config.hold = Some(QueueHoldConfig {
            audio_file: Some("sounds/hold_music.wav".to_string()),
            loop_playback: true,
        });
        config.retry_interval_secs = 60;
        config.max_wait_secs = 300;

        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config)
            .with_agent_registry(registry)
            .with_call_id("call-late-answer".to_string())
            .with_skill_group("support".to_string());
        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        let _hold = stack.next_cmd(2000).await.expect("hold music");

        // Wait-retention poll resolves Idle agent1 → dial.
        stack.timeout("queue_retry");
        let mut leg = None;
        for _ in 0..10 {
            match stack.next_cmd(1000).await {
                Some(CallCommand::LegAdd { leg_id, .. }) => {
                    leg = leg_id.clone();
                    break;
                }
                Some(_) => continue,
                None => break,
            }
        }
        let leg = leg.expect("poll must originate the agent leg");

        // Ring timeout: the leg is cancelled and the call parks in wait
        // retention (still alive).
        stack.timeout("agent_ring_timeout");
        let mut removed = Vec::new();
        let mut hold_restarted = false;
        for _ in 0..10 {
            match stack.next_cmd(1000).await {
                Some(CallCommand::LegRemove { leg_id, .. }) => removed.push(leg_id),
                Some(CallCommand::Play { .. }) => {
                    hold_restarted = true;
                    break;
                }
                _ => continue,
            }
        }
        assert_eq!(removed, vec![leg.clone()], "the dialled leg must be cancelled");
        assert!(hold_restarted, "must return to wait retention");

        // The cancelled UA answered anyway (200 OK raced the CANCEL): the
        // queue must NOT bridge the caller to the stale leg — it tears the
        // leg down instead and keeps waiting.
        stack.custom(
            "agent_connected",
            serde_json::json!({"agent_uri": "sip:agent1@example.com", "agent_id": "agent-001", "leg_id": leg.to_string()}),
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        let cmds = stack.drain_cmds();
        assert!(
            cmds.iter().all(|c| !matches!(c, CallCommand::Bridge { .. })),
            "late answer for a timed-out leg must not bridge, got {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(c, CallCommand::LegRemove { .. })),
            "late answer for a timed-out leg must tear the stale dialog down, got {cmds:?}"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── Regression: sequential fallback must skip agents that became
    // unavailable (busy/reserved by another concurrent call) before dialing.──

    #[tokio::test]
    async fn test_sequential_fallback_skips_unavailable_agent() {
        use crate::call::app::agent_registry::PresenceState;
        use crate::call::app::agent_registry::memory::MemoryRegistry;
        use std::sync::Arc;

        let registry = Arc::new(MemoryRegistry::new());
        for (id, uri) in [
            ("agent-001", "sip:agent1@example.com"),
            ("agent-002", "sip:agent2@example.com"),
            ("agent-003", "sip:agent3@example.com"),
        ] {
            registry
                .register(id.to_string(), id.to_string(), uri.to_string(), vec![], 1)
                .await
                .unwrap();
        }
        // agent-002 is busy on another call; the fallback must skip it.
        registry
            .update_presence(
                "agent-002",
                PresenceState::Busy {
                    call_id: Some("other-call".to_string()),
                },
            )
            .await
            .unwrap();

        let config = build_sequential_queue_config();
        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config).with_agent_registry(registry);
        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Kick off sequential dialing: agent1 is available and gets dialed.
        stack.custom("dial_next_agent", serde_json::json!({}));
        let first = stack.next_cmd(2000).await.expect("LegAdd agent1");
        match &first {
            CallCommand::LegAdd { target, .. } => {
                assert_eq!(target, "sip:agent1@example.com")
            }
            other => panic!("expected LegAdd, got {other:?}"),
        }

        // Agent1 does not answer: the ring timeout advances the fallback,
        // which must skip the busy agent2 and dial agent3 directly.
        stack.timeout("agent_ring_timeout");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let cmds = stack.drain_cmds();
        let dialed: Vec<&String> = cmds
            .iter()
            .filter_map(|c| match c {
                CallCommand::LegAdd { target, .. } => Some(target),
                _ => None,
            })
            .collect();
        assert_eq!(
            dialed,
            ["sip:agent3@example.com"],
            "fallback must skip busy agent2 and dial agent3 (all commands: {cmds:?})"
        );
        assert!(
            !cmds.iter().any(|c| matches!(c, CallCommand::Hangup(_))),
            "agent2 busy must not end the queue attempt"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── Regression: parallel dialing must not INVITE agents that are
    // already busy on other calls. ──

    #[tokio::test]
    async fn test_parallel_dial_skips_unavailable_agents() {
        use crate::call::app::agent_registry::PresenceState;
        use crate::call::app::agent_registry::memory::MemoryRegistry;
        use std::sync::Arc;

        let registry = Arc::new(MemoryRegistry::new());
        for (id, uri) in [
            ("agent-001", "sip:agent1@example.com"),
            ("agent-002", "sip:agent2@example.com"),
        ] {
            registry
                .register(id.to_string(), id.to_string(), uri.to_string(), vec![], 1)
                .await
                .unwrap();
        }
        // agent-002 is busy on another call; parallel dial must skip it.
        registry
            .update_presence(
                "agent-002",
                PresenceState::Busy {
                    call_id: Some("other-call".to_string()),
                },
            )
            .await
            .unwrap();

        let config = build_parallel_queue_config();
        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config).with_agent_registry(registry);
        let mut stack = MockCallStack::run(Box::new(queue), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Only the available agent is dialed.
        let cmd = stack.next_cmd(2000).await.expect("LegAdd agent1");
        match &cmd {
            CallCommand::LegAdd { target, .. } => {
                assert_eq!(target, "sip:agent1@example.com")
            }
            other => panic!("expected LegAdd, got {other:?}"),
        }
        assert!(
            stack.next_cmd(150).await.is_none(),
            "busy agent2 must not be dialed in parallel mode"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// Regression: the session injects `dial_next_agent` for skill-group queues
    /// even when the pre-resolution listed no agents (because `on_enter` may
    /// re-resolve). Two invariants when a LATE kick lands on an already-waiting
    /// app with no dialable agents:
    /// 1. It must NOT restart hold music / retention prompts (duplicate entry);
    /// 2. It must preserve the live poll timer so an agent becoming Idle
    ///    after the ignored kick is still offered the waiting call.
    #[tokio::test]
    async fn test_dial_kick_in_wait_retention_is_noop() {
        use crate::call::app::agent_registry::PresenceState;
        use std::sync::Arc;

        // The registry starts EMPTY: `on_enter` sees no agents (exactly the
        // production trace — resolve empty → wait retention), and agent-001
        // only appears after the late kick, mirroring the wrapup→idle flip.
        let registry = Arc::new(
            HookRecordingRegistry::new().with_resolve_uris(vec![vec![
                "sip:agent-001@localhost".to_string(),
            ]]),
        );

        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        config.skill_group = Some("support".to_string());
        config.required_skills = vec!["support".to_string()];
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = Some(QueueHoldConfig {
            audio_file: Some("sounds/hold_music.wav".to_string()),
            loop_playback: true,
        });
        config.retry_interval_secs = 1;
        config.max_wait_secs = 300;

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-kick-1".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        // Wait-retention hold music.
        stack.next_cmd(2000).await.expect("hold while waiting");

        // The late session kick arrives while already waiting with no agents.
        stack.custom("dial_next_agent", serde_json::json!({}));
        tokio::time::sleep(Duration::from_millis(80)).await;
        for cmd in stack.drain_cmds() {
            assert!(
                !matches!(cmd, CallCommand::Play { .. }),
                "dial kick in wait retention must NOT restart hold music, got {cmd:?}"
            );
            assert!(
                !matches!(cmd, CallCommand::Hangup(_)),
                "dial kick in wait retention must NOT abandon the call, got {cmd:?}"
            );
        }

        // The agent flips to Idle after the kick. Let the real poll timer
        // resolve and dial instead of manually injecting a timeout event.
        registry
            .register(
                "agent-001".to_string(),
                "Alice".to_string(),
                "sip:agent-001@localhost".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();
        registry
            .inner
            .update_presence("agent-001", PresenceState::Idle)
            .await
            .unwrap();
        let mut dialed = false;
        let mut seen = Vec::new();
        for _ in 0..10 {
            match stack.next_cmd(2500).await {
                Some(CallCommand::LegAdd { target, .. }) if target.contains("agent-001") => {
                    dialed = true;
                    break;
                }
                Some(cmd) => seen.push(format!("{cmd:?}")),
                None => break,
            }
        }
        assert!(
            dialed,
            "the late kick must preserve queue_retry — the real poll must dial; saw: {seen:?}"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    /// REGRESSION (production call cdb5ab9c…, 2026-10-21): a CC-adapter-backed
    /// skill-group queue whose resolve REFUSES (acd_blocked / strict-FIFO
    /// deferral → empty URI list) must NOT dial from the legacy
    /// `find_available_agents` listing at `on_enter`. The old code dialled the
    /// agent anyway — `queue_agent_offered` with NO
    /// `skill_group_agent_assigned`, breaking the offered ≤ assigned parity
    /// that dequeue analytics depend on. With the adapter route wired, the
    /// refused resolve leaves the call in wait retention: the late
    /// `dial_next_agent` kick must produce NO dial, and the next REAL poll
    /// (which consults the adapter again) is the only dial source.
    #[tokio::test]
    async fn test_resolve_agents_refused_skill_group_does_not_bypass_dial() {
        use crate::call::app::agent_registry::PresenceState;
        use std::sync::Arc;

        // Adapter route refuses (no resolve URIs queued), while the legacy
        // listing WOULD find an Idle agent — exactly the production shape
        // that produced the stealth dial.
        let registry = Arc::new(HookRecordingRegistry::new().with_skill_group_dispatch(true));
        registry
            .register(
                "agent-001".to_string(),
                "Alice".to_string(),
                "sip:agent-001@localhost".to_string(),
                vec!["support".to_string()],
                1,
            )
            .await
            .unwrap();
        registry
            .inner
            .update_presence("agent-001", PresenceState::Idle)
            .await
            .unwrap();

        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        config.skill_group = Some("support".to_string());
        config.required_skills = vec!["support".to_string()];
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.hold = Some(QueueHoldConfig {
            audio_file: Some("sounds/hold_music.wav".to_string()),
            loop_playback: true,
        });
        config.retry_interval_secs = 1;
        config.max_wait_secs = 300;

        let plan = config.to_plan();
        let mut queue = QueueApp::new(plan, config);
        queue = queue.with_agent_registry(registry.clone());
        queue = queue.with_call_id("call-refused-1".to_string());

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack.enter().await;
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        // Wait-retention hold music proves the refused resolve entered
        // retention instead of the dial path.
        stack
            .next_cmd(2000)
            .await
            .expect("hold music while waiting after a refused resolve");

        // The adapter route WAS consulted for the skill group (not the
        // legacy listing).
        let targets = registry.resolve_targets.lock().unwrap().clone();
        assert!(
            targets.iter().any(|t| t == "skill-group:support"),
            "on_enter re-resolve must consult the adapter skill-group route, saw: {targets:?}"
        );

        // The late session kick must NOT originate a dial: the adapter
        // refused this round, and `find_available_agents` is no longer a
        // dial source for skill-group backends.
        stack.custom("dial_next_agent", serde_json::json!({}));
        tokio::time::sleep(Duration::from_millis(150)).await;
        for cmd in stack.drain_cmds() {
            assert!(
                !matches!(cmd, CallCommand::LegAdd { .. }),
                "a refused skill-group resolve must not bypass-dial on the late kick, got {cmd:?}"
            );
        }

        stack.cancel();
        let _ = stack.join().await;
    }

    #[tokio::test]
    async fn test_dial_kick_after_busy_prompt_is_noop() {
        let mut config = build_simple_queue_config();
        config.skill_routing_enabled = true;
        config.skill_group = Some("support".to_string());
        config.required_skills = vec!["support".to_string()];
        config.agents = vec![];
        config.strategy = DialStrategy::Sequential(vec![]);
        config.voice_prompts = Some(VoicePrompts::zh());
        config.hold = None;
        // NOTE: no agent registry attached — this is the P1 case.

        let plan = config.to_plan();
        let queue = QueueApp::new(plan, config);

        let mut stack = MockCallStack::run(Box::new(queue), "1001", "1002");
        stack.enter().await;
        stack
            .assert_cmd(2000, "Answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        let _ = stack.next_cmd(2000).await.expect("busy prompt Play");

        // The late session kick arrives while the busy prompt is playing.
        stack.custom("dial_next_agent", serde_json::json!({}));
        tokio::time::sleep(Duration::from_millis(80)).await;
        for cmd in stack.drain_cmds() {
            assert!(
                !matches!(cmd, CallCommand::Play { .. }),
                "late dial kick must NOT replay the busy prompt, got {cmd:?}"
            );
            assert!(
                !matches!(cmd, CallCommand::Hangup(_)),
                "late dial kick must NOT double-execute the fallback, got {cmd:?}"
            );
        }

        stack.cancel();
        let _ = stack.join().await;
    }
}
