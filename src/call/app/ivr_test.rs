//! Tests for the IVR application.
//!
//! Uses [`MockCallStack`] to drive an [`IvrApp`] through simulated events
//! without any SIP stack, media, or database.

#[cfg(test)]
mod tests {
    use crate::call::app::ivr::IvrApp;
    use crate::call::app::ivr_config::{
        EntryAction, IvrDefinition, IvrFileConfig, MenuEntry, MenuNode,
    };
    use crate::call::app::testing::MockCallStack;
    use crate::call::domain::CallCommand;
    use crate::call::domain::MediaSource;
    use std::collections::HashMap;
    use std::time::Duration;
    use std::time::Instant;

    /// Build a minimal IVR definition with a root menu for testing.
    fn build_simple_ivr() -> IvrDefinition {
        IvrDefinition {
            name: "test-ivr".to_string(),
            description: Some("Test IVR".to_string()),
            lang: Some("en".to_string()),
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: "sounds/welcome.wav".to_string(),
                timeout_ms: Some(200), // short for tests
                max_retries: 2,
                invalid_prompt: Some("sounds/invalid.wav".to_string()),
                timeout_action: Some(EntryAction::Repeat),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![
                    MenuEntry {
                        key: "1".to_string(),
                        label: Some("Sales".to_string()),
                        action: EntryAction::Transfer {
                            target: "2001".to_string(),
                            headers: HashMap::new(),
                            params: HashMap::new(),
                            return_app: None,
                            return_target: None,
                        },
                    },
                    MenuEntry {
                        key: "2".to_string(),
                        label: Some("Support".to_string()),
                        action: EntryAction::Menu {
                            menu: "support".to_string(),
                        },
                    },
                    MenuEntry {
                        key: "3".to_string(),
                        label: Some("Address".to_string()),
                        action: EntryAction::Play {
                            prompt: "sounds/address.wav".to_string(),
                            prompt_text: None,
                            prompt_voice: None,

                            delay_before_ms: 0,
                            delay_after_ms: 0,
                        },
                    },
                    MenuEntry {
                        key: "*".to_string(),
                        label: Some("Repeat".to_string()),
                        action: EntryAction::Repeat,
                    },
                    MenuEntry {
                        key: "0".to_string(),
                        label: Some("Hangup".to_string()),
                        action: EntryAction::Hangup {
                            prompt: Some("sounds/goodbye.wav".to_string()),
                            prompt_text: None,
                            prompt_voice: None,

                            delay_before_ms: 0,
                            delay_after_ms: 0,
                        },
                    },
                ],
                ..Default::default()
            }),
            menus: {
                let mut m = HashMap::new();
                m.insert(
                    "support".to_string(),
                    MenuNode {
                        greeting: "sounds/support_menu.wav".to_string(),
                        timeout_ms: Some(200),
                        max_retries: 1,
                        invalid_prompt: None,
                        timeout_action: Some(EntryAction::Transfer {
                            target: "3000".to_string(),
                            headers: HashMap::new(),
                            params: HashMap::new(),
                            return_app: None,
                            return_target: None,
                        }),
                        max_retries_action: Some(EntryAction::Transfer {
                            target: "3000".to_string(),
                            headers: HashMap::new(),
                            params: HashMap::new(),
                            return_app: None,
                            return_target: None,
                        }),
                        entries: vec![
                            MenuEntry {
                                key: "1".to_string(),
                                label: Some("Billing".to_string()),
                                action: EntryAction::Transfer {
                                    target: "3001".to_string(),
                                    headers: HashMap::new(),
                                    params: HashMap::new(),
                                    return_app: None,
                                    return_target: None,
                                },
                            },
                            MenuEntry {
                                key: "9".to_string(),
                                label: Some("Back".to_string()),
                                action: EntryAction::Menu {
                                    menu: "root".to_string(),
                                },
                            },
                        ],
                        ..Default::default()
                    },
                );
                m
            },
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        }
    }

    // ── 1. Basic lifecycle: enter → answer → play greeting → wait ──

    #[tokio::test]
    async fn test_ivr_basic_enter() {
        let ivr = build_simple_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        // IVR should answer on enter
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // IVR should play the root greeting
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Simulate greeting complete — IVR waits for DTMF
        stack.audio_complete("default");

        // No command should be emitted (it's waiting)
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            stack.drain_cmds().is_empty(),
            "should be idle waiting for DTMF"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 2. DTMF transfer ──

    #[tokio::test]
    async fn test_ivr_dtmf_transfer() {
        let ivr = build_simple_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        // Skip answer
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        // Skip greeting play
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        // Greeting completes
        stack.audio_complete("default");

        // Press "1" → transfer to 2001
        stack.dtmf("1");

        // The event loop should end with a transfer (which becomes Hangup or similar
        // at the session level — in MockCallStack the loop just exits cleanly).
        // AppAction::Transfer causes the loop to exit.
        stack.join().await.expect("loop should exit after transfer");
    }

    // ── 3. Sub-menu navigation ──

    #[tokio::test]
    async fn test_ivr_submenu_navigation() {
        let ivr = build_simple_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        // Answer
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        // Root greeting
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");

        // Press "2" → navigate to support sub-menu
        stack.dtmf("2");

        // Should play support greeting
        stack
            .assert_cmd(2000, "PlayPrompt-support", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Support greeting completes
        stack.audio_complete("default");

        // Press "1" → transfer to 3001
        stack.dtmf("1");
        stack
            .join()
            .await
            .expect("loop should exit after transfer from sub-menu");
    }

    // ── 4. Back to root from sub-menu ──

    #[tokio::test]
    async fn test_ivr_back_to_root() {
        let ivr = build_simple_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        // Answer
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        // Root greeting
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");

        // Press "2" → support
        stack.dtmf("2");
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");

        // Press "9" → back to root
        stack.dtmf("9");

        // Should play root greeting again
        stack
            .assert_cmd(2000, "PlayPrompt-root", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 4b. EntryAction::Back pops one level off the menu stack ──

    #[tokio::test]
    async fn test_ivr_back_action_pops_one_level() {
        let ivr = IvrDefinition {
            name: "back-test".to_string(),
            root: Some(MenuNode {
                greeting: "sounds/root.wav".to_string(),
                entries: vec![MenuEntry {
                    key: "1".to_string(),
                    label: None,
                    action: EntryAction::Menu {
                        menu: "sub_a".to_string(),
                    },
                }],
                ..Default::default()
            }),
            menus: {
                let mut m = HashMap::new();
                m.insert(
                    "sub_a".to_string(),
                    MenuNode {
                        greeting: "sounds/sub_a.wav".to_string(),
                        entries: vec![
                            MenuEntry {
                                key: "1".to_string(),
                                label: None,
                                action: EntryAction::Menu {
                                    menu: "sub_b".to_string(),
                                },
                            },
                            MenuEntry {
                                key: "9".to_string(),
                                label: Some("Back".to_string()),
                                action: EntryAction::Back,
                            },
                        ],
                        ..Default::default()
                    },
                );
                m.insert(
                    "sub_b".to_string(),
                    MenuNode {
                        greeting: "sounds/sub_b.wav".to_string(),
                        entries: vec![MenuEntry {
                            key: "9".to_string(),
                            label: Some("Back".to_string()),
                            action: EntryAction::Back,
                        }],
                        ..Default::default()
                    },
                );
                m
            },
            ..Default::default()
        };
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-root", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");
        stack.dtmf("1");
        stack
            .assert_cmd(2000, "PlayPrompt-sub_a", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");
        stack.dtmf("1");
        stack
            .assert_cmd(2000, "PlayPrompt-sub_b", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");
        // Back from sub_b → should return to sub_a (one level up, not root)
        stack.dtmf("9");
        stack
            .assert_cmd(2000, "PlayPrompt-sub_a-2", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 4c. EntryAction::Back at root is a no-op ──

    #[tokio::test]
    async fn test_ivr_back_at_root_is_noop() {
        let ivr = IvrDefinition {
            name: "back-root-test".to_string(),
            root: Some(MenuNode {
                greeting: "sounds/root.wav".to_string(),
                entries: vec![MenuEntry {
                    key: "9".to_string(),
                    label: Some("Back".to_string()),
                    action: EntryAction::Back,
                }],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_fallback: None,
            ..Default::default()
        };
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-root", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");
        // Back at root is a no-op — should replay root greeting
        stack.dtmf("9");
        stack
            .assert_cmd(2000, "PlayPrompt-root-2", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 5. Play announcement returns to menu ──

    #[tokio::test]
    async fn test_ivr_play_returns_to_menu() {
        let ivr = build_simple_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        // Press "3" → play address
        stack.dtmf("3");
        stack
            .assert_cmd(2000, "PlayPrompt-address", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Address announcement completes → should return to root menu
        stack.audio_complete("default");

        // Should re-play root greeting
        stack
            .assert_cmd(2000, "PlayPrompt-root", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 6. Repeat action replays greeting ──

    #[tokio::test]
    async fn test_ivr_repeat_action() {
        let ivr = build_simple_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        // Press "*" → repeat
        stack.dtmf("*");

        // Should replay root greeting
        stack
            .assert_cmd(2000, "PlayPrompt-repeat", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 7. Hangup with goodbye prompt ──

    #[tokio::test]
    async fn test_ivr_hangup_with_prompt() {
        let ivr = build_simple_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        // Press "0" → hangup with goodbye prompt
        stack.dtmf("0");

        // Should play goodbye
        stack
            .assert_cmd(2000, "PlayPrompt-goodbye", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // After goodbye completes → hangup
        stack.audio_complete("default");
        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    // ── 8. Invalid key → invalid prompt → retry ──

    #[tokio::test]
    async fn test_ivr_invalid_key() {
        let ivr = build_simple_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        // Press "7" → unmapped key
        stack.dtmf("7");

        // Should play invalid prompt
        stack
            .assert_cmd(2000, "PlayPrompt-invalid", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Invalid prompt completes → replay greeting
        stack.audio_complete("default");
        stack
            .assert_cmd(2000, "PlayPrompt-greeting", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 9. Timeout → repeat (default timeout_action) then max retries → hangup ──

    #[tokio::test]
    async fn test_ivr_timeout_and_max_retries() {
        let ivr = build_simple_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        // Timeout 1 (200ms) → should replay greeting (timeout_action = repeat)
        stack
            .assert_cmd(500, "PlayPrompt-retry1", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Greeting completes → wait for DTMF again
        stack.audio_complete("default");

        // Timeout 2 → should replay greeting again
        stack
            .assert_cmd(500, "PlayPrompt-retry2", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.audio_complete("default");

        // Timeout 3 → max_retries exceeded (max_retries=2, count now 3) → hangup
        stack
            .assert_cmd(500, "Hangup-max-retries", |c| {
                matches!(c, CallCommand::Hangup(_))
            })
            .await;
    }

    // ── 10. TOML parsing round-trip ──

    #[tokio::test]
    async fn test_ivr_toml_parsing() {
        let toml_str = r#"
[ivr]
name = "toml-test"

[ivr.root]
greeting = "hello.wav"
timeout_ms = 100
max_retries = 1
max_retries_action = { type = "hangup" }

[[ivr.root.entries]]
key = "1"
action = { type = "transfer", target = "100" }
"#;

        let config: IvrFileConfig = toml::from_str(toml_str).expect("parse");
        config.ivr.validate().expect("valid");

        let mut stack = MockCallStack::run(Box::new(IvrApp::new(config.ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        // Press "1" → transfer
        stack.dtmf("1");
        stack.join().await.expect("transfer exit");
    }

    // ── 11. Remote hangup during IVR ──

    #[tokio::test]
    async fn test_ivr_remote_hangup() {
        let ivr = build_simple_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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

        stack.remote_hangup();
        stack
            .join()
            .await
            .expect("should exit cleanly on remote hangup");
    }

    // ── 12. Sub-menu timeout → transfer ──

    #[tokio::test]
    async fn test_ivr_submenu_timeout_transfer() {
        let ivr = build_simple_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        // Navigate to support sub-menu
        stack.dtmf("2");
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");

        // Timeout in support menu → should transfer to 3000 (timeout_action = transfer)
        // The loop should exit with transfer
        stack.join().await.expect("should transfer on timeout");
    }

    // ── 13. CollectExtension collects digits and transfers ──

    fn build_collect_extension_ivr() -> IvrDefinition {
        IvrDefinition {
            name: "test-collect".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: "sounds/welcome.wav".to_string(),
                greeting_text: None,
                greeting_voice: None,
                timeout_ms: Some(200),
                max_retries: 1,
                invalid_prompt: None,
                invalid_text: None,
                invalid_voice: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![
                    MenuEntry {
                        key: "1".to_string(),
                        label: Some("Dial Extension".to_string()),
                        action: EntryAction::CollectExtension {
                            prompt: "sounds/enter_extension.wav".to_string(),
                            prompt_text: None,
                            prompt_voice: None,
                            min_digits: Some(2),
                            max_digits: Some(4),
                            end_key: None,
                            invalid_prompt: None,
                            invalid_text: None,
                            invalid_voice: None,
                            max_attempts: None,
                            inter_digit_timeout_ms: 60,
                        },
                    },
                    MenuEntry {
                        key: "2".to_string(),
                        label: Some("Voicemail".to_string()),
                        action: EntryAction::Voicemail {
                            target: "1001".to_string(),
                        },
                    },
                    MenuEntry {
                        key: "3".to_string(),
                        label: Some("Queue".to_string()),
                        action: EntryAction::Queue {
                            target: "sales".to_string(),
                            params: HashMap::new(),
                            return_app: None,
                            return_target: None,
                        },
                    },
                ],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        }
    }

    #[tokio::test]
    async fn test_ivr_collect_extension_transfer() {
        let ivr = build_collect_extension_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-greeting", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");

        stack.dtmf("1");

        stack
            .assert_cmd(2000, "PlayPrompt-collect", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.dtmf("2");
        tokio::time::sleep(Duration::from_millis(10)).await;
        stack.dtmf("0");
        tokio::time::sleep(Duration::from_millis(10)).await;
        stack.dtmf("1");

        stack
            .assert_cmd(
                400,
                "TransferTarget",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "201"),
            )
            .await;

        stack
            .join()
            .await
            .expect("should exit after extension transfer");
    }

    #[tokio::test]
    async fn test_ivr_collect_extension_terminator() {
        let ivr = build_collect_extension_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("1");
        stack
            .assert_cmd(2000, "PlayPrompt-collect", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.dtmf("5").dtmf("5").dtmf("#");

        stack
            .assert_cmd(
                400,
                "TransferTarget",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "55"),
            )
            .await;

        stack
            .join()
            .await
            .expect("should exit after extension transfer via terminator");
    }

    // ── 14. Voicemail action sends TransferTarget voicemail:{ext} ──

    #[tokio::test]
    async fn test_ivr_voicemail_action_sends_transfer_target() {
        let ivr = build_collect_extension_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("2");

        stack
            .assert_cmd(
                300,
                "TransferTarget-voicemail",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "voicemail:1001"),
            )
            .await;

        stack
            .join()
            .await
            .expect("should exit after voicemail transfer");
    }

    // ── 14b. Bridge action sends TransferTarget bridge:{uri} ──

    fn build_bridge_ivr() -> IvrDefinition {
        IvrDefinition {
            name: "test-bridge".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: "sounds/bridge_menu.wav".to_string(),
                timeout_ms: Some(200),
                max_retries: 1,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![MenuEntry {
                    key: "1".to_string(),
                    label: Some("Bridge".to_string()),
                    action: EntryAction::Bridge {
                        create_room_uri: "wss://voip.example.com/ws".to_string(),
                        headers: HashMap::from([("Authorization".into(), "Bearer token".into())]),
                        timeout_ms: Some(30000),
                        return_app: Some("ivr".into()),
                        return_target: Some("test-bridge".into()),
                        success: None,
                        failure: None,
                    },
                }],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        }
    }

    #[tokio::test]
    async fn test_ivr_bridge_action_sends_transfer_target() {
        let ivr = build_bridge_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("1");

        stack
            .assert_cmd(300, "TransferTarget-bridge", |c| {
                matches!(c, CallCommand::Transfer { target, .. }
                        if target.starts_with("bridge:wss://voip.example.com/ws")
                        && target.contains("return_app=ivr&return_target=test-bridge"))
            })
            .await;

        stack
            .join()
            .await
            .expect("should exit after bridge transfer");
    }

    // ── 15. Queue action sends TransferTarget queue:{target} ──

    #[tokio::test]
    async fn test_ivr_queue_action_sends_transfer_target() {
        let ivr = build_collect_extension_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("3");

        stack
            .assert_cmd(
                300,
                "TransferTarget-queue",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "queue:sales"),
            )
            .await;

        stack
            .join()
            .await
            .expect("should exit after queue transfer");
    }

    // ── 16. Queue action with return_to_ivr ──

    /// Build an IVR where DTMF "3" sends to queue with return_to_ivr enabled.
    fn build_queue_return_to_ivr_ivr() -> IvrDefinition {
        IvrDefinition {
            name: "test-queue-return".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: "sounds/queue_menu.wav".to_string(),
                timeout_ms: Some(200),
                max_retries: 1,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![
                    MenuEntry {
                        key: "1".to_string(),
                        label: Some("Queue no return".to_string()),
                        action: EntryAction::Queue {
                            target: "normal_queue".to_string(),
                            params: HashMap::new(),
                            return_app: None,
                            return_target: None,
                        },
                    },
                    MenuEntry {
                        key: "2".to_string(),
                        label: Some("Queue with return".to_string()),
                        action: EntryAction::Queue {
                            target: "support".to_string(),
                            params: HashMap::new(),
                            return_app: Some("ivr".into()),
                            return_target: Some("test-queue-return".into()),
                        },
                    },
                    MenuEntry {
                        key: "3".to_string(),
                        label: Some("Queue no return".to_string()),
                        action: EntryAction::Queue {
                            target: "overflow".to_string(),
                            params: HashMap::new(),
                            return_app: None,
                            return_target: None,
                        },
                    },
                ],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        }
    }

    #[tokio::test]
    async fn test_ivr_queue_action_default_no_return_to_ivr() {
        let ivr = build_queue_return_to_ivr_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        // Press "1" → Queue without return_to_ivr (None) → plain queue: target
        stack.dtmf("1");

        stack
            .assert_cmd(
                300,
                "TransferTarget-queue-no-return",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "queue:normal_queue"),
            )
            .await;

        stack
            .join()
            .await
            .expect("should exit after queue transfer");
    }

    #[tokio::test]
    async fn test_ivr_queue_action_with_return_to_ivr() {
        let ivr = build_queue_return_to_ivr_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        // Press "2" → Queue with return_to_ivr: true
        // Should encode the IVR name in the transfer target
        stack.dtmf("2");

        stack
            .assert_cmd(300, "TransferTarget-queue-with-return", |c| {
                matches!(c, CallCommand::Transfer { target, .. }
                        if target == "queue:support?return_app=ivr&return_target=test-queue-return&return_ivr_resume=1")
            })
            .await;

        stack
            .join()
            .await
            .expect("should exit after queue transfer");
    }

    #[tokio::test]
    async fn test_ivr_queue_action_return_to_ivr_false() {
        let ivr = build_queue_return_to_ivr_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        // Press "3" → Queue with return_to_ivr: Some(false) → plain queue: target
        stack.dtmf("3");

        stack
            .assert_cmd(
                300,
                "TransferTarget-queue-return-false",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "queue:overflow"),
            )
            .await;

        stack
            .join()
            .await
            .expect("should exit after queue transfer");
    }

    // ── Webhook helpers ──────────────────────────────────────────────────────

    /// Spawn a one-shot axum HTTP server that always returns `body`.
    /// Returns the base URL (e.g. `"http://127.0.0.1:PORT"`).
    async fn spawn_webhook_server(body: serde_json::Value) -> String {
        super::super::testing::spawn_static_json_server("/hook", body).await
    }

    /// Build an IVR definition whose root menu contains a single webhook entry
    /// on key "1", pointing to the given URL.
    fn build_webhook_ivr(url: impl Into<String>, method: Option<&str>) -> IvrDefinition {
        IvrDefinition {
            name: "webhook-ivr".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: "sounds/welcome.wav".to_string(),
                timeout_ms: Some(200),
                max_retries: 1,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![MenuEntry {
                    key: "1".to_string(),
                    label: Some("Webhook".to_string()),
                    action: EntryAction::Webhook {
                        url: url.into(),
                        method: method.map(|s| s.to_string()),
                        headers: HashMap::new(),
                        variables: None,
                        timeout: 10,
                    },
                }],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        }
    }

    // ── 17. Webhook → transfer ────────────────────────────────────────────────

    #[tokio::test]
    async fn test_ivr_webhook_transfer() {
        let url = spawn_webhook_server(serde_json::json!({
            "action": "transfer",
            "params": { "target": "9001" }
        }))
        .await;

        let ivr = build_webhook_ivr(&url, None);
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-greeting", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");

        // Press "1" → webhook fires → transfer to 9001
        stack.dtmf("1");

        stack
            .assert_cmd(
                1000,
                "TransferTarget-9001",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "9001"),
            )
            .await;

        stack
            .join()
            .await
            .expect("should exit after webhook transfer");
    }

    // ── 18. Webhook → hangup ─────────────────────────────────────────────────

    #[tokio::test]
    async fn test_ivr_webhook_hangup() {
        let url = spawn_webhook_server(serde_json::json!({
            "action": "hangup",
            "params": { "prompt": null }
        }))
        .await;

        let ivr = build_webhook_ivr(&url, None);
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("1");

        stack
            .assert_cmd(1000, "Hangup-webhook", |c| {
                matches!(c, CallCommand::Hangup(_))
            })
            .await;
    }

    // ── 19. Webhook → hangup with goodbye prompt ──────────────────────────────

    #[tokio::test]
    async fn test_ivr_webhook_hangup_with_prompt() {
        let url = spawn_webhook_server(serde_json::json!({
            "action": "hangup",
            "params": { "prompt": "sounds/goodbye.wav" }
        }))
        .await;

        let ivr = build_webhook_ivr(&url, None);
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("1");

        // Webhook → hangup with prompt → play goodbye
        stack
            .assert_cmd(1000, "PlayPrompt-goodbye", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // After goodbye completes → hangup
        stack.audio_complete("default");
        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    // ── 20. Webhook → play announcement ──────────────────────────────────────

    #[tokio::test]
    async fn test_ivr_webhook_play() {
        let url = spawn_webhook_server(serde_json::json!({
            "action": "play",
            "params": { "prompt": "sounds/info.wav" }
        }))
        .await;

        let ivr = build_webhook_ivr(&url, None);
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("1");

        // Webhook → play announcement
        stack
            .assert_cmd(1000, "PlayPrompt-info", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Announcement completes → returns to root greeting
        stack.audio_complete("default");
        stack
            .assert_cmd(2000, "PlayPrompt-root-again", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 21. Webhook → menu navigation ────────────────────────────────────────

    #[tokio::test]
    async fn test_ivr_webhook_menu() {
        use crate::call::app::ivr_config::MenuNode;

        let url = spawn_webhook_server(serde_json::json!({
            "action": "menu",
            "params": { "menu": "support" }
        }))
        .await;

        let mut ivr = build_webhook_ivr(&url, None);

        // Add the "support" sub-menu
        ivr.menus.insert(
            "support".to_string(),
            MenuNode {
                greeting: "sounds/support.wav".to_string(),
                timeout_ms: Some(200),
                max_retries: 1,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![MenuEntry {
                    key: "1".to_string(),
                    label: Some("Billing".to_string()),
                    action: EntryAction::Transfer {
                        target: "3001".to_string(),
                        headers: HashMap::new(),
                        params: HashMap::new(),
                        return_app: None,
                        return_target: None,
                    },
                }],
                ..Default::default()
            },
        );

        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-root", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");

        stack.dtmf("1");

        // Webhook → navigate to "support" sub-menu
        stack
            .assert_cmd(1000, "PlayPrompt-support", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Press "1" in support menu → transfer to billing
        stack.audio_complete("default");
        stack.dtmf("1");
        stack
            .join()
            .await
            .expect("should exit after billing transfer");
    }

    // ── 22. Webhook → repeat current menu ────────────────────────────────────

    #[tokio::test]
    async fn test_ivr_webhook_repeat() {
        let url = spawn_webhook_server(serde_json::json!({ "action": "repeat" })).await;

        let ivr = build_webhook_ivr(&url, None);
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("1");

        // Webhook → repeat → re-play root greeting
        stack
            .assert_cmd(1000, "PlayPrompt-repeat", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 23. Webhook → queue ───────────────────────────────────────────────────

    #[tokio::test]
    async fn test_ivr_webhook_queue() {
        let url = spawn_webhook_server(serde_json::json!({
            "action": "queue",
            "params": { "target": "sales" }
        }))
        .await;

        let ivr = build_webhook_ivr(&url, None);
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("1");

        stack
            .assert_cmd(
                1000,
                "TransferTarget-queue",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "queue:sales"),
            )
            .await;

        stack
            .join()
            .await
            .expect("should exit after queue transfer");
    }

    // ── 24. Webhook → voicemail ───────────────────────────────────────────────

    #[tokio::test]
    async fn test_ivr_webhook_voicemail() {
        let url = spawn_webhook_server(serde_json::json!({
            "action": "voicemail",
            "params": { "target": "2001" }
        }))
        .await;

        let ivr = build_webhook_ivr(&url, None);
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("1");

        stack
            .assert_cmd(
                1000,
                "TransferTarget-voicemail",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "voicemail:2001"),
            )
            .await;

        stack
            .join()
            .await
            .expect("should exit after voicemail transfer");
    }

    // ── 25. Webhook → collect_extension ──────────────────────────────────────

    #[tokio::test]
    async fn test_ivr_webhook_collect_extension() {
        let url = spawn_webhook_server(serde_json::json!({
            "action": "collect_extension",
            "params": {
                "prompt": "sounds/enter_ext.wav",
                "min_digits": 2,
                "max_digits": 4,
                "inter_digit_timeout_ms": 100
            }
        }))
        .await;

        let ivr = build_webhook_ivr(&url, None);
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("1");

        // Webhook → collect_extension → play collect prompt
        stack
            .assert_cmd(1000, "PlayPrompt-collect", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Dial digits: 4 2 # (terminator)
        tokio::time::sleep(Duration::from_millis(20)).await;
        stack.dtmf("4");
        tokio::time::sleep(Duration::from_millis(20)).await;
        stack.dtmf("2");
        tokio::time::sleep(Duration::from_millis(20)).await;
        stack.dtmf("#");

        stack
            .assert_cmd(
                400,
                "TransferTarget-ext",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "42"),
            )
            .await;

        stack
            .join()
            .await
            .expect("should exit after collect transfer");
    }

    // ── 26. Webhook GET method ────────────────────────────────────────────────

    #[tokio::test]
    async fn test_ivr_webhook_get_method() {
        // GET webhooks pass context as query params; server still returns a command
        let url = spawn_webhook_server(serde_json::json!({
            "action": "transfer",
            "params": { "target": "7777" }
        }))
        .await;

        let ivr = build_webhook_ivr(&url, Some("GET"));
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("1");

        stack
            .assert_cmd(
                1000,
                "TransferTarget-7777",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "7777"),
            )
            .await;

        stack
            .join()
            .await
            .expect("should exit after GET webhook transfer");
    }

    // ── 27. Webhook error → fallback to current menu ──────────────────────────

    #[tokio::test]
    async fn test_ivr_webhook_error_fallback() {
        // Point at a port nothing is listening on → connection refused
        let port = portpicker::pick_unused_port().expect("no free port");
        let url = format!("http://127.0.0.1:{}/hook", port);

        let ivr = build_webhook_ivr(&url, None);
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        // Trigger webhook entry — it will fail (connection refused)
        stack.dtmf("1");

        // On error the IVR should fall back: re-enter current menu (re-play greeting).
        // 5s, not 2s: Windows retries a refused loopback connect for ~2s before
        // reporting the error, while Linux fails it immediately.
        stack
            .assert_cmd(5000, "PlayPrompt-fallback-greeting", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 16. Remote hangup during CollectExtension ──

    #[tokio::test]
    async fn test_ivr_remote_hangup_during_collect_extension() {
        let ivr = build_collect_extension_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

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
        stack.audio_complete("default");

        stack.dtmf("1");
        stack
            .assert_cmd(2000, "PlayPrompt-collect", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        tokio::time::sleep(Duration::from_millis(10)).await;
        stack.remote_hangup();

        let result = stack.join().await;
        assert!(
            result.is_err(),
            "hangup during collect_extension should propagate as error"
        );
    }

    // ── 28. PlayAndHangup: plays prompt then hangs up with SIP code ───────────

    fn build_play_and_hangup_ivr() -> IvrDefinition {
        IvrDefinition {
            name: "play-and-hangup-ivr".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: "sounds/welcome.wav".to_string(),
                timeout_ms: Some(200),
                max_retries: 1,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![
                    MenuEntry {
                        key: "4".to_string(),
                        label: Some("Busy".to_string()),
                        action: EntryAction::PlayAndHangup {
                            prompt: Some("sounds/busy.wav".to_string()),
                            prompt_text: None,
                            prompt_voice: None,
                            code: Some(486),

                            delay_before_ms: 0,
                            delay_after_ms: 0,
                        },
                    },
                    MenuEntry {
                        key: "5".to_string(),
                        label: Some("Service Unavailable".to_string()),
                        action: EntryAction::PlayAndHangup {
                            prompt: None,
                            prompt_text: None,
                            prompt_voice: None,
                            code: Some(503),

                            delay_before_ms: 0,
                            delay_after_ms: 0,
                        },
                    },
                    MenuEntry {
                        key: "6".to_string(),
                        label: Some("Goodbye no code".to_string()),
                        action: EntryAction::PlayAndHangup {
                            prompt: Some("sounds/goodbye.wav".to_string()),
                            prompt_text: None,
                            prompt_voice: None,
                            code: None,

                            delay_before_ms: 0,
                            delay_after_ms: 0,
                        },
                    },
                ],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        }
    }

    #[tokio::test]
    async fn test_ivr_play_and_hangup_with_code() {
        let ivr = build_play_and_hangup_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-greeting", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");

        // Press "4" → PlayAndHangup with prompt and code 486
        stack.dtmf("4");

        // Should play the busy prompt
        stack
            .assert_cmd(2000, "PlayPrompt-busy", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // After prompt completes → hangup with SIP code 486
        stack.audio_complete("default");
        stack
            .assert_cmd(2000, "Hangup-486", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    #[tokio::test]
    async fn test_ivr_play_and_hangup_no_prompt() {
        let ivr = build_play_and_hangup_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-greeting", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");

        // Press "5" → PlayAndHangup with no prompt, code 503
        stack.dtmf("5");

        // No prompt — should hang up immediately with SIP code 503
        stack
            .assert_cmd(2000, "Hangup-503", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    #[tokio::test]
    async fn test_ivr_play_and_hangup_without_code() {
        let ivr = build_play_and_hangup_ivr();
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-greeting", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");

        // Press "6" → PlayAndHangup with prompt but NO status code
        stack.dtmf("6");

        // Should play the goodbye prompt
        stack
            .assert_cmd(2000, "PlayPrompt-goodbye", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // After prompt completes → hangup with code: None (normal hangup)
        stack.audio_complete("default");
        stack
            .assert_cmd(2000, "Hangup-no-code", |c| {
                matches!(c, CallCommand::Hangup(_))
            })
            .await;
    }

    // ── E2E helpers ────────────────────────────────────────────────────────

    /// Create a minimal WAV file with `num_samples` mono 16-bit PCM samples at 8 kHz.
    /// Returns the path as a String.
    fn create_e2e_wav(name: &str, num_samples: usize) -> String {
        let temp_dir = std::env::temp_dir();
        let path = temp_dir.join(name);
        let spec = crate::media::wav_reader::WavSpec {
            channels: 1,
            sample_rate: 8000,
            bits_per_sample: 16,
            sample_format: crate::media::wav_reader::SampleFormat::Int,
        };
        let mut writer = crate::media::wav_reader::WavWriter::create(path.to_str().unwrap(), spec)
            .expect("WavWriter");
        for i in 0..num_samples {
            let sample = ((i as f32 / 8.0).sin() * 1000.0) as i16;
            writer.write_sample(sample).expect("write_sample");
        }
        writer.finalize().expect("finalize");
        path.to_string_lossy().to_string()
    }

    /// Simulate file playback for a PlayPrompt command: read the WAV to
    /// compute its real duration, then emit `AudioComplete` into the
    /// MockCallStack event channel once that duration elapses.
    async fn wire_real_playback(audio_file: &str, stack: &MockCallStack) {
        use crate::call::app::ControllerEvent;
        use crate::media::wav_reader::WavReader;

        let duration = std::fs::File::open(audio_file)
            .ok()
            .and_then(|f| WavReader::new(f).ok())
            .map(|r| {
                let rate = r.spec().sample_rate.max(1);
                Duration::from_secs_f64(r.duration() as f64 / rate as f64)
            })
            .unwrap_or(Duration::from_millis(20));

        let tx = stack.event_sender();
        crate::utils::spawn(async move {
            tokio::time::sleep(duration).await;
            let _ = tx.send(ControllerEvent::AudioComplete {
                track_id: "caller".to_string(),
                interrupted: false,
            });
        });
    }

    /// Expect the next command to be PlayPrompt matching `expected_path` and
    /// simulate its playback to completion.
    async fn expect_and_play(stack: &mut MockCallStack, expected_path: &str, label: &str) {
        let cmd = stack
            .next_cmd(500)
            .await
            .unwrap_or_else(|| panic!("timed out waiting for PlayPrompt ({label})"));
        let audio_file = match &cmd {
            CallCommand::Play {
                source: MediaSource::File { path },
                ..
            } => {
                assert_eq!(path, expected_path, "Play path mismatch ({label})");
                path.clone()
            }
            other => panic!("Expected Play ({label}), got {other:?}"),
        };
        wire_real_playback(&audio_file, stack).await
    }

    // ── E2E: simulated playback completion drives IVR AudioComplete ──────────────

    /// End-to-end integration test: a simulated playback of a real WAV file
    /// fires on_end, which emits `MockCallStack::audio_complete("default")`
    /// — verifying the full pipeline:
    ///
    ///   IVR emits PlayPrompt → playback starts → WAV exhausted →
    ///   on_end → AudioComplete injected → IVR advances state
    #[tokio::test]
    async fn test_ivr_real_file_playback_drives_audio_complete() {
        use tokio::fs;

        let greeting_path = create_e2e_wav("test_ivr_e2e_greeting.wav", 160);

        let ivr = IvrDefinition {
            name: "e2e-ivr".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: greeting_path.clone(),
                timeout_ms: Some(2000),
                max_retries: 1,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![MenuEntry {
                    key: "1".to_string(),
                    label: Some("Transfer".to_string()),
                    action: EntryAction::Transfer {
                        target: "2001".to_string(),
                        headers: HashMap::new(),
                        params: HashMap::new(),
                        return_app: None,
                        return_target: None,
                    },
                }],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        };

        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        expect_and_play(&mut stack, &greeting_path, "root greeting").await;

        // Real file completes → IVR enters WaitingDtmf → no command emitted
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            stack.drain_cmds().is_empty(),
            "IVR should be idle waiting for DTMF after real file completion"
        );

        stack.dtmf("1");
        stack
            .join()
            .await
            .expect("IVR should exit cleanly after transfer");

        let _ = fs::remove_file(&greeting_path).await;
    }

    // ── E2E: multi-step flow with real file playback ─────────────────────────

    /// Full multi-step e2e: root greeting (real WAV) → DTMF "2" to sub-menu →
    /// sub-menu greeting (real WAV) → DTMF "1" → transfer.
    /// Verifies that multiple consecutive simulated playback completions drive the
    /// IVR state machine correctly across menu transitions.
    #[tokio::test]
    async fn test_ivr_e2e_submenu_real_playback() {
        use tokio::fs;

        let root_wav = create_e2e_wav("test_ivr_e2e_root.wav", 160);
        let sub_wav = create_e2e_wav("test_ivr_e2e_sub.wav", 320);

        let ivr = IvrDefinition {
            name: "e2e-submenu".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: root_wav.clone(),
                timeout_ms: Some(2000),
                max_retries: 1,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![MenuEntry {
                    key: "2".to_string(),
                    label: Some("Support".to_string()),
                    action: EntryAction::Menu {
                        menu: "support".to_string(),
                    },
                }],
                ..Default::default()
            }),
            menus: {
                let mut m = HashMap::new();
                m.insert(
                    "support".to_string(),
                    MenuNode {
                        greeting: sub_wav.clone(),
                        timeout_ms: Some(2000),
                        max_retries: 1,
                        invalid_prompt: None,
                        timeout_action: Some(EntryAction::Hangup {
                            prompt: None,
                            prompt_text: None,
                            prompt_voice: None,

                            delay_before_ms: 0,
                            delay_after_ms: 0,
                        }),
                        max_retries_action: Some(EntryAction::Hangup {
                            prompt: None,
                            prompt_text: None,
                            prompt_voice: None,

                            delay_before_ms: 0,
                            delay_after_ms: 0,
                        }),
                        entries: vec![MenuEntry {
                            key: "1".to_string(),
                            label: Some("Billing".to_string()),
                            action: EntryAction::Transfer {
                                target: "3001".to_string(),
                                headers: HashMap::new(),
                                params: HashMap::new(),
                                return_app: None,
                                return_target: None,
                            },
                        }],
                        ..Default::default()
                    },
                );
                m
            },
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        };

        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        // Answer
        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // Root greeting plays with simulated playback
        expect_and_play(&mut stack, &root_wav, "root greeting").await;

        // Wait for real file completion → IVR enters WaitingDtmf
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Navigate to support sub-menu
        stack.dtmf("2");

        // Sub-menu greeting plays with simulated playback
        expect_and_play(&mut stack, &sub_wav, "support greeting").await;

        // Wait for real file completion → IVR enters WaitingDtmf in support menu
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Transfer to billing
        stack.dtmf("1");
        stack
            .join()
            .await
            .expect("IVR should exit cleanly after billing transfer");

        let _ = fs::remove_file(&root_wav).await;
        let _ = fs::remove_file(&sub_wav).await;
    }

    // ── E2E: hangup with goodbye prompt using real files ─────────────────────

    /// Verifies the full chain: greeting (real WAV) → DTMF "0" → goodbye prompt
    /// (real WAV) → hangup. Both audio completions are driven by simulated playback
    /// completion, not simulated.
    #[tokio::test]
    async fn test_ivr_e2e_hangup_with_real_goodbye() {
        use tokio::fs;

        let greeting_wav = create_e2e_wav("test_ivr_e2e_hg_greeting.wav", 160);
        let goodbye_wav = create_e2e_wav("test_ivr_e2e_hg_goodbye.wav", 160);

        let ivr = IvrDefinition {
            name: "e2e-hangup".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: greeting_wav.clone(),
                timeout_ms: Some(2000),
                max_retries: 1,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![MenuEntry {
                    key: "0".to_string(),
                    label: Some("Hangup".to_string()),
                    action: EntryAction::Hangup {
                        prompt: Some(goodbye_wav.clone()),
                        prompt_text: None,
                        prompt_voice: None,

                        delay_before_ms: 0,
                        delay_after_ms: 0,
                    },
                }],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        };

        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // Greeting with simulated playback
        expect_and_play(&mut stack, &greeting_wav, "greeting").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Press "0" → IVR plays goodbye prompt
        stack.dtmf("0");

        // Goodbye prompt with simulated playback
        expect_and_play(&mut stack, &goodbye_wav, "goodbye").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // After goodbye completes → IVR should hang up
        stack
            .assert_cmd(500, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;

        let _ = fs::remove_file(&greeting_wav).await;
        let _ = fs::remove_file(&goodbye_wav).await;
    }

    // ── E2E: invalid key → invalid prompt → replay greeting (all real) ───────

    /// Full invalid-key retry cycle with real file playback:
    ///   greeting (real) → invalid DTMF "7" → invalid prompt (real) →
    ///   greeting replayed (real) → valid DTMF "1" → transfer.
    #[tokio::test]
    async fn test_ivr_e2e_invalid_key_retry_real_playback() {
        use tokio::fs;

        let greeting_wav = create_e2e_wav("test_ivr_e2e_inv_greeting.wav", 160);
        let invalid_wav = create_e2e_wav("test_ivr_e2e_inv_invalid.wav", 160);

        let ivr = IvrDefinition {
            name: "e2e-invalid".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: greeting_wav.clone(),
                timeout_ms: Some(2000),
                max_retries: 2,
                invalid_prompt: Some(invalid_wav.clone()),
                timeout_action: Some(EntryAction::Repeat),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![MenuEntry {
                    key: "1".to_string(),
                    label: Some("Sales".to_string()),
                    action: EntryAction::Transfer {
                        target: "2001".to_string(),
                        headers: HashMap::new(),
                        params: HashMap::new(),
                        return_app: None,
                        return_target: None,
                    },
                }],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        };

        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // 1. Root greeting (real)
        expect_and_play(&mut stack, &greeting_wav, "greeting").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 2. Press invalid key "7"
        stack.dtmf("7");

        // 3. Invalid prompt plays (real)
        expect_and_play(&mut stack, &invalid_wav, "invalid prompt").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 4. After invalid prompt finishes → greeting replays (real)
        expect_and_play(&mut stack, &greeting_wav, "greeting replay").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 5. Press valid key "1" → transfer
        stack.dtmf("1");
        stack.join().await.expect("IVR should exit after transfer");

        let _ = fs::remove_file(&greeting_wav).await;
        let _ = fs::remove_file(&invalid_wav).await;
    }

    // ── E2E: play announcement returns to menu (all real) ────────────────────

    /// Play action: greeting (real) → DTMF "3" → announcement (real) →
    /// returns to root → greeting replayed (real) → DTMF "1" → transfer.
    #[tokio::test]
    async fn test_ivr_e2e_play_returns_to_menu_real() {
        use tokio::fs;

        let greeting_wav = create_e2e_wav("test_ivr_e2e_play_greeting.wav", 160);
        let announce_wav = create_e2e_wav("test_ivr_e2e_play_announce.wav", 320);

        let ivr = IvrDefinition {
            name: "e2e-play".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: greeting_wav.clone(),
                timeout_ms: Some(2000),
                max_retries: 1,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![
                    MenuEntry {
                        key: "3".to_string(),
                        label: Some("Info".to_string()),
                        action: EntryAction::Play {
                            prompt: announce_wav.clone(),
                            prompt_text: None,
                            prompt_voice: None,

                            delay_before_ms: 0,
                            delay_after_ms: 0,
                        },
                    },
                    MenuEntry {
                        key: "1".to_string(),
                        label: Some("Sales".to_string()),
                        action: EntryAction::Transfer {
                            target: "2001".to_string(),
                            headers: HashMap::new(),
                            params: HashMap::new(),
                            return_app: None,
                            return_target: None,
                        },
                    },
                ],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        };

        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // 1. Root greeting (real)
        expect_and_play(&mut stack, &greeting_wav, "greeting").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 2. Press "3" → play announcement
        stack.dtmf("3");

        // 3. Announcement plays (real)
        expect_and_play(&mut stack, &announce_wav, "announcement").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 4. Announcement finishes → returns to root → greeting replays (real)
        expect_and_play(&mut stack, &greeting_wav, "greeting replay").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 5. Press "1" → transfer
        stack.dtmf("1");
        stack.join().await.expect("IVR should exit after transfer");

        let _ = fs::remove_file(&greeting_wav).await;
        let _ = fs::remove_file(&announce_wav).await;
    }

    // ── E2E: DTMF barge-in stops real playback ──────────────────────────────

    /// Verifies that pressing a valid DTMF key while the greeting is still
    /// playing (barge-in) correctly interrupts playback and executes the action.
    /// Uses a longer WAV (1 second) so we can press DTMF before it finishes.
    #[tokio::test]
    async fn test_ivr_e2e_dtmf_bargein_during_real_playback() {
        use tokio::fs;

        // 8000 samples = 1 second — long enough that we can press DTMF mid-play
        let greeting_wav = create_e2e_wav("test_ivr_e2e_bargein.wav", 8000);

        let ivr = IvrDefinition {
            name: "e2e-bargein".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: greeting_wav.clone(),
                timeout_ms: Some(2000),
                max_retries: 1,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![MenuEntry {
                    key: "1".to_string(),
                    label: Some("Sales".to_string()),
                    action: EntryAction::Transfer {
                        target: "2001".to_string(),
                        headers: HashMap::new(),
                        params: HashMap::new(),
                        return_app: None,
                        return_target: None,
                    },
                }],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        };

        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // Greeting starts — we deliberately DO NOT wire real playback completion
        // because we want to barge-in before it finishes.
        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Barge-in: press "1" while greeting is still "playing"
        // (IVR is in PlayingGreeting state, DTMF during greeting triggers barge-in)
        stack.dtmf("1");

        // IVR should execute the transfer without waiting for audio to complete
        stack
            .join()
            .await
            .expect("IVR should exit after barge-in transfer");

        let _ = fs::remove_file(&greeting_wav).await;
    }

    // ── E2E: timeout after real playback → retry → max retries → hangup ─────

    /// Full timeout cycle with real file playback:
    ///   greeting (real) → timeout → greeting replayed (real) → timeout →
    ///   greeting replayed (real) → timeout → max retries → hangup.
    #[tokio::test]
    async fn test_ivr_e2e_timeout_max_retries_real() {
        use tokio::fs;

        let greeting_wav = create_e2e_wav("test_ivr_e2e_timeout.wav", 160);

        let ivr = IvrDefinition {
            name: "e2e-timeout".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: greeting_wav.clone(),
                timeout_ms: Some(150), // short so test does not take long
                max_retries: 2,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Repeat),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![MenuEntry {
                    key: "1".to_string(),
                    label: Some("Sales".to_string()),
                    action: EntryAction::Transfer {
                        target: "2001".to_string(),
                        headers: HashMap::new(),
                        params: HashMap::new(),
                        return_app: None,
                        return_target: None,
                    },
                }],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        };

        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // 1. Initial greeting (real)
        expect_and_play(&mut stack, &greeting_wav, "greeting 1").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // No DTMF → timeout fires (150ms) → repeat → greeting replays (real)
        expect_and_play(&mut stack, &greeting_wav, "greeting 2 (retry 1)").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // No DTMF → timeout again → repeat → greeting replays (real)
        expect_and_play(&mut stack, &greeting_wav, "greeting 3 (retry 2)").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // No DTMF → timeout → max retries exceeded → hangup
        stack
            .assert_cmd(500, "Hangup-max-retries", |c| {
                matches!(c, CallCommand::Hangup(_))
            })
            .await;

        let _ = fs::remove_file(&greeting_wav).await;
    }

    // ── E2E: PlayAndHangup with real file ────────────────────────────────────

    /// PlayAndHangup with SIP code: greeting (real) → DTMF "4" → busy prompt
    /// (real) → hangup with code 486.
    #[tokio::test]
    async fn test_ivr_e2e_play_and_hangup_with_code_real() {
        use tokio::fs;

        let greeting_wav = create_e2e_wav("test_ivr_e2e_pah_greeting.wav", 160);
        let busy_wav = create_e2e_wav("test_ivr_e2e_pah_busy.wav", 160);

        let ivr = IvrDefinition {
            name: "e2e-play-and-hangup".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: greeting_wav.clone(),
                timeout_ms: Some(2000),
                max_retries: 1,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![MenuEntry {
                    key: "4".to_string(),
                    label: Some("Busy".to_string()),
                    action: EntryAction::PlayAndHangup {
                        prompt: Some(busy_wav.clone()),
                        prompt_text: None,
                        prompt_voice: None,
                        code: Some(486),

                        delay_before_ms: 0,
                        delay_after_ms: 0,
                    },
                }],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        };

        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // Greeting (real)
        expect_and_play(&mut stack, &greeting_wav, "greeting").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Press "4" → PlayAndHangup
        stack.dtmf("4");

        // Busy prompt (real)
        expect_and_play(&mut stack, &busy_wav, "busy prompt").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // After busy prompt → hangup with code 486
        stack
            .assert_cmd(500, "Hangup-486", |c| matches!(c, CallCommand::Hangup(_)))
            .await;

        let _ = fs::remove_file(&greeting_wav).await;
        let _ = fs::remove_file(&busy_wav).await;
    }

    #[tokio::test]
    async fn test_ivr_webhook_play_and_hangup() {
        let url = spawn_webhook_server(serde_json::json!({
            "action": "play_and_hangup",
            "params": { "prompt": "sounds/busy.wav", "code": 486 }
        }))
        .await;

        let ivr = build_webhook_ivr(&url, None);
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-greeting", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");

        // Press "1" → webhook fires → play_and_hangup with prompt and code 486
        stack.dtmf("1");

        // Webhook should cause the busy prompt to be played
        stack
            .assert_cmd(1000, "PlayPrompt-busy", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // After prompt completes → hangup with code 486
        stack.audio_complete("default");
        stack
            .assert_cmd(2000, "Hangup-486", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    #[tokio::test]
    async fn test_ivr_with_tts_greeting() {
        use crate::tts::{BodyFormat, HttpTtsConfig, TtsConfig, TtsDriverConfig};
        use axum::{Router, routing::get};
        use std::collections::HashMap;

        // Build a minimal WAV to return from mock TTS server
        let wav = {
            let mut tmp = tempfile::NamedTempFile::with_suffix(".wav").unwrap();
            {
                let spec = crate::media::wav_reader::WavSpec {
                    channels: 1,
                    sample_rate: 8000,
                    bits_per_sample: 16,
                    sample_format: crate::media::wav_reader::SampleFormat::Int,
                };
                let mut writer = crate::media::wav_reader::WavWriter::new(
                    std::io::BufWriter::new(tmp.as_file_mut()),
                    spec,
                )
                .unwrap();
                for _ in 0..800 {
                    writer.write_sample(0i16).unwrap();
                }
                writer.finalize().unwrap();
            }
            std::fs::read(tmp.path()).unwrap()
        };
        let wav_clone = wav.clone();

        let app = Router::new().route(
            "/tts",
            get(
                move |axum::extract::Query(params): axum::extract::Query<
                    HashMap<String, String>,
                >| {
                    let wav = wav_clone.clone();
                    async move {
                        assert_eq!(params.get("text"), Some(&"hello from tts".to_string()));
                        assert_eq!(params.get("voice"), Some(&"xiaoxiao".to_string()));
                        ([("content-type", "audio/wav")], wav)
                    }
                },
            ),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let cache_dir = tempfile::tempdir().unwrap();
        let tts_config = TtsConfig {
            cache_dir: cache_dir.path().to_string_lossy().to_string(),
            cache_ttl_seconds: 3600,
            driver: TtsDriverConfig::Http(HttpTtsConfig {
                url: format!("http://127.0.0.1:{}/tts", port),
                method: "GET".to_string(),
                param_name: "text".to_string(),
                extra_params: {
                    let mut m = HashMap::new();
                    m.insert("voice".to_string(), "xiaoxiao".to_string());
                    m
                },
                headers: HashMap::new(),
                output_format: "wav".to_string(),
                timeout_seconds: 5,
                body_format: BodyFormat::Query,
            }),
        };

        let ivr = IvrDefinition {
            name: "tts-ivr".to_string(),
            description: None,
            lang: Some("en".to_string()),
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: Some(tts_config),
            root: Some(MenuNode {
                greeting: "".to_string(),
                greeting_text: Some("hello from tts".to_string()),
                greeting_voice: Some("xiaoxiao".to_string()),
                timeout_ms: Some(200),
                max_retries: 1,
                invalid_prompt: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                entries: vec![MenuEntry {
                    key: "1".to_string(),
                    label: Some("Sales".to_string()),
                    action: EntryAction::Transfer {
                        target: "2001".to_string(),
                        headers: HashMap::new(),
                        params: HashMap::new(),
                        return_app: None,
                        return_target: None,
                    },
                }],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        };

        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        // The greeting should be resolved via TTS and the path should be under the cache dir
        stack
            .assert_cmd(500, "PlayPrompt-tts-greeting", |c| {
                matches!(
                    c,
                    CallCommand::Play { source: MediaSource::File { path }, .. }
                        if path.contains(cache_dir.path().to_str().unwrap()) && path.ends_with(".wav")
                )
            })
            .await;

        stack.audio_complete("default");

        // DTMF "1" → transfer
        stack.dtmf("1");
        stack
            .assert_cmd(
                200,
                "Transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    // ── URL prompt support ──────────────────────────────────────────────────

    #[tokio::test]
    async fn test_ivr_url_greeting() {
        let ivr = IvrDefinition {
            name: "url-test".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: "https://example.com/sounds/welcome.wav".to_string(),
                timeout_ms: Some(5000),
                max_retries: 1,
                entries: vec![MenuEntry {
                    key: "1".to_string(),
                    label: Some("Sales".to_string()),
                    action: EntryAction::Transfer {
                        target: "2001".to_string(),
                        headers: HashMap::new(),
                        params: HashMap::new(),
                        return_app: None,
                        return_target: None,
                    },
                }],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        };
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: MediaSource::Url { url },
                        ..
                    } if url == "https://example.com/sounds/welcome.wav"
                )
            })
            .await;

        stack.cancel();
        let _ = stack.join().await;
    }

    #[tokio::test]
    async fn test_ivr_hangup_with_url_prompt() {
        let ivr = IvrDefinition {
            name: "url-hangup-test".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: "sounds/welcome.wav".to_string(),
                timeout_ms: Some(5000),
                max_retries: 1,
                entries: vec![MenuEntry {
                    key: "0".to_string(),
                    label: Some("Hangup".to_string()),
                    action: EntryAction::Hangup {
                        prompt: Some("https://example.com/sounds/goodbye.wav".to_string()),
                        prompt_text: None,
                        prompt_voice: None,

                        delay_before_ms: 0,
                        delay_after_ms: 0,
                    },
                }],
                ..Default::default()
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        };
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;

        stack
            .assert_cmd(2000, "PlayPrompt", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: MediaSource::File { .. },
                        ..
                    }
                )
            })
            .await;
        stack.audio_complete("default");

        stack.dtmf("0");

        stack
            .assert_cmd(2000, "PlayPrompt-goodbye", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: MediaSource::Url { url },
                        ..
                    } if url == "https://example.com/sounds/goodbye.wav"
                )
            })
            .await;

        stack.audio_complete("default");
        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    // ── 14. ivr.exec: IvrExecResult written to extensions on transfer ──

    #[tokio::test]
    async fn test_ivr_exec_writes_result_to_extensions() {
        use crate::proxy::proxy_call::ivr_exec_hook::{IvrExecResult, IvrExecState};
        use crate::proxy::proxy_call::session_hooks::SessionExtensions;
        use chrono::Utc;

        let ivr = build_simple_ivr();
        let ext = SessionExtensions::new();

        // Pre-set IvrExecState to simulate ivr.exec flow.
        {
            let mut guard = ext.write();
            guard.insert(IvrExecState {
                app_execution_id: Some(1),
                request_id: "test-req".into(),
                held_leg: Some(crate::call::domain::LegId::from("callee")),
                initiator_leg: crate::call::domain::LegId::from("callee"),
                webhook_url: None,
                webhook_allow_private_hosts: false,
                app_name: "ivr".into(),
                metadata: serde_json::Value::Null,
            });
        }

        // Build ApplicationContext with pre-seeded session_extensions.
        let app_ctx = crate::call::app::ApplicationContext {
            session_vars: std::sync::Arc::new(dashmap::DashMap::new()),
            db: Default::default(),
            http_client: reqwest::Client::new(),
            call_info: crate::call::app::CallInfo {
                session_id: "test-session".into(),
                caller: "caller".into(),
                callee: "1000".into(),
                direction: "inbound".into(),
                started_at: Utc::now(),
                sip_headers: HashMap::new(),
                route_name: None,
            },
            invocation: Some(crate::call::app::AppInvocationContext {
                app_execution_id: 1,
                ..Default::default()
            }),
            config: std::sync::Arc::new(crate::config::Config::default()),
            rwi_gateway: None,
            ivr_trace: None,
            session_extensions: ext.clone(),
            pending_queue: std::sync::Arc::new(parking_lot::Mutex::new(None)),
            app_factory: None,
        };

        let mut stack = crate::call::app::testing::MockCallStack::run_with_context(
            Box::new(IvrApp::new(ivr)),
            app_ctx,
        );

        // Answer + play greeting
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

        // Greeting complete → DTMF "1" → Transfer
        stack.audio_complete("default");
        stack.dtmf("1");

        // IVR should emit Transfer command and write IvrExecResult.
        stack
            .assert_cmd(2000, "Transfer", |c| {
                matches!(c, CallCommand::Transfer { .. })
            })
            .await;

        // Verify IvrExecResult was written to extensions.
        let guard = ext.read();
        let result = guard.get::<IvrExecResult>().cloned();
        assert!(result.is_some(), "IvrExecResult should be written");
        let result = result.unwrap();
        assert_eq!(result.status, "transferred");
        assert_eq!(result.reason, "agent_transfer");
        assert!(
            result.routing_target.is_some(),
            "routing_target should be set for Transfer"
        );

        stack.cancel();
        let _ = stack.join().await;
    }

    // ── 40. PlayAndHangup `delay_after_ms`: hangup must wait the configured
    // hold after the prompt finishes (on top of the media layer's EOF tail).

    #[tokio::test]
    async fn test_ivr_play_and_hangup_delay_after_holds_hangup() {
        let ivr = IvrDefinition {
            name: "delay-hangup-ivr".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: "sounds/welcome.wav".to_string(),
                greeting_text: None,
                greeting_voice: None,
                timeout_ms: Some(200),
                max_retries: 1,
                invalid_prompt: None,
                invalid_text: None,
                invalid_voice: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,
                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                max_retries_action: None,
                unknown_key_action: None,
                entries: vec![MenuEntry {
                    key: "1".to_string(),
                    label: None,
                    action: EntryAction::PlayAndHangup {
                        prompt: Some("sounds/goodbye.wav".to_string()),
                        prompt_text: None,
                        prompt_voice: None,
                        code: None,
                        delay_before_ms: 0,
                        delay_after_ms: 400,
                    },
                }],
            }),
            menus: HashMap::new(),
            ivr_mode: None,
            provider: None,
            ivr_fallback: None,
        };
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");

        stack
            .assert_cmd(2000, "AcceptCall", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayPrompt-greeting", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("default");

        // Press "1" → PlayAndHangup with a 400 ms delay_after_ms.
        stack.dtmf("1");

        stack
            .assert_cmd(2000, "PlayPrompt-goodbye", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        let start = Instant::now();
        stack.audio_complete("default");
        stack
            .assert_cmd(2000, "Hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
        let elapsed = start.elapsed();

        assert!(
            elapsed >= Duration::from_millis(350),
            "hangup must be held for delay_after_ms (400 ms), took {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "hangup must not be delayed excessively, took {elapsed:?}"
        );
    }
}

#[cfg(test)]
mod direct_dial_tests {
    use crate::call::app::ivr::IvrApp;
    use crate::call::app::ivr_config::{EntryAction, IvrDefinition, MenuEntry, MenuNode};
    use crate::call::app::testing::MockCallStack;
    use crate::call::domain::CallCommand;
    use crate::call::domain::MediaSource;
    use std::collections::HashMap;
    use std::time::Duration;

    fn collect_action(
        min_digits: Option<usize>,
        max_digits: Option<usize>,
        inter_digit_timeout_ms: u64,
    ) -> EntryAction {
        EntryAction::CollectExtension {
            prompt: "sounds/enter_extension.wav".to_string(),
            prompt_text: None,
            prompt_voice: None,
            min_digits,
            max_digits,
            end_key: None,
            invalid_prompt: None,
            invalid_text: None,
            invalid_voice: None,
            max_attempts: None,
            inter_digit_timeout_ms,
        }
    }

    fn direct_dial_ivr(action: Option<EntryAction>) -> IvrDefinition {
        IvrDefinition {
            name: "test-direct-dial".to_string(),
            description: None,
            lang: None,
            default_voice: None,
            dynamic_build: false,
            ivr_mode: None,
            provider: None,
            business_hours: None,
            tts: None,
            root: Some(MenuNode {
                greeting: "sounds/welcome.wav".to_string(),
                greeting_text: None,
                greeting_voice: None,
                timeout_ms: Some(5000),
                max_retries: 1,
                invalid_prompt: None,
                invalid_text: None,
                invalid_voice: None,
                timeout_action: Some(EntryAction::Repeat),
                max_retries_action: Some(EntryAction::Repeat),
                unknown_key_action: action,
                entries: vec![MenuEntry {
                    key: "2".to_string(),
                    label: None,
                    action: EntryAction::Voicemail {
                        target: "1003".to_string(),
                    },
                }],
            }),
            menus: HashMap::new(),
            ivr_fallback: None,
        }
    }

    async fn start_to_greeting(ivr: IvrDefinition) -> MockCallStack {
        let mut stack = MockCallStack::run(Box::new(IvrApp::new(ivr)), "caller", "1000");
        stack
            .assert_cmd(2000, "AcceptCall", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "PlayGreeting", |c| {
                matches!(c, CallCommand::Play { source: MediaSource::File { path }, .. } if path.contains("welcome.wav"))
            })
            .await;
        stack
    }

    async fn expect_greeting_replay(stack: &mut MockCallStack) {
        stack
            .assert_cmd(1500, "ReplayGreeting", |c| {
                matches!(c, CallCommand::Play { source: MediaSource::File { path }, .. } if path.contains("welcome.wav"))
            })
            .await;
    }

    fn assert_no_transfer(stack: &mut MockCallStack) {
        let cmds = stack.drain_cmds();
        assert!(
            cmds.iter().all(|c| !matches!(c, CallCommand::Transfer { .. })),
            "incomplete/ignored input must not transfer: {cmds:?}"
        );
    }

    /// Greeting-time unmapped digit starts direct dial and reaching the exact
    /// length transfers immediately (no terminator needed).
    #[tokio::test]
    async fn test_greeting_parallel_direct_dial_exact_length() {
        let ivr = direct_dial_ivr(Some(collect_action(Some(4), Some(4), 60)));
        let mut stack = start_to_greeting(ivr).await;

        // No audio_complete: press while the greeting is still playing.
        stack.dtmf("1");
        stack
            .assert_cmd(2000, "StopGreeting", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayCollectPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        for digit in ["0", "0", "2"] {
            stack.dtmf(digit);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        stack
            .assert_cmd(600, "Transfer1002", |c| {
                matches!(c, CallCommand::Transfer { target, .. } if target == "1002")
            })
            .await;
        stack.join().await.expect("should exit after transfer");
    }

    /// A mapped menu key still wins during greeting and cuts the greeting.
    #[tokio::test]
    async fn test_greeting_menu_key_barge_in_still_wins() {
        let ivr = direct_dial_ivr(Some(collect_action(Some(4), Some(4), 60)));
        let mut stack = start_to_greeting(ivr).await;

        stack.dtmf("2");
        stack
            .assert_cmd(2000, "StopGreeting", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "TransferVoicemail", |c| {
                matches!(c, CallCommand::Transfer { target, .. } if target == "voicemail:1003")
            })
            .await;
        stack.join().await.expect("should exit after voicemail transfer");
    }

    /// Without `unknown_key_action`, unmapped digits during greeting are still
    /// ignored (legacy behaviour).
    #[tokio::test]
    async fn test_greeting_unmapped_digit_ignored_without_unknown_key_action() {
        let ivr = direct_dial_ivr(None);
        let mut stack = start_to_greeting(ivr).await;

        stack.dtmf("9");
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_no_transfer(&mut stack);
        let cmds = stack.drain_cmds();
        assert!(
            cmds.is_empty(),
            "ignored greeting digit must not emit commands: {cmds:?}"
        );
        stack.cancel();
        let _ = stack.join().await;
    }

    /// `Min(4) && Max(4)` (exact) rejects incomplete input on inter-digit
    /// timeout and returns to the menu instead of transferring "100".
    #[tokio::test]
    async fn test_collect_exact_rejects_incomplete_and_returns_to_menu() {
        let ivr = direct_dial_ivr(Some(collect_action(Some(4), Some(4), 40)));
        let mut stack = start_to_greeting(ivr).await;

        stack.dtmf("1");
        stack
            .assert_cmd(2000, "StopGreeting", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayCollectPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.dtmf("0");
        tokio::time::sleep(Duration::from_millis(10)).await;
        stack.dtmf("0");

        // Inter-digit timeout (40 ms) ends collection with only "100" (3/4).
        expect_greeting_replay(&mut stack).await;
        assert_no_transfer(&mut stack);
        stack.cancel();
        let _ = stack.join().await;
    }

    /// Terminator (`#` by default) before `min` is also rejected for exact
    /// length policies.
    #[tokio::test]
    async fn test_collect_exact_rejects_terminator_before_full_length() {
        let ivr = direct_dial_ivr(Some(collect_action(Some(4), Some(4), 500)));
        let mut stack = start_to_greeting(ivr).await;

        stack.dtmf("1");
        stack
            .assert_cmd(2000, "StopGreeting", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayCollectPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.dtmf("0");
        tokio::time::sleep(Duration::from_millis(10)).await;
        stack.dtmf("#");

        expect_greeting_replay(&mut stack).await;
        assert_no_transfer(&mut stack);
        stack.cancel();
        let _ = stack.join().await;
    }

    /// `Min(2) && Max(4)`: two digits followed by timeout commit and transfer.
    #[tokio::test]
    async fn test_collect_range_commits_on_timeout_when_min_reached() {
        let ivr = direct_dial_ivr(Some(collect_action(Some(2), Some(4), 40)));
        let mut stack = start_to_greeting(ivr).await;

        stack.dtmf("1");
        stack
            .assert_cmd(2000, "StopGreeting", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayCollectPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.dtmf("2");
        stack
            .assert_cmd(1000, "Transfer12", |c| {
                matches!(c, CallCommand::Transfer { target, .. } if target == "12")
            })
            .await;
        stack.join().await.expect("should exit after range transfer");
    }

    /// `Min(2) && Max(4)`: one digit followed by timeout is below `min`, so it
    /// returns to the menu without transferring.
    #[tokio::test]
    async fn test_collect_range_below_min_returns_to_menu() {
        let ivr = direct_dial_ivr(Some(collect_action(Some(2), Some(4), 40)));
        let mut stack = start_to_greeting(ivr).await;

        stack.dtmf("1");
        stack
            .assert_cmd(2000, "StopGreeting", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayCollectPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        expect_greeting_replay(&mut stack).await;
        assert_no_transfer(&mut stack);
        stack.cancel();
        let _ = stack.join().await;
    }

    /// `Max(4)` alone accepts 1..=4 digits; a single digit commits on timeout.
    #[tokio::test]
    async fn test_collect_max_only_accepts_short_extension() {
        let ivr = direct_dial_ivr(Some(collect_action(None, Some(4), 40)));
        let mut stack = start_to_greeting(ivr).await;

        stack.dtmf("1");
        stack
            .assert_cmd(2000, "StopGreeting", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayCollectPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack
            .assert_cmd(1000, "Transfer1", |c| {
                matches!(c, CallCommand::Transfer { target, .. } if target == "1")
            })
            .await;
        stack.join().await.expect("should exit after max-only transfer");
    }

    /// `Min(4)` alone behaves as exact 4.
    #[tokio::test]
    async fn test_collect_min_only_is_exact() {
        let ivr = direct_dial_ivr(Some(collect_action(Some(4), None, 40)));
        let mut stack = start_to_greeting(ivr).await;

        stack.dtmf("1");
        stack
            .assert_cmd(2000, "StopGreeting", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayCollectPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.dtmf("0");
        tokio::time::sleep(Duration::from_millis(10)).await;
        stack.dtmf("0");

        expect_greeting_replay(&mut stack).await;
        assert_no_transfer(&mut stack);
        stack.cancel();
        let _ = stack.join().await;
    }

    /// Custom `end_key` terminates collection early and commits a valid length.
    #[tokio::test]
    async fn test_collect_custom_end_key() {
        let mut action = collect_action(Some(2), Some(4), 5000);
        if let EntryAction::CollectExtension { end_key, .. } = &mut action {
            *end_key = Some("*".to_string());
        }
        let ivr = direct_dial_ivr(Some(action));
        let mut stack = start_to_greeting(ivr).await;

        stack.dtmf("1");
        stack
            .assert_cmd(2000, "StopGreeting", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayCollectPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.dtmf("2");
        tokio::time::sleep(Duration::from_millis(10)).await;
        stack.dtmf("*");
        stack
            .assert_cmd(600, "Transfer12ByCustomEndKey", |c| {
                matches!(c, CallCommand::Transfer { target, .. } if target == "12")
            })
            .await;
        stack.join().await.expect("should exit after custom end_key");
    }

    /// `invalid_prompt` + `max_attempts > 1`: first attempt is incomplete,
    /// replay the invalid prompt, then the second attempt succeeds.
    #[tokio::test]
    async fn test_collect_invalid_prompt_retry_then_success() {
        let mut action = collect_action(Some(4), Some(4), 40);
        if let EntryAction::CollectExtension {
            invalid_prompt,
            max_attempts,
            ..
        } = &mut action
        {
            *invalid_prompt = Some("sounds/invalid_extension.wav".to_string());
            *max_attempts = Some(2);
        }
        let ivr = direct_dial_ivr(Some(action));
        let mut stack = start_to_greeting(ivr).await;

        stack.dtmf("1");
        stack
            .assert_cmd(2000, "StopGreeting", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayCollectPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        // Attempt 1: only "10" (2/4) → incomplete.
        stack.dtmf("0");
        tokio::time::sleep(Duration::from_millis(10)).await;

        let cmd = stack
            .next_cmd(1500)
            .await
            .expect("invalid prompt Play command");
        let track_id = match &cmd {
            CallCommand::Play {
                source: MediaSource::File { path },
                options,
                ..
            } => {
                assert!(
                    path.contains("invalid_extension.wav"),
                    "expected invalid prompt, got {path}"
                );
                options
                    .as_ref()
                    .and_then(|opts| opts.track_id.clone())
                    .expect("invalid prompt play must carry a track id")
            }
            other => panic!("expected invalid prompt Play, got {other:?}"),
        };

        // Finish the invalid prompt; then attempt 2 collects a fresh extension.
        stack.audio_complete(track_id);
        stack
            .assert_cmd(2000, "PlayCollectPromptAgain", |c| {
                matches!(c, CallCommand::Play { source: MediaSource::File { path }, .. } if path.contains("enter_extension.wav"))
            })
            .await;

        for digit in ["1", "0", "0", "2"] {
            stack.dtmf(digit);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        stack
            .assert_cmd(600, "Transfer1002AfterRetry", |c| {
                matches!(c, CallCommand::Transfer { target, .. } if target == "1002")
            })
            .await;
        stack.join().await.expect("should exit after retry transfer");
    }

    /// `invalid_prompt` retries exhausted → back to menu.
    #[tokio::test]
    async fn test_collect_retry_exhausted_returns_to_menu() {
        let mut action = collect_action(Some(4), Some(4), 30);
        if let EntryAction::CollectExtension {
            invalid_prompt,
            max_attempts,
            ..
        } = &mut action
        {
            *invalid_prompt = Some("sounds/invalid_extension.wav".to_string());
            *max_attempts = Some(2);
        }
        let ivr = direct_dial_ivr(Some(action));
        let mut stack = start_to_greeting(ivr).await;

        stack.dtmf("1");
        stack
            .assert_cmd(2000, "StopGreeting", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "PlayCollectPrompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;

        stack.dtmf("0");
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Attempt 1 invalid prompt.
        let cmd = stack.next_cmd(1500).await.expect("invalid prompt 1");
        let track_id = match &cmd {
            CallCommand::Play { options, .. } => options
                .as_ref()
                .and_then(|o| o.track_id.clone())
                .expect("track id"),
            other => panic!("expected invalid prompt Play, got {other:?}"),
        };
        stack.audio_complete(track_id);

        // Attempt 2 collects prompt → one digit then timeout → still
        // incomplete, retries exhausted → back to the menu greeting.
        stack
            .assert_cmd(2000, "PlayCollectPromptAttempt2", |c| {
                matches!(c, CallCommand::Play { source: MediaSource::File { path }, .. } if path.contains("enter_extension.wav"))
            })
            .await;
        stack.dtmf("1");

        expect_greeting_replay(&mut stack).await;
        assert_no_transfer(&mut stack);
        stack.cancel();
        let _ = stack.join().await;
    }
}
