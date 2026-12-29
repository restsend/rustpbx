use rustpbx::rwi::*;

use parking_lot::RwLock;
use rustpbx::call::DialDirection;
use rustpbx::call::domain::{CallCommand, LegId};
use rustpbx::call::runtime::ConferenceManager;
use rustpbx::proxy::active_call_registry::ActiveProxyCallRegistry;
use rustpbx::rwi::gateway::RwiGateway;
use rustpbx::rwi::session::RwiCommandPayload;
use std::sync::Arc;

// caller_id normalization — the From-URI validity contract for originate.
// A malformed From (e.g. a bare number -> user-less URI after a trunk host
// rewrite) is rejected by carriers with "400 Invalid From".
#[test]
fn normalize_originate_caller_id_shapes() {
    use RwiCommandProcessor as P;
    let realm = "pbx.example.com";
    // Bare E.164 number: the common case — becomes sip:<num>@realm.
    assert_eq!(
        P::normalize_originate_caller_id(Some("+12025550123"), realm),
        "sip:+12025550123@pbx.example.com"
    );
    // Number without '+'.
    assert_eq!(
        P::normalize_originate_caller_id(Some("12025550123"), realm),
        "sip:12025550123@pbx.example.com"
    );
    // Full SIP URI with a user is preserved verbatim.
    assert_eq!(
        P::normalize_originate_caller_id(Some("sip:+18005550100@carrier.invalid"), realm),
        "sip:+18005550100@carrier.invalid"
    );
    // sips: URI with a user is preserved verbatim.
    assert_eq!(
        P::normalize_originate_caller_id(Some("sips:alice@secure.invalid"), realm),
        "sips:alice@secure.invalid"
    );
    // scheme present but NO user -> re-wrapped so From carries a user.
    assert_eq!(
        P::normalize_originate_caller_id(Some("sip:+12025550123"), realm),
        "sip:+12025550123@pbx.example.com"
    );
    // Bare user@host (no scheme) must NOT double-affix into
    // sip:user@host@realm — take the user token only.
    assert_eq!(
        P::normalize_originate_caller_id(Some("device@example.com"), realm),
        "sip:device@pbx.example.com"
    );
    // Params on a bare token don't leak into the URI host.
    assert_eq!(
        P::normalize_originate_caller_id(Some("+12025550123;user=phone"), realm),
        "sip:+12025550123@pbx.example.com"
    );
    // None / blank -> the unchanged rwi fallback.
    assert_eq!(
        P::normalize_originate_caller_id(None, realm),
        "sip:rwi@pbx.example.com"
    );
    assert_eq!(
        P::normalize_originate_caller_id(Some("  "), realm),
        "sip:rwi@pbx.example.com"
    );
    // Degenerate inputs that would extract an EMPTY user must fall back to
    // the safe default, never `sip:@realm`.
    for degenerate in ["sip:", "sips:", "@example.com", ";user=phone", "?x=1"] {
        assert_eq!(
            P::normalize_originate_caller_id(Some(degenerate), realm),
            "sip:rwi@pbx.example.com",
            "degenerate caller_id {degenerate:?} must fall back, not sip:@realm"
        );
    }
    // Every result must parse as a URI whose From would carry a user.
    for input in ["+12025550123", "sip:+12025550123", "device@example.com"] {
        let out = P::normalize_originate_caller_id(Some(input), realm);
        let uri = rsipstack::sip::Uri::try_from(out.as_str())
            .unwrap_or_else(|_| panic!("normalized caller_id must parse: {out}"));
        assert!(
            uri.auth.as_ref().is_some_and(|a| !a.user.is_empty()),
            "normalized From URI must carry a user; input={input} out={out}"
        );
    }
}

fn create_test_processor() -> (Arc<RwiCommandProcessor>, Arc<ConferenceManager>) {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(registry, gateway, cm.clone()));
    (processor, cm)
}

fn create_test_processor_with_gateway() -> (
    Arc<RwiCommandProcessor>,
    Arc<RwLock<RwiGateway>>,
    Arc<ConferenceManager>,
) {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry,
        gateway.clone(),
        cm.clone(),
    ));
    (processor, gateway, cm)
}

fn create_test_processor_with_registry(
    registry: Arc<ActiveProxyCallRegistry>,
) -> (Arc<RwiCommandProcessor>, Arc<ConferenceManager>) {
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(registry, gateway, cm.clone()));
    (processor, cm)
}

fn create_test_call(
    registry: &Arc<ActiveProxyCallRegistry>,
    session_id: &str,
    caller: &str,
    callee: &str,
    direction: DialDirection,
) -> rustpbx::proxy::proxy_call::sip_session::SipSessionHandle {
    create_test_call_with_conference_manager(registry, session_id, caller, callee, direction, None)
}

fn create_test_call_with_conference_manager(
    registry: &Arc<ActiveProxyCallRegistry>,
    session_id: &str,
    caller: &str,
    callee: &str,
    direction: DialDirection,
    _conference_manager: Option<Arc<ConferenceManager>>,
) -> rustpbx::proxy::proxy_call::sip_session::SipSessionHandle {
    use rustpbx::call::runtime::SessionId;
    use rustpbx::proxy::proxy_call::sip_session::SipSession;

    let id = SessionId::from(session_id);
    let (handle, mut cmd_rx) = SipSession::with_handle(id);

    // Drain commands, replying to request/reply commands so callers (e.g.
    // record_start's QueryRecorderStatus probe) don't block on a oneshot
    // that is never answered. Recorder status is reported inactive/active
    // based on a per-call flag flipped by Start/StopRecording so the RWI
    // record command flow works end-to-end in tests.
    let mut recording_active = false;
    let mut recording_paused = false;
    rustpbx::utils::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            use rustpbx::call::domain::CallCommand;
            match cmd {
                CallCommand::QueryRecorderStatus { reply } => {
                    let _ = reply.send(Ok(rustpbx::media::media_recorder::RecorderStatus {
                        active: recording_active,
                        paused: recording_paused,
                        file_path: None,
                    }));
                }
                // Barge/whisper/takeover carry an execution receipt; a live
                // session replies after applying the mode change. The mock
                // replies success immediately so the RWI flow completes in
                // tests.
                CallCommand::SupervisorBarge { reply, .. }
                | CallCommand::SupervisorWhisper { reply, .. }
                | CallCommand::SupervisorTakeover { reply, .. } => {
                    let _ = reply
                        .send(rustpbx::call::runtime::CommandResult::success());
                }
                CallCommand::StartRecording { .. } => {
                    recording_active = true;
                    recording_paused = false;
                }
                CallCommand::PauseRecording => {
                    recording_paused = true;
                }
                CallCommand::ResumeRecording => {
                    recording_paused = false;
                }
                CallCommand::StopRecording => {
                    recording_active = false;
                    recording_paused = false;
                }
                _ => {}
            }
        }
    });

    let entry = rustpbx::proxy::active_call_registry::ActiveProxyCallEntry {
        session_id: session_id.to_string(),
        caller: Some(caller.to_string()),
        callee: Some(callee.to_string()),
        direction: if matches!(direction, DialDirection::Inbound) {
            "inbound".to_string()
        } else {
            "outbound".to_string()
        },
        started_at: chrono::Utc::now(),
        answered_at: None,
        status: rustpbx::proxy::active_call_registry::ActiveProxyCallStatus::Ringing,
    };

    registry.upsert(entry, handle.clone());
    handle
}

fn create_test_call_with_rx(
    registry: &Arc<ActiveProxyCallRegistry>,
    session_id: &str,
    caller: &str,
    callee: &str,
    direction: DialDirection,
) -> (
    rustpbx::proxy::proxy_call::sip_session::SipSessionHandle,
    rustpbx::call::domain::CallCommandRx,
) {
    create_test_call_inner(registry, session_id, caller, callee, direction, false)
}

/// Like [`create_test_call_with_rx`] but the spawned drain task answers
/// `QueryRecorderStatus` request/reply commands (mirroring a live session)
/// and tracks recorder active state from Start/StopRecording commands.
/// Callers that need to inspect the raw command stream still get the
/// receiver — the drain task only observes request/reply commands it must
/// answer, forwarding everything else.
fn create_test_call_with_rx_responder(
    registry: &Arc<ActiveProxyCallRegistry>,
    session_id: &str,
    caller: &str,
    callee: &str,
    direction: DialDirection,
) -> (
    rustpbx::proxy::proxy_call::sip_session::SipSessionHandle,
    rustpbx::call::domain::CallCommandRx,
) {
    create_test_call_inner(registry, session_id, caller, callee, direction, true)
}

fn create_test_call_inner(
    registry: &Arc<ActiveProxyCallRegistry>,
    session_id: &str,
    caller: &str,
    callee: &str,
    direction: DialDirection,
    responder: bool,
) -> (
    rustpbx::proxy::proxy_call::sip_session::SipSessionHandle,
    rustpbx::call::domain::CallCommandRx,
) {
    use rustpbx::call::runtime::SessionId;
    use rustpbx::proxy::proxy_call::sip_session::SipSession;

    let id = SessionId::from(session_id);
    let (handle, cmd_rx) = SipSession::with_handle(id);

    let entry = rustpbx::proxy::active_call_registry::ActiveProxyCallEntry {
        session_id: session_id.to_string(),
        caller: Some(caller.to_string()),
        callee: Some(callee.to_string()),
        direction: if matches!(direction, DialDirection::Inbound) {
            "inbound".to_string()
        } else {
            "outbound".to_string()
        },
        started_at: chrono::Utc::now(),
        answered_at: None,
        status: rustpbx::proxy::active_call_registry::ActiveProxyCallStatus::Ringing,
    };

    registry.upsert(entry, handle.clone());

    if responder {
        // A live session answers QueryRecorderStatus synchronously. Tests
        // that drive the RWI record flow need that reply or the processor
        // blocks on the oneshot until timeout. The responder also tracks
        // Start/StopRecording so a subsequent query reflects the state the
        // RWI flow expects (inactive → active after start, etc.).
        let (fwd_tx, fwd_rx) = tokio::sync::mpsc::channel(16);
        let mut cmd_rx = cmd_rx;
        rustpbx::utils::spawn(async move {
            use rustpbx::call::domain::CallCommand;
            let mut recording_active = false;
            let mut recording_paused = false;
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    CallCommand::QueryRecorderStatus { reply } => {
                        let _ = reply.send(Ok(rustpbx::media::media_recorder::RecorderStatus {
                            active: recording_active,
                            paused: recording_paused,
                            file_path: None,
                        }));
                    }
                    CallCommand::StartRecording { .. } => {
                        recording_active = true;
                        recording_paused = false;
                        let _ = fwd_tx.send(cmd).await;
                    }
                    CallCommand::PauseRecording => {
                        recording_paused = true;
                        let _ = fwd_tx.send(cmd).await;
                    }
                    CallCommand::ResumeRecording => {
                        recording_paused = false;
                        let _ = fwd_tx.send(cmd).await;
                    }
                    CallCommand::StopRecording => {
                        recording_active = false;
                        recording_paused = false;
                        let _ = fwd_tx.send(cmd).await;
                    }
                    other => {
                        let _ = fwd_tx.send(other).await;
                    }
                }
            }
        });
        return (handle, fwd_rx);
    }

    (handle, cmd_rx)
}

#[tokio::test]
async fn test_list_calls_empty() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::ListCalls)
        .await;
    assert!(result.is_ok());
    if let Ok(CommandResult::ListCalls(calls)) = result {
        assert!(calls.is_empty());
    }
}

#[tokio::test]
async fn test_answer_call_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::Answer {
            call_id: "nonexistent".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_ring_call_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::Ring {
            call_id: "nonexistent".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_reject_call_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::Reject {
            call_id: "nonexistent".into(),
            reason: None,
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_attach_call_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::AttachCall {
            call_id: "nonexistent".into(),
            mode: rustpbx::rwi::session::OwnershipMode::Control,
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_detach_call_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::DetachCall {
            call_id: "nonexistent".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_detach_call_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle = create_test_call(
        &registry,
        "call-to-detach",
        "caller1",
        "callee1",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry.clone());

    let result = processor
        .process_command(RwiCommandPayload::DetachCall {
            call_id: "call-to-detach".into(),
        })
        .await;

    assert!(result.is_ok());
    assert!(matches!(result.unwrap(), CommandResult::Success));

    assert!(registry.get_handle("call-to-detach").is_some());
}

#[tokio::test]
async fn test_hangup_call_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::Hangup {
            call_id: "nonexistent".into(),
            reason: Some("normal".into()),
            code: Some(16),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_transfer_call_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::Transfer {
            call_id: "nonexistent".into(),
            target: "sip:target@local".into(),
        })
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn test_bridge_not_found_leg_a() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::Bridge {
            call_id: String::new(),
            leg_a: "missing-a".into(),
            leg_b: "missing-b".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_bridge_not_found_leg_b() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (processor, _cm) = create_test_processor_with_registry(registry.clone());
    create_test_call(&registry, "leg-a", "1001", "2001", DialDirection::Outbound);

    let result = processor
        .process_command(RwiCommandPayload::Bridge {
            call_id: String::new(),
            leg_a: "leg-a".into(),
            leg_b: "leg-b-missing".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_bridge_both_legs_exist_sends_bridgeto() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (processor, _cm) = create_test_processor_with_registry(registry.clone());
    let _ha = create_test_call(&registry, "leg-a", "1001", "2001", DialDirection::Outbound);
    let _hb = create_test_call(&registry, "leg-b", "1001", "2002", DialDirection::Outbound);

    let result = processor
        .process_command(RwiCommandPayload::Bridge {
            call_id: String::new(),
            leg_a: "leg-a".into(),
            leg_b: "leg-b".into(),
        })
        .await;

    match &result {
        Ok(_) => {}
        Err(CommandError::CommandFailed(_)) => {}
        Err(e) => panic!("Unexpected error: {}", e),
    }
}

#[tokio::test]
async fn test_unbridge_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::Unbridge {
            call_id: "nope".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_subscribe_success() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::Subscribe {
            contexts: vec!["ctx1".into()],
            events: None,
        })
        .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_unsubscribe_success() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::Unsubscribe {
            contexts: vec!["ctx1".into()],
        })
        .await;
    assert!(result.is_ok());
}

// ── call.set_var / call.get_var tests ─────────────────────────────────

#[tokio::test]
async fn test_set_var_returns_success() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::SetVar {
            call_id: "call-1".into(),
            key: "greeting".into(),
            value: "hello".into(),
        })
        .await;
    assert!(matches!(result, Ok(CommandResult::Success)));
}

#[tokio::test]
async fn test_get_var_returns_value_after_set() {
    let (processor, _cm) = create_test_processor();

    processor
        .process_command(RwiCommandPayload::SetVar {
            call_id: "call-1".into(),
            key: "lang".into(),
            value: "en".into(),
        })
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::GetVar {
            call_id: "call-1".into(),
            key: "lang".into(),
        })
        .await
        .unwrap();

    assert!(
        matches!(&result, CommandResult::CallVar { key, value } if key == "lang" && value.as_deref() == Some("en")),
        "expected CallVar with value 'en', got: {result:?}"
    );
}

#[tokio::test]
async fn test_get_var_returns_none_for_missing_key() {
    let (processor, _cm) = create_test_processor();

    let result = processor
        .process_command(RwiCommandPayload::GetVar {
            call_id: "call-1".into(),
            key: "nonexistent".into(),
        })
        .await
        .unwrap();

    assert!(
        matches!(&result, CommandResult::CallVar { key, value } if key == "nonexistent" && value.is_none()),
        "expected CallVar with None value, got: {result:?}"
    );
}

#[tokio::test]
async fn test_set_var_overwrites_existing() {
    let (processor, _cm) = create_test_processor();

    processor
        .process_command(RwiCommandPayload::SetVar {
            call_id: "call-1".into(),
            key: "x".into(),
            value: "first".into(),
        })
        .await
        .unwrap();

    processor
        .process_command(RwiCommandPayload::SetVar {
            call_id: "call-1".into(),
            key: "x".into(),
            value: "second".into(),
        })
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::GetVar {
            call_id: "call-1".into(),
            key: "x".into(),
        })
        .await
        .unwrap();

    assert!(
        matches!(&result, CommandResult::CallVar { key, value } if key == "x" && value.as_deref() == Some("second")),
        "expected overwritten value 'second', got: {result:?}"
    );
}

#[tokio::test]
async fn test_vars_are_isolated_per_call() {
    let (processor, _cm) = create_test_processor();

    processor
        .process_command(RwiCommandPayload::SetVar {
            call_id: "call-a".into(),
            key: "k".into(),
            value: "va".into(),
        })
        .await
        .unwrap();
    processor
        .process_command(RwiCommandPayload::SetVar {
            call_id: "call-b".into(),
            key: "k".into(),
            value: "vb".into(),
        })
        .await
        .unwrap();

    let ra = processor
        .process_command(RwiCommandPayload::GetVar {
            call_id: "call-a".into(),
            key: "k".into(),
        })
        .await
        .unwrap();
    let rb = processor
        .process_command(RwiCommandPayload::GetVar {
            call_id: "call-b".into(),
            key: "k".into(),
        })
        .await
        .unwrap();

    assert!(matches!(&ra, CommandResult::CallVar { value, .. } if value.as_deref() == Some("va")));
    assert!(matches!(&rb, CommandResult::CallVar { value, .. } if value.as_deref() == Some("vb")));
}

// ── call.set_userdata / call.get_userdata tests ────────────────────────

#[tokio::test]
async fn test_set_userdata_roundtrip() {
    let (processor, gw, _cm) = create_test_processor_with_gateway();

    // The gateway only accepts userdata for a session with live call meta.
    gw.write()
        .meta_store
        .insert("sess-1".into(), Default::default());

    let mut data = serde_json::Map::new();
    data.insert("crm_id".to_string(), serde_json::json!("C-1001"));
    data.insert("nested".to_string(), serde_json::json!({"tier": "gold"}));
    let result = processor
        .process_command(RwiCommandPayload::SetUserData {
            call_id: "sess-1".into(),
            data: data.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(result, CommandResult::Success));

    let result = processor
        .process_command(RwiCommandPayload::GetUserData {
            call_id: "sess-1".into(),
        })
        .await
        .unwrap();
    assert!(
        matches!(&result, CommandResult::UserData { user_data }
            if user_data == &serde_json::Value::Object(data)),
        "expected full user_data roundtrip, got: {result:?}"
    );
}

#[tokio::test]
async fn test_set_userdata_replace_all_semantics() {
    let (processor, gw, _cm) = create_test_processor_with_gateway();
    gw.write()
        .meta_store
        .insert("sess-1".into(), Default::default());

    let mut first = serde_json::Map::new();
    first.insert("a".to_string(), serde_json::json!(1));
    processor
        .process_command(RwiCommandPayload::SetUserData {
            call_id: "sess-1".into(),
            data: first,
        })
        .await
        .unwrap();

    let mut second = serde_json::Map::new();
    second.insert("b".to_string(), serde_json::json!(2));
    processor
        .process_command(RwiCommandPayload::SetUserData {
            call_id: "sess-1".into(),
            data: second,
        })
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::GetUserData {
            call_id: "sess-1".into(),
        })
        .await
        .unwrap();
    assert!(
        matches!(&result, CommandResult::UserData { user_data }
            if user_data == &serde_json::json!({"b": 2})),
        "replace-all must discard previous keys, got: {result:?}"
    );
}

#[tokio::test]
async fn test_set_userdata_unknown_session_rejected() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::SetUserData {
            call_id: "ghost".into(),
            data: serde_json::Map::new(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_get_userdata_defaults_to_empty_object() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::GetUserData {
            call_id: "no-meta-call".into(),
        })
        .await
        .unwrap();
    assert!(
        matches!(&result, CommandResult::UserData { user_data }
            if user_data == &serde_json::json!({})),
        "expected empty object, got: {result:?}"
    );
}

#[tokio::test]
async fn test_media_play_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::MediaPlay(
            rustpbx::rwi::session::MediaPlayRequest {
                call_id: "missing".into(),
                source: rustpbx::rwi::session::MediaSource {
                    source_type: "file".into(),
                    uri: Some("welcome.wav".into()),
                    looped: None,
                },
                interrupt_on_dtmf: false,
                leg_id: None,
                loop_playback: false,
            },
        ))
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_originate_no_server_returns_error() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::Originate(
            rustpbx::rwi::session::OriginateRequest {
                session_id: None,
                call_id: "new-call".into(),
                destination: "sip:test@local".into(),
                caller_id: None,
                timeout_secs: Some(30),
                extra_headers: std::collections::HashMap::new(),
                agent: None,
                trunk: None,
                network_profile_id: None,
                route_originated_calls: None,
                record: None,
            },
        ))
        .await;
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("SIP server not available")
    );
}

#[tokio::test]
async fn test_originate_invalid_destination_returns_error() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::Originate(
            rustpbx::rwi::session::OriginateRequest {
                session_id: None,
                call_id: "new-call-2".into(),
                destination: "not-a-sip-uri".into(),
                caller_id: None,
                timeout_secs: None,
                extra_headers: std::collections::HashMap::new(),
                agent: None,
                trunk: None,
                network_profile_id: None,
                route_originated_calls: None,
                record: None,
            },
        ))
        .await;
    assert!(result.is_err());

    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("SIP server not available")
    );
}

#[tokio::test]
async fn test_originate_routes_when_enabled_and_reject_aborts() {
    use crate::common::e2e_test_server::E2eTestServer;
    use rustpbx::config::ProxyConfig;
    use rustpbx::proxy::routing::{MatchConditions, RejectConfig, RouteAction, RouteRule};

    let mut config = ProxyConfig::default();
    config.route_originated_calls = false;
    config.routes = Some(vec![RouteRule {
        direction: Default::default(),
        name: "reject-9".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            request_uri_user: Some("9.*".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            reject: Some(RejectConfig {
                code: 486,
                reason: Some("blocked".to_string()),
                headers: std::collections::HashMap::new(),
            }),
            ..Default::default()
        },
        ..Default::default()
    }]);

    let server = E2eTestServer::start_with_config(config)
        .await
        .expect("start e2e server");
    let processor = RwiCommandProcessor::new(
        Arc::new(ActiveProxyCallRegistry::new()),
        Arc::new(RwLock::new(RwiGateway::new())),
        Arc::new(ConferenceManager::new()),
    )
    .with_sip_server(server.server_ref.clone());

    let result = processor
        .process_command(RwiCommandPayload::Originate(
            rustpbx::rwi::session::OriginateRequest {
                session_id: None,
                call_id: "route-reject".into(),
                destination: "sip:9001@rustpbx.com".into(),
                caller_id: None,
                timeout_secs: Some(5),
                extra_headers: std::collections::HashMap::new(),
                agent: None,
                trunk: None,
                network_profile_id: None,
                route_originated_calls: Some(true),
                record: None,
            },
        ))
        .await;
    assert!(
        result.is_err(),
        "reject route must abort originate when routing is enabled"
    );
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("route aborted") && msg.contains("486"),
        "unexpected abort error: {}",
        msg
    );
}

#[tokio::test]
async fn test_originate_explicit_trunk_skips_route() {
    use crate::common::e2e_test_server::E2eTestServer;
    use rustpbx::config::ProxyConfig;
    use rustpbx::proxy::routing::TrunkConfig;
    use rustpbx::proxy::routing::{MatchConditions, RejectConfig, RouteAction, RouteRule};

    let mut config = ProxyConfig::default();
    config.route_originated_calls = true;
    config.routes = Some(vec![RouteRule {
        direction: Default::default(),
        name: "reject-9".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            request_uri_user: Some("9.*".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            reject: Some(RejectConfig {
                code: 486,
                reason: Some("blocked".to_string()),
                headers: std::collections::HashMap::new(),
            }),
            ..Default::default()
        },
        ..Default::default()
    }]);
    let mut trunks = std::collections::HashMap::new();
    trunks.insert(
        "gw1".to_string(),
        TrunkConfig {
            dest: "sip:gateway.rustpbx.test:5060".to_string(),
            ..Default::default()
        },
    );
    config.trunks = trunks;

    let server = E2eTestServer::start_with_config(config)
        .await
        .expect("start e2e server");
    let processor = RwiCommandProcessor::new(
        Arc::new(ActiveProxyCallRegistry::new()),
        Arc::new(RwLock::new(RwiGateway::new())),
        Arc::new(ConferenceManager::new()),
    )
    .with_sip_server(server.server_ref.clone());

    let result = processor
        .process_command(RwiCommandPayload::Originate(
            rustpbx::rwi::session::OriginateRequest {
                session_id: None,
                call_id: "trunk-wins".into(),
                destination: "sip:9001@rustpbx.com".into(),
                caller_id: None,
                timeout_secs: Some(2),
                extra_headers: std::collections::HashMap::new(),
                agent: None,
                trunk: Some("gw1".to_string()),
                network_profile_id: None,
                route_originated_calls: Some(true),
                record: None,
            },
        ))
        .await;
    assert!(
        result.is_ok(),
        "explicit trunk must bypass the reject route, got: {:?}",
        result.as_ref().err()
    );
}

/// RWI originate WITHOUT an explicit trunk selects a trunk through the route
/// table: the outbound INVITE must carry that trunk's `session_id_header`
/// with the logical-call root (the reported G-system X-GSession-ID gap).
#[tokio::test]
async fn test_originate_route_table_stamps_trunk_correlation_header() {
    use crate::common::e2e_test_server::E2eTestServer;
    use rustpbx::config::ProxyConfig;
    use rustpbx::proxy::routing::{
        DestConfig, MatchConditions, RouteAction, RouteRule, TrunkConfig,
    };

    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let trunk_dest = format!("sip:{}", socket.local_addr().unwrap());
    let mut config = ProxyConfig::default();
    config.route_originated_calls = true;
    config.routes = Some(vec![RouteRule {
        direction: Default::default(),
        name: "outbound-g".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            request_uri_user: Some("9.*".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            dest: Some(DestConfig::Single("g-system".to_string())),
            select: "rr".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }]);
    config.trunks = std::collections::HashMap::from([(
        "g-system".to_string(),
        TrunkConfig {
            dest: trunk_dest,
            session_id_header: Some("X-GSession-ID".to_string()),
            ..Default::default()
        },
    )]);

    let server = E2eTestServer::start_with_config(config)
        .await
        .expect("start e2e server");
    let processor = RwiCommandProcessor::new(
        Arc::new(ActiveProxyCallRegistry::new()),
        Arc::new(RwLock::new(RwiGateway::new())),
        Arc::new(ConferenceManager::new()),
    )
    .with_sip_server(server.server_ref.clone());

    const ROOT: &str = "708fed201de7cbb";
    let result = processor
        .process_command(RwiCommandPayload::Originate(
            rustpbx::rwi::session::OriginateRequest {
                session_id: Some(ROOT.to_string()),
                call_id: "route-g-header".into(),
                destination: "sip:9001@rustpbx.com".into(),
                caller_id: None,
                timeout_secs: Some(2),
                extra_headers: std::collections::HashMap::new(),
                agent: None,
                trunk: None,
                network_profile_id: None,
                route_originated_calls: Some(true),
                record: None,
            },
        ))
        .await;
    assert!(result.is_ok(), "route-table originate failed: {result:?}");

    let mut buffer = [0u8; 8192];
    let (size, _) = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        socket.recv_from(&mut buffer),
    )
    .await
    .expect("routed originate INVITE must reach the trunk")
    .expect("UDP receive");
    let invite = String::from_utf8_lossy(&buffer[..size]).to_ascii_lowercase();
    assert!(
        invite.contains(&format!("\r\nx-gsession-id: {ROOT}")),
        "route-table originate must stamp the selected trunk's header: {invite}"
    );
}

#[tokio::test]
async fn test_originate_network_profile_id_overrides_default_profile() {
    use crate::common::e2e_test_server::E2eTestServer;
    use rustpbx::config::{NetworkProfile, ProxyConfig};

    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let destination = format!("sip:callee@{}", socket.local_addr().unwrap());

    let server = E2eTestServer::start_with_config(ProxyConfig::default())
        .await
        .expect("start e2e server");
    let lan_profile = NetworkProfile {
        id: "lan".to_string(),
        label: None,
        description: None,
        external_ip: Some("10.11.0.10".to_string()),
        auto_external_ip: None,
        sip_external_ip: Some("10.11.0.10".to_string()),
        auto_sip_external_ip: None,
        local_networks: Vec::new(),
        contact_lan_use_bind: false,
        sip_contact_always_bind: false,
        bind_ip: Some("127.0.0.1".to_string()),
        rtp_start_port: Some(41100),
        rtp_end_port: Some(41110),
    };
    let wan_profile = NetworkProfile {
        id: "wan".to_string(),
        label: None,
        description: None,
        external_ip: Some("198.51.100.10".to_string()),
        auto_external_ip: None,
        sip_external_ip: Some("198.51.100.10".to_string()),
        auto_sip_external_ip: None,
        local_networks: Vec::new(),
        contact_lan_use_bind: false,
        sip_contact_always_bind: false,
        bind_ip: Some("127.0.0.1".to_string()),
        rtp_start_port: Some(41200),
        rtp_end_port: Some(41210),
    };
    server
        .server_ref
        .network_profiles
        .store(Arc::new(vec![lan_profile.clone(), wan_profile]));
    server
        .server_ref
        .default_network_profile
        .store(Arc::new(lan_profile));

    let processor = RwiCommandProcessor::new(
        Arc::new(ActiveProxyCallRegistry::new()),
        Arc::new(RwLock::new(RwiGateway::new())),
        Arc::new(ConferenceManager::new()),
    )
    .with_sip_server(server.server_ref.clone());

    let result = processor
        .process_command(RwiCommandPayload::Originate(
            rustpbx::rwi::session::OriginateRequest {
                session_id: None,
                call_id: "originate-wan-profile".into(),
                destination,
                caller_id: None,
                timeout_secs: Some(2),
                extra_headers: std::collections::HashMap::new(),
                agent: None,
                trunk: None,
                network_profile_id: Some("wan".into()),
                route_originated_calls: None,
                record: None,
            },
        ))
        .await;
    assert!(result.is_ok(), "originate with wan profile failed: {result:?}");

    let mut buffer = [0u8; 8192];
    let (size, _) = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        socket.recv_from(&mut buffer),
    )
    .await
    .expect("originate INVITE must reach destination")
    .expect("UDP receive");
    let invite = String::from_utf8_lossy(&buffer[..size]);
    assert!(
        invite.contains("Contact: <sip:") && invite.contains("198.51.100.10"),
        "Contact must advertise wan sip_external_ip, got:\n{invite}"
    );
    assert!(
        invite.contains("IN IP4 198.51.100.10"),
        "SDP must advertise wan external_ip, got:\n{invite}"
    );
    let audio_port: u16 = invite
        .lines()
        .find_map(|line| {
            line.strip_prefix("m=audio ")
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|p| p.parse().ok())
        })
        .expect("INVITE SDP must have m=audio port");
    assert!(
        (41200..=41210).contains(&audio_port),
        "RTP port {audio_port} must come from wan profile range 41200..=41210:\n{invite}"
    );
    assert!(
        !invite.contains("10.11.0.10"),
        "default lan profile IP must not leak into wan-overridden INVITE:\n{invite}"
    );
}

#[tokio::test]
async fn test_originate_unknown_network_profile_id_returns_error() {
    use crate::common::e2e_test_server::E2eTestServer;
    use rustpbx::config::ProxyConfig;

    let server = E2eTestServer::start_with_config(ProxyConfig::default())
        .await
        .expect("start e2e server");
    let processor = RwiCommandProcessor::new(
        Arc::new(ActiveProxyCallRegistry::new()),
        Arc::new(RwLock::new(RwiGateway::new())),
        Arc::new(ConferenceManager::new()),
    )
    .with_sip_server(server.server_ref.clone());

    let result = processor
        .process_command(RwiCommandPayload::Originate(
            rustpbx::rwi::session::OriginateRequest {
                session_id: None,
                call_id: "originate-bad-profile".into(),
                destination: "sip:callee@127.0.0.1:5099".into(),
                caller_id: None,
                timeout_secs: Some(2),
                extra_headers: std::collections::HashMap::new(),
                agent: None,
                trunk: None,
                network_profile_id: Some("does-not-exist".into()),
                route_originated_calls: None,
                record: None,
            },
        ))
        .await;
    let err = result.expect_err("unknown network_profile_id must fail synchronously");
    assert!(
        err.to_string().contains("unknown network_profile_id"),
        "unexpected error: {err}"
    );
}

/// Agent click-to-call (CTI originate): the RWI originate path must emit the
/// full unified `call_*` webhook chain — `call_ringing` when the dialed
/// customer leg rings (180), `call_answered` when it connects — enriched with
/// the originating agent's `agent_id` (resolved via `resolved_agent_id` and
/// published by the CC session hook), plus `call_hangup` on teardown.
///
/// Before the unification these were separate `cc_ringing`/`cc_answered`/
/// `cc_hangup` events emitted by the CC addon; the originate setup loop
/// dialing its first leg outside the session-hook lifecycle used to skip the
/// ringing/answered events entirely.
#[cfg(feature = "addon-cc")]
#[tokio::test]
async fn test_originate_agent_click_to_call_emits_agent_attributed_call_events() {
    use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
    use crate::common::rtp_utils::RtpReceiver;
    use crate::common::test_ua::TestUaEvent;
    use rustpbx::addons::cc::acd::{AcdConfig, AcdEngine};
    use rustpbx::addons::cc::agent::{AgentRegistry as CcAgentRegistry, AgentStatus};
    use rustpbx::addons::cc::agent_registry_adapter::CcAgentRegistryAdapter;
    use rustpbx::config::ProxyConfig;

    // ── CC wiring: agent registry + session hook ──────────────────────────
    let cc_registry = Arc::new(CcAgentRegistry::new());
    cc_registry
        .register("1001".to_string(), vec![], 1)
        .await
        .expect("register agent");
    cc_registry
        .update_status("1001", AgentStatus::Idle)
        .await
        .expect("agent idle");

    let hook = Arc::new(
        rustpbx::addons::cc::cc_call_session_hook::CcCallSessionHook::new(
            cc_registry.clone(),
            Arc::new(rustpbx::addons::cc::metrics::MetricsCollector::new()),
        ),
    );
    let adapter = Arc::new(CcAgentRegistryAdapter::new(
        cc_registry.clone(),
        Arc::new(AcdEngine::new(AcdConfig::default())),
        "127.0.0.1",
    ));

    // Shared gateway: the server AND the originate processor must use the SAME
    // gateway so the session-published agent meta enriches the core events.
    let gateway: Arc<RwLock<RwiGateway>> = Arc::new(RwLock::new(RwiGateway::new()));
    let mut tap = gateway.read().subscribe_events();

    let inject = E2eTestServerInject {
            realtime_presets: None,
            queue_enricher: None,
        session_hook: Some(hook),
        agent_registry: Some(adapter),
        rwi_gateway: Some(gateway.clone()),
        ..Default::default()
    };
    let server = E2eTestServer::start_with_inject(ProxyConfig::default(), inject)
        .await
        .expect("start e2e server");

    // ── Originate: agent 1001 → customer "bob" ─────────────────────────────
    let bob = server.create_ua("bob").await.expect("create bob UA");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let processor = RwiCommandProcessor::new(
        Arc::new(ActiveProxyCallRegistry::new()),
        gateway.clone(),
        Arc::new(ConferenceManager::new()),
    )
    .with_sip_server(server.server_ref.clone());

    let call_id = "cti-originate-e2e-1".to_string();
    // Direct-to-callee dial: point at bob's UA socket (the originate loop's
    // raw client dialog does not consult the proxy locator).
    let destination = format!("sip:bob@127.0.0.1:{}", bob.local_port());
    processor
        .process_command(RwiCommandPayload::Originate(
            rustpbx::rwi::session::OriginateRequest {
                session_id: None,
                call_id: call_id.clone(),
                destination,
                caller_id: Some("sip:1001@127.0.0.1".into()),
                timeout_secs: Some(15),
                extra_headers: std::collections::HashMap::new(),
                agent: None,
                trunk: None,
                network_profile_id: None,
                route_originated_calls: None,
                record: None,
            },
        ))
        .await
        .expect("originate accepted");

    // ── Customer leg: ring (180) then answer (200 OK) ──────────────────────
    let bob_rx = RtpReceiver::bind(0).await.expect("bind bob rtp");
    let bob_sdp = crate::common::test_helpers::pcmu_sdp("127.0.0.1", bob_rx.port().unwrap());

    let mut bob_dialog = None;
    for _ in 0..100 {
        let events = bob.process_dialog_events().await.expect("bob events");
        for event in events {
            if let TestUaEvent::IncomingCall(id, _offer) = event {
                // 180 Ringing first — this must produce call_ringing.
                bob.ring_call(&id).await.expect("bob rings 180");
                bob_dialog = Some(id.clone());
                break;
            }
        }
        if bob_dialog.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let bob_id = bob_dialog.expect("bob never received the originate INVITE");

    // call_ringing must arrive after the 180 — now the DUAL contract like
    // every other flow: the leg-level event first (leg_id "caller", the
    // outgoing INVITE leg = the customer), then the session-level event.
    // Both enriched with agent_id = 1001 via call-meta.
    let ringing = wait_for_tap_event(&mut tap, "call_ringing", std::time::Duration::from_secs(5))
        .await
        .expect("call_ringing expected after 180 Ringing");
    assert_eq!(ringing.call_id, call_id);
    assert_eq!(
        ringing.event.payload["leg_id"].as_str(),
        Some("caller"),
        "the customer leg's ringing must carry its leg_id, got: {:?}",
        ringing.event.payload
    );
    assert_eq!(
        ringing.event.payload["leg_role"].as_str(),
        Some("caller"),
        "the outgoing leg rings as the caller, got: {:?}",
        ringing.event.payload
    );
    assert_eq!(
        ringing.event.payload["agent_id"].as_str(),
        Some("1001"),
        "call_ringing must carry the originating agent's id"
    );
    assert_eq!(
        ringing.event.payload["early_media"].as_bool(),
        Some(false),
        "plain 180 must carry early_media=false"
    );
    let session_ringing =
        wait_for_tap_event(&mut tap, "call_ringing", std::time::Duration::from_secs(5))
            .await
            .expect("session-level call_ringing expected after the leg event");
    assert!(
        session_ringing.event.payload["leg_id"].is_null()
            && session_ringing.event.payload["leg_role"].is_null(),
        "session-level ringing must carry no leg fields, got: {:?}",
        session_ringing.event.payload
    );
    assert_eq!(
        session_ringing.event.payload["agent_id"].as_str(),
        Some("1001"),
        "session-level call_ringing must carry the originating agent's id"
    );
    {
        let agent = cc_registry.get_agent("1001").await.expect("agent");
        assert!(
            matches!(agent.status, AgentStatus::Ringing { .. }),
            "agent must be Ringing after customer 180, got {}",
            agent.status
        );
    }

    bob.answer_call(&bob_id, Some(bob_sdp))
        .await
        .expect("bob answers");

    // call_answered is per leg now. In the UAC originate the OUTGOING
    // INVITE leg IS the session's "caller" leg — its answer IS the customer
    // answer. So exactly two answered events: the leg-level one (leg_id
    // "caller") + the session-scoped duplicate (deprecated, no leg_id).
    let answered = wait_for_tap_event(&mut tap, "call_answered", std::time::Duration::from_secs(5))
        .await
        .expect("call_answered expected after 200 OK");
    assert_eq!(answered.call_id, call_id);
    assert_eq!(
        answered.event.payload["leg_id"].as_str(),
        Some("caller"),
        "the outgoing leg's answer must carry its leg_id, got: {:?}",
        answered.event.payload
    );
    assert_eq!(
        answered.event.payload["leg_role"].as_str(),
        Some("caller"),
        "the outgoing leg answers as the caller, got: {:?}",
        answered.event.payload
    );

    // The session-scoped duplicate (deprecated) follows from originate
    // completion, without leg fields.
    let session_answered =
        wait_for_tap_event(&mut tap, "call_answered", std::time::Duration::from_secs(5))
            .await
            .expect("session-scoped call_answered expected after the leg event");
    assert!(
        session_answered.event.payload["leg_id"].is_null(),
        "session-scoped duplicate must carry no leg_id, got: {:?}",
        session_answered.event.payload
    );
    {
        let agent = cc_registry.get_agent("1001").await.expect("agent");
        assert!(
            matches!(agent.status, AgentStatus::Busy { .. }),
            "agent must be Busy after customer answers, got {}",
            agent.status
        );
    }

    // ── Teardown: customer hangs up → call_hangup ─────────────────────────
    bob.hangup(&bob_id).await.expect("bob hangs up");
    let hangup = wait_for_tap_event(&mut tap, "call_hangup", std::time::Duration::from_secs(10))
        .await
        .expect("call_hangup expected after hangup");
    assert_eq!(
        hangup.event.payload["agent_id"].as_str(),
        Some("1001"),
        "call_hangup must carry the agent's id"
    );
    let record = server
        .cdr_capture
        .wait_for_record(&call_id, std::time::Duration::from_secs(5))
        .await
        .expect("answered originate must emit its CDR");
    assert_eq!(record.status_code, 200);
    assert_eq!(record.details.status, "answered");
    assert_eq!(hangup.event.payload["hangup_by"], "callee");
    assert_eq!(
        record.hangup_reason,
        Some(rustpbx::callrecord::CallRecordHangupReason::ByCallee),
    );
    assert_eq!(
        record.details.metadata.as_ref().unwrap()["hangup_by"],
        "callee",
    );

    server.stop();
}


/// Originate provisional responses must surface as the CORE `call_ringing`
/// event carrying an `early_media` flag — the separate `call_early_media`
/// event type was folded into `call_ringing`. Emission is per provisional
/// response: a 183 Session Progress (SDP) yields `call_ringing` with
/// `early_media=true`, and a subsequent plain 180 Ringing yields another
/// `call_ringing` with `early_media=false`.
#[tokio::test]
async fn test_originate_provisionals_emit_call_ringing_with_early_media_flag() {
    use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
    use crate::common::rtp_utils::RtpPacket;
    use futures::StreamExt;
    use rustpbx::call::quality::{QualityConfig, QualityStartWhen};
    use crate::common::test_ua::TestUaEvent;
    use rustpbx::config::ProxyConfig;

    let quality_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = ProxyConfig {
        quality: Some(QualityConfig {
            enabled: true,
            url: format!("ws://{}", quality_listener.local_addr().unwrap()),
            start_when: QualityStartWhen::EarlyMedia,
            ..Default::default()
        }),
        ..Default::default()
    };
    let server =
        E2eTestServer::start_with_inject(config, E2eTestServerInject::default())
            .await
            .expect("start e2e server");

    let bob = server.create_ua("bob").await.expect("create bob UA");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Fresh gateway so the test can tap every core event the originate loop
    // emits (the event tap always receives, no ownership claim needed).
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let mut tap = gateway.read().subscribe_events();
    let processor = RwiCommandProcessor::new(
        Arc::new(ActiveProxyCallRegistry::new()),
        gateway,
        Arc::new(ConferenceManager::new()),
    )
    .with_sip_server(server.server_ref.clone());

    let call_id = "originate-early-media-1".to_string();
    let destination = format!("sip:bob@127.0.0.1:{}", bob.local_port());
    processor
        .process_command(RwiCommandPayload::Originate(
            rustpbx::rwi::session::OriginateRequest {
                session_id: None,
                call_id: call_id.clone(),
                destination,
                caller_id: Some("sip:1001@127.0.0.1".into()),
                timeout_secs: Some(15),
                extra_headers: std::collections::HashMap::new(),
                agent: None,
                trunk: None,
                network_profile_id: None,
                route_originated_calls: None,
                record: None,
            },
        ))
        .await
        .expect("originate accepted");

    // Customer leg: 183 Session Progress with SDP (early media) first, then a
    // plain 180 Ringing.
    let bob_rx = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind bob rtp");
    let bob_sdp = crate::common::test_helpers::pcmu_sdp("127.0.0.1", bob_rx.local_addr().unwrap().port());

    let mut bob_dialog = None;
    let mut media_target = None;
    for _ in 0..100 {
        let events = bob.process_dialog_events().await.expect("bob events");
        for event in events {
            if let TestUaEvent::IncomingCall(id, offer) = event {
                media_target = rustpbx::sipflow::extract_rtp_addr(&offer.expect("originate SDP offer"));
                bob.send_ringing(&id, Some(bob_sdp.clone()))
                    .await
                    .expect("bob sends 183 with SDP");
                bob_dialog = Some(id);
                break;
            }
        }
        if bob_dialog.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let bob_id = bob_dialog.expect("bob never received the originate INVITE");
    bob.ring_call(&bob_id).await.expect("bob rings plain 180");

    // Drain the tap: the 183 and the 180 each yield a leg-level + session-level
    // `call_ringing` pair (leg first). The leg-level event follows the
    // ring-state cadence: it fires for the 183 (early_media=true) and again
    // when the plain 180 DOWNGRADES the state (early_media=false). No
    // `call_early_media` event may appear.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut ringing: Vec<(bool, bool)> = Vec::new(); // (has_leg_id, early_media)
    while ringing.len() < 4 {
        let entry = match tokio::time::timeout_at(deadline, tap.recv()).await {
            Ok(Ok(entry)) => entry,
            _ => break,
        };
        assert_ne!(
            entry.event.event_type, "call_early_media",
            "the separate call_early_media event type must be gone"
        );
        if entry.event.event_type == "call_ringing" {
            let flag = entry.event.payload["early_media"].as_bool();
            assert!(
                flag.is_some(),
                "call_ringing must carry a boolean early_media flag: {}",
                entry.event.payload
            );
            let has_leg = entry.event.payload["leg_id"].is_string();
            ringing.push((has_leg, flag.unwrap()));
        }
    }
    assert_eq!(
        ringing,
        vec![(true, true), (false, true), (true, false), (false, false)],
        "expected (leg,session) call_ringing pairs for the 183 (early_media=true) \
         then the 180 (early_media=false)"
    );

    // A real provisional answer must negotiate the session-owned A leg,
    // even before it belongs to a bridge, and deliver decoded RTP to quality.
    let (socket, _) = tokio::time::timeout(std::time::Duration::from_secs(5), quality_listener.accept())
        .await.expect("quality connects during early media").unwrap();
    let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
    let message = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
        .await.unwrap().unwrap().unwrap();
    let start: serde_json::Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
    assert_eq!(start["side"], "caller", "originate's first outbound endpoint is the A leg");
    assert_eq!(start["sample_rate"], 8000);
    let sender = tokio::spawn(async move {
        let target = media_target.expect("PBX RTP address");
        for seq in 0..30u16 {
            let packet = RtpPacket::new(0, seq, u32::from(seq) * 160, 0x12345678, vec![0; 160]).encode();
            bob_rx.send_to(&packet, &target).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(message) = ws.next().await {
            let message = message.unwrap();
            if message.is_binary() {
                let pcm = message.into_data();
                assert_eq!(pcm.len(), 320, "20 ms of 8 kHz mono PCM16");
                // The jitter buffer can emit initial silence before RTP arrives.
                if pcm.chunks_exact(2).any(|sample| i16::from_le_bytes([sample[0], sample[1]]).unsigned_abs() > 1000) {
                    return;
                }
            }
        }
        panic!("quality connection closed before audio");
    }).await.expect("quality receives early RTP as PCM");
    sender.await.unwrap();
    bob.hangup(&bob_id).await.expect("bob hangs up");
    server.stop();
}

#[tokio::test]
async fn test_hangup_existing_call() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (processor, _cm) = create_test_processor_with_registry(registry.clone());
    let _handle = create_test_call(
        &registry,
        "call-001",
        "1001",
        "2000",
        DialDirection::Inbound,
    );

    let result = processor
        .process_command(RwiCommandPayload::Hangup {
            call_id: "call-001".into(),
            reason: Some("normal".into()),
            code: Some(16),
        })
        .await;
    match result {
        Ok(_) => {}
        Err(CommandError::CommandFailed(_)) => {}
        Err(e) => panic!("Unexpected error: {}", e),
    }
}

#[tokio::test]
async fn test_list_calls_with_multiple_calls() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (processor, _cm) = create_test_processor_with_registry(registry.clone());

    create_test_call(&registry, "call-1", "1001", "2000", DialDirection::Inbound);
    create_test_call(&registry, "call-2", "1002", "2001", DialDirection::Outbound);
    create_test_call(&registry, "call-3", "1003", "2002", DialDirection::Inbound);

    let result = processor
        .process_command(RwiCommandPayload::ListCalls)
        .await;
    assert!(result.is_ok());
    if let Ok(CommandResult::ListCalls(calls)) = result {
        assert_eq!(calls.len(), 3);
        let ids: Vec<_> = calls.iter().map(|c| c.session_id.clone()).collect();
        assert!(ids.contains(&"call-1".to_string()));
        assert!(ids.contains(&"call-2".to_string()));
        assert!(ids.contains(&"call-3".to_string()));
    }
}

#[tokio::test]
async fn test_call_direction_filtering() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (processor, _cm) = create_test_processor_with_registry(registry.clone());

    create_test_call(
        &registry,
        "inbound-1",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    create_test_call(
        &registry,
        "outbound-1",
        "2001",
        "1001",
        DialDirection::Outbound,
    );
    create_test_call(
        &registry,
        "inbound-2",
        "1002",
        "2000",
        DialDirection::Inbound,
    );

    let result = processor
        .process_command(RwiCommandPayload::ListCalls)
        .await;
    if let Ok(CommandResult::ListCalls(calls)) = result {
        let inbound: Vec<_> = calls.iter().filter(|c| c.direction == "inbound").collect();
        let outbound: Vec<_> = calls.iter().filter(|c| c.direction == "outbound").collect();
        assert_eq!(inbound.len(), 2);
        assert_eq!(outbound.len(), 1);
    }
}

#[tokio::test]
async fn test_bridge_emits_event_to_gateway() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway.clone(),
        cm.clone(),
    ));

    let _ha = create_test_call(&registry, "leg-a", "1001", "2001", DialDirection::Outbound);
    let _hb = create_test_call(&registry, "leg-b", "1001", "2002", DialDirection::Outbound);

    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    {
        let mut gw = gateway.write();
        let identity = rustpbx::rwi::auth::RwiIdentity {
            token: "t".into(),
            scopes: vec![],
            description: None,
            };
        let session = gw.create_session(identity);
        let sid = session.read().id.clone();
        gw.set_session_event_sender(&sid, event_tx);
        gw.claim_call_ownership(
            &sid,
            "leg-a".into(),
            rustpbx::rwi::session::OwnershipMode::Control,
        )
        .unwrap();
    }

    let result = processor
        .process_command(RwiCommandPayload::Bridge {
            call_id: String::new(),
            leg_a: "leg-a".into(),
            leg_b: "leg-b".into(),
        })
        .await;

    match result {
        Ok(_) | Err(CommandError::CommandFailed(_)) => {
            match tokio::time::timeout(std::time::Duration::from_secs(2), event_rx.recv()).await {
                Ok(Some(ev)) => {
                    let s = serde_json::to_string(&ev).unwrap();
                    assert!(
                        s.contains("\"leg_a\"") && s.contains("\"leg_b\""),
                        "Expected call_bridged event, got: {}",
                        s
                    );
                }
                Ok(None) => panic!("Event channel closed unexpectedly"),
                Err(_) => {
                    panic!("Timeout waiting for CallBridged event - event was not sent to gateway")
                }
            }
        }
        Err(e) => panic!("Unexpected error: {}", e),
    }
}

#[tokio::test]
async fn test_media_stop_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::MediaStop {
            call_id: "ghost".into(),
            leg_id: None,
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_media_stop_existing_call_sends_stop_playback() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (processor, _cm) = create_test_processor_with_registry(registry.clone());
    let (_handle, mut rx) = create_test_call_with_rx(
        &registry,
        "call-stop",
        "1001",
        "2000",
        DialDirection::Inbound,
    );

    let result = processor
        .process_command(RwiCommandPayload::MediaStop {
            call_id: "call-stop".into(),
            leg_id: None,
        })
        .await;

    match result {
        Ok(_) | Err(CommandError::CommandFailed(_)) => {}
        Err(e) => panic!("Unexpected error: {}", e),
    }

    let cmd = rx.try_recv().expect("StopPlayback should be queued");
    assert!(matches!(cmd, CallCommand::StopPlayback { .. }));
}

#[tokio::test]
async fn test_unbridge_existing_call_sends_unbridge() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (processor, _cm) = create_test_processor_with_registry(registry.clone());
    let (_handle, mut rx) = create_test_call_with_rx(
        &registry,
        "call-unb",
        "1001",
        "2000",
        DialDirection::Inbound,
    );

    let result = processor
        .process_command(RwiCommandPayload::Unbridge {
            call_id: "call-unb".into(),
        })
        .await;
    match result {
        Ok(_) | Err(CommandError::CommandFailed(_)) => {}
        Err(e) => panic!("Unexpected error: {}", e),
    }

    let cmd = rx.try_recv().expect("Unbridge should be queued");
    assert!(matches!(cmd, CallCommand::Unbridge { .. }));
}

#[tokio::test]
async fn test_bridge_sends_bridge_to_to_leg_a() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (processor, _cm) = create_test_processor_with_registry(registry.clone());
    let (_ha, mut rx_a) =
        create_test_call_with_rx(&registry, "leg-a2", "1001", "2001", DialDirection::Outbound);
    let _hb = create_test_call(&registry, "leg-b2", "1001", "2002", DialDirection::Outbound);

    let result = processor
        .process_command(RwiCommandPayload::Bridge {
            call_id: String::new(),
            leg_a: "leg-a2".into(),
            leg_b: "leg-b2".into(),
        })
        .await;
    match result {
        Ok(_) | Err(CommandError::CommandFailed(_)) => {}
        Err(e) => panic!("Unexpected error: {}", e),
    }

    let cmd = rx_a.try_recv().expect("Bridge should be queued on leg_a");
    assert!(
        matches!(cmd, CallCommand::Bridge { leg_a: _, ref leg_b, .. } if leg_b.as_str() == "leg-b2"),
        "expected Bridge(leg-b2), got {:?}",
        cmd
    );
}

#[tokio::test]
async fn test_unbridge_emits_call_unbridged_event_to_gateway() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway.clone(),
        cm.clone(),
    ));

    let (_handle, _rx) =
        create_test_call_with_rx(&registry, "call-ev", "1001", "2000", DialDirection::Inbound);

    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    {
        let mut gw = gateway.write();
        let identity = rustpbx::rwi::auth::RwiIdentity {
            token: "t2".into(),
            scopes: vec![],
            description: None,
            };
        let session = gw.create_session(identity);
        let sid = session.read().id.clone();
        gw.set_session_event_sender(&sid, event_tx);
        gw.claim_call_ownership(
            &sid,
            "call-ev".into(),
            rustpbx::rwi::session::OwnershipMode::Control,
        )
        .unwrap();
    }

    let result = processor
        .process_command(RwiCommandPayload::Unbridge {
            call_id: "call-ev".into(),
        })
        .await;
    match result {
        Ok(_) | Err(CommandError::CommandFailed(_)) => {
            match tokio::time::timeout(std::time::Duration::from_secs(2), event_rx.recv()).await {
                Ok(Some(ev)) => {
                    let s = serde_json::to_string(&ev).unwrap();
                    assert!(s.contains("call-ev"), "Event should reference call-ev");
                }
                Ok(None) => panic!("Event channel closed unexpectedly"),
                Err(_) => panic!(
                    "Timeout waiting for CallUnbridged event - event was not sent to gateway"
                ),
            }
        }
        Err(e) => panic!("Unexpected error: {}", e),
    }
}

#[tokio::test]
async fn test_set_ringback_source_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle1 = create_test_call(
        &registry,
        "call-target",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let _handle2 = create_test_call(
        &registry,
        "call-source",
        "1002",
        "2001",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SetRingbackSource {
            target_call_id: "call-target".into(),
            source_call_id: "call-source".into(),
        })
        .await;
    assert!(result.is_ok(), "SetRingbackSource failed: {:?}", result);
}

#[tokio::test]
async fn test_set_ringback_source_target_not_found() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle = create_test_call(
        &registry,
        "call-source",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SetRingbackSource {
            target_call_id: "nonexistent".into(),
            source_call_id: "call-source".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_set_ringback_source_source_not_found() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle = create_test_call(
        &registry,
        "call-target",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SetRingbackSource {
            target_call_id: "call-target".into(),
            source_call_id: "nonexistent".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

/// `CommandDeduplicationCache::record` must opportunistically evict
/// expired entries once the soft cap is exceeded, so dedup correctness is
/// preserved without unbounded growth.
#[tokio::test]
async fn test_command_dedup_cache_evicts_expired_entries_above_soft_cap() {
    let cache = CommandDeduplicationCache::new(60);
    // Use a backdated `received_at` for inserted entries so they are
    // already expired when GC runs. We achieve this by inserting normally
    // then mutating `received_at` through the public API is not possible,
    // so instead we drive eviction through sheer count: cap is 256; we
    // insert 256 fresh entries (which are NOT yet expired) plus one more,
    // then verify the cache size stays bounded by the soft cap.
    for i in 0..COMMAND_DEDUP_SOFT_CAP {
        cache.record(format!("action-{i}"));
    }
    // None are expired yet, so the cache must hold all of them.
    assert_eq!(cache.len(), COMMAND_DEDUP_SOFT_CAP);
    // Recording one more triggers cleanup_expired; since nothing is
    // expired, size grows to SOFT_CAP + 1.
    cache.record("action-trigger".into());
    assert_eq!(cache.len(), COMMAND_DEDUP_SOFT_CAP + 1);

    // Now wait past TTL so subsequent records evict everything old.
    // Use a fresh short-TTL cache to keep the test fast and deterministic.
    let short = CommandDeduplicationCache::new(0);
    // TTL of 0 means any entry is immediately expired; record once to
    // populate, then push past the cap and confirm eviction occurs.
    for i in 0..(COMMAND_DEDUP_SOFT_CAP + 1) {
        short.record(format!("old-{i}"));
    }
    // With TTL=0 every entry is expired by the time we cross the cap,
    // so after the final record the cache must contain only that record.
    let len = short.len();
    assert!(len <= 1, "expected at most 1 entry after GC, got {}", len);
}

#[tokio::test]
async fn test_record_start_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (_handle, mut rx) = create_test_call_with_rx_responder(
        &registry,
        "call-rec",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::RecordStart(
            rustpbx::rwi::session::RecordStartRequest {
                call_id: "call-rec".into(),
                label: None,
                mode: "mixed".into(),
                beep: Some(true),
                max_duration_secs: Some(3600),
                storage: rustpbx::rwi::session::RecordStorage {
                    path: "/recordings/call-rec.wav".into(),
                },

                segment_type: None,
                id: None,
            },
        ))
        .await;
    result.unwrap();

    let cmd = rx.try_recv();
    let action = cmd.expect("StartRecording must be forwarded to the session");
    assert!(matches!(action, CallCommand::StartRecording { .. }));
}

#[tokio::test]
async fn test_record_start_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::RecordStart(
            rustpbx::rwi::session::RecordStartRequest {
                call_id: "nonexistent".into(),
                label: None,
                mode: "mixed".into(),
                beep: Some(true),
                max_duration_secs: Some(3600),
                storage: rustpbx::rwi::session::RecordStorage {
                    path: "/recordings/call.wav".into(),
                },

                segment_type: None,
                id: None,
            },
        ))
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_record_pause_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (_handle, mut rx) = create_test_call_with_rx_responder(
        &registry,
        "call-rec-p",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    processor
        .process_command(RwiCommandPayload::RecordStart(
            rustpbx::rwi::session::RecordStartRequest {
                call_id: "call-rec-p".into(),
                label: None,
                mode: "mixed".into(),
                beep: Some(false),
                max_duration_secs: None,
                storage: rustpbx::rwi::session::RecordStorage {
                    path: "/recordings/test.wav".into(),
                },

                segment_type: None,
                id: None,
            },
        ))
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::RecordPause {
            call_id: "call-rec-p".into(),
        })
        .await;
    result.unwrap();

    let cmd = rx.try_recv();
    let action = cmd.expect("record commands must be forwarded to the session");
    assert!(matches!(action, CallCommand::StartRecording { .. }));
    let cmd = rx.try_recv();
    let action = cmd.expect("PauseRecording must be forwarded to the session");
    assert!(matches!(action, CallCommand::PauseRecording));
}

#[tokio::test]
async fn test_record_pause_no_recording() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle = create_test_call(
        &registry,
        "call-norec",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::RecordPause {
            call_id: "call-norec".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("No recording"));
}

#[tokio::test]
async fn test_record_resume_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (_handle, mut rx) = create_test_call_with_rx_responder(
        &registry,
        "call-rec-r",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    processor
        .process_command(RwiCommandPayload::RecordStart(
            rustpbx::rwi::session::RecordStartRequest {
                call_id: "call-rec-r".into(),
                label: None,
                mode: "mixed".into(),
                beep: Some(false),
                max_duration_secs: None,
                storage: rustpbx::rwi::session::RecordStorage {
                    path: "/recordings/test.wav".into(),
                },

                segment_type: None,
                id: None,
            },
        ))
        .await
        .unwrap();

    processor
        .process_command(RwiCommandPayload::RecordPause {
            call_id: "call-rec-r".into(),
        })
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::RecordResume {
            call_id: "call-rec-r".into(),
        })
        .await;
    result.unwrap();

    // Start + Pause ran before the resume — consume them in order, then the
    // ResumeRecording must be the next forwarded command.
    let action = rx.try_recv().expect("record commands must be forwarded");
    assert!(matches!(action, CallCommand::StartRecording { .. }));
    let action = rx.try_recv().expect("record commands must be forwarded");
    assert!(matches!(action, CallCommand::PauseRecording));
    let action = rx
        .try_recv()
        .expect("ResumeRecording must be forwarded to the session");
    assert!(matches!(action, CallCommand::ResumeRecording));
}

#[tokio::test]
async fn test_record_resume_no_recording() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle = create_test_call(
        &registry,
        "call-norec2",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::RecordResume {
            call_id: "call-norec2".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("No recording"));
}

#[tokio::test]
async fn test_record_stop_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (_handle, mut rx) = create_test_call_with_rx_responder(
        &registry,
        "call-rec-s",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    processor
        .process_command(RwiCommandPayload::RecordStart(
            rustpbx::rwi::session::RecordStartRequest {
                call_id: "call-rec-s".into(),
                label: None,
                mode: "mixed".into(),
                beep: Some(false),
                max_duration_secs: None,
                storage: rustpbx::rwi::session::RecordStorage {
                    path: "/recordings/test.wav".into(),
                },

                segment_type: None,
                id: None,
            },
        ))
        .await
        .unwrap();

    let (stop_seen_tx, stop_seen_rx) = tokio::sync::oneshot::channel();
    rustpbx::utils::spawn(async move {
        while let Some(command) = rx.recv().await {
            if matches!(command, CallCommand::StopRecording) {
                let _ = stop_seen_tx.send(());
                break;
            }
        }
    });

    let result = processor
        .process_command(RwiCommandPayload::RecordStop {
            call_id: "call-rec-s".into(),
        })
        .await;
    assert!(result.is_ok());

    stop_seen_rx
        .await
        .expect("Expected StopRecording action to be sent");
}

#[tokio::test]
async fn test_record_stop_no_recording() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (_handle, mut rx) = create_test_call_with_rx_responder(
        &registry,
        "call-norec3",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::RecordStop {
            call_id: "call-norec3".into(),
        })
        .await;
    let err = result.expect_err("stop without an active recording must fail");
    assert!(
        err.to_string().contains("No recording"),
        "expected the no-recording guard to fire, got {err}"
    );

    let cmd = rx.try_recv();
    assert!(
        cmd.is_err(),
        "no StopRecording may be forwarded when the guard rejects the stop"
    );
}

#[tokio::test]
async fn test_queue_enqueue_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (_handle, _rx) = create_test_call_with_rx(
        &registry,
        "call-q",
        "1001",
        "support",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::QueueEnqueue(
            rustpbx::rwi::session::QueueEnqueueRequest {
                call_id: "call-q".into(),
                queue_id: "support".into(),
                priority: Some(5),
                skill_groups: None,
            },
        ))
        .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_queue_enqueue_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::QueueEnqueue(
            rustpbx::rwi::session::QueueEnqueueRequest {
                call_id: "nonexistent".into(),
                queue_id: "support".into(),
                priority: Some(5),
                skill_groups: None,
            },
        ))
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_queue_dequeue_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (_handle, _rx) = create_test_call_with_rx(
        &registry,
        "call-dq",
        "1001",
        "support",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    processor
        .process_command(RwiCommandPayload::QueueEnqueue(
            rustpbx::rwi::session::QueueEnqueueRequest {
                call_id: "call-dq".into(),
                queue_id: "support".into(),
                priority: Some(5),
                skill_groups: None,
            },
        ))
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::QueueDequeue {
            call_id: "call-dq".into(),
        })
        .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_queue_dequeue_not_found() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::QueueDequeue {
            call_id: "nonexistent".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_queue_hold_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (_handle, mut rx) = create_test_call_with_rx(
        &registry,
        "call-hold",
        "1001",
        "support",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    processor
        .process_command(RwiCommandPayload::QueueEnqueue(
            rustpbx::rwi::session::QueueEnqueueRequest {
                call_id: "call-hold".into(),
                queue_id: "support".into(),
                priority: Some(5),
                skill_groups: None,
            },
        ))
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::QueueHold {
            call_id: "call-hold".into(),
        })
        .await;
    result.unwrap();

    let cmd = rx.try_recv();
    assert!(cmd.is_ok());
}

#[tokio::test]
async fn test_queue_hold_not_in_queue() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle = create_test_call(
        &registry,
        "call-noq",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::QueueHold {
            call_id: "call-noq".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Call not in queue")
    );
}

#[tokio::test]
async fn test_call_hold_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (_handle, mut rx) = create_test_call_with_rx(
        &registry,
        "call-hold-direct",
        "1001",
        "1002",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::CallHold {
            call_id: "call-hold-direct".into(),
            music: None,
        })
        .await;
    result.unwrap();

    let cmd = rx.try_recv();
    assert!(cmd.is_ok());
}

#[tokio::test]
async fn test_call_unhold_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (_handle, mut rx) = create_test_call_with_rx(
        &registry,
        "call-unhold-direct",
        "1001",
        "1002",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::CallUnhold {
            call_id: "call-unhold-direct".into(),
        })
        .await;
    result.unwrap();

    let cmd = rx.try_recv();
    assert!(cmd.is_ok());
}

#[tokio::test]
async fn test_queue_unhold_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let (_handle, mut rx) = create_test_call_with_rx(
        &registry,
        "call-unhold",
        "1001",
        "support",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    processor
        .process_command(RwiCommandPayload::QueueEnqueue(
            rustpbx::rwi::session::QueueEnqueueRequest {
                call_id: "call-unhold".into(),
                queue_id: "support".into(),
                priority: Some(5),
                skill_groups: None,
            },
        ))
        .await
        .unwrap();

    processor
        .process_command(RwiCommandPayload::QueueHold {
            call_id: "call-unhold".into(),
        })
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::QueueUnhold {
            call_id: "call-unhold".into(),
        })
        .await;
    result.unwrap();

    let cmd = rx.try_recv();
    assert!(cmd.is_ok());
}

#[tokio::test]
async fn test_queue_unhold_not_in_queue() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle = create_test_call(
        &registry,
        "call-noq2",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::QueueUnhold {
            call_id: "call-noq2".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Call not in queue")
    );
}

#[tokio::test]
async fn test_supervisor_listen_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle1 = create_test_call(
        &registry,
        "supervisor-1",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let _handle2 = create_test_call(&registry, "call-1", "1002", "2001", DialDirection::Inbound);
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SupervisorListen {
            supervisor_call_id: "supervisor-1".into(),
            target_call_id: "call-1".into(),
        })
        .await;

    match &result {
        Ok(_) | Err(CommandError::CommandFailed(_)) => {}
        Err(e) => panic!("Unexpected error: {}", e),
    }
}

#[tokio::test]
async fn test_supervisor_listen_not_found() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle = create_test_call(&registry, "call-1", "1001", "2000", DialDirection::Inbound);
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SupervisorListen {
            supervisor_call_id: "nonexistent".into(),
            target_call_id: "call-1".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Call not found"));
}

#[tokio::test]
async fn test_supervisor_whisper_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle1 = create_test_call(
        &registry,
        "supervisor-1",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let _handle2 = create_test_call(&registry, "call-1", "1002", "2001", DialDirection::Inbound);
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SupervisorWhisper {
            supervisor_call_id: "supervisor-1".into(),
            target_call_id: "call-1".into(),
            // A leg NAME inside the target session — must not be validated
            // against the call registry (the old path rejected it as
            // CallNotFound before the command ever reached the session).
            agent_leg: "callee".into(),
        })
        .await;

    match &result {
        Ok(_) | Err(CommandError::CommandFailed(_)) => {}
        Err(e) => panic!("Unexpected error: {}", e),
    }
}

#[tokio::test]
async fn test_supervisor_barge_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle1 = create_test_call(
        &registry,
        "supervisor-1",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let _handle2 = create_test_call(&registry, "call-1", "1002", "2001", DialDirection::Inbound);
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SupervisorBarge {
            supervisor_call_id: "supervisor-1".into(),
            target_call_id: "call-1".into(),
            agent_leg: "call-1".into(),
        })
        .await;

    match &result {
        Ok(_) | Err(CommandError::CommandFailed(_)) => {}
        Err(e) => panic!("Unexpected error: {}", e),
    }
}

/// A barge/whisper failure inside the target session (stale leg name, bridge
/// setup error, ...) must surface as a failed command response — never as a
/// "started" event with no media change.
#[tokio::test]
async fn test_supervisor_whisper_session_failure_surfaces() {
    use rustpbx::call::domain::CallCommand;

    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle1 = create_test_call(
        &registry,
        "supervisor-1",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    // Target session whose mock driver fails the whisper receipt, mirroring
    // a session-level leg validation failure.
    let (target_handle, mut target_rx) =
        rustpbx::proxy::proxy_call::sip_session::SipSession::with_handle(
            rustpbx::call::runtime::SessionId::from("call-1"),
        );
    rustpbx::utils::spawn(async move {
        while let Some(cmd) = target_rx.recv().await {
            if let CallCommand::SupervisorWhisper { reply, .. } = cmd {
                let _ = reply.send(rustpbx::call::runtime::CommandResult::failure(
                    "Leg not found: supervisor-1",
                ));
            }
        }
    });
    let entry = rustpbx::proxy::active_call_registry::ActiveProxyCallEntry {
        session_id: "call-1".to_string(),
        caller: Some("1002".to_string()),
        callee: Some("2001".to_string()),
        direction: "inbound".to_string(),
        started_at: chrono::Utc::now(),
        answered_at: None,
        status: rustpbx::proxy::active_call_registry::ActiveProxyCallStatus::Ringing,
    };
    registry.upsert(entry, target_handle);
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SupervisorWhisper {
            supervisor_call_id: "supervisor-1".into(),
            target_call_id: "call-1".into(),
            agent_leg: "callee".into(),
        })
        .await;

    let err = result.expect_err("session-level failure must surface");
    match err {
        CommandError::CommandFailed(message) => {
            assert!(
                message.contains("Leg not found"),
                "failure message must carry the session error, got: {message}"
            );
        }
        other => panic!("expected CommandFailed, got: {other}"),
    }
}

/// Takeover reports success when the target session applies the takeover
/// (the mock session replies success on the execution receipt).
#[tokio::test]
async fn test_supervisor_takeover_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle1 = create_test_call(
        &registry,
        "supervisor-1",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    let _handle2 = create_test_call(&registry, "call-1", "1002", "2001", DialDirection::Inbound);
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SupervisorTakeover {
            supervisor_call_id: "supervisor-1".into(),
            target_call_id: "call-1".into(),
        })
        .await;

    assert!(result.is_ok(), "takeover with a success receipt must be Ok, got: {result:?}");
}

/// A takeover failure inside the target session (agent leg without a dialog,
/// bridge setup error, ...) must surface as a failed command response —
/// never as a "started" event while the agent stays in the call.
#[tokio::test]
async fn test_supervisor_takeover_session_failure_surfaces() {
    use rustpbx::call::domain::CallCommand;

    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle1 = create_test_call(
        &registry,
        "supervisor-1",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    // Target session whose mock driver fails the takeover receipt, mirroring
    // a session-level agent kick failure (no dialog to hang up).
    let (target_handle, mut target_rx) =
        rustpbx::proxy::proxy_call::sip_session::SipSession::with_handle(
            rustpbx::call::runtime::SessionId::from("call-1"),
        );
    rustpbx::utils::spawn(async move {
        while let Some(cmd) = target_rx.recv().await {
            if let CallCommand::SupervisorTakeover { reply, .. } = cmd {
                let _ = reply.send(rustpbx::call::runtime::CommandResult::failure(
                    "supervisor takeover: agent leg callee has no dialog to hang up",
                ));
            }
        }
    });
    let entry = rustpbx::proxy::active_call_registry::ActiveProxyCallEntry {
        session_id: "call-1".to_string(),
        caller: Some("1002".to_string()),
        callee: Some("2001".to_string()),
        direction: "inbound".to_string(),
        started_at: chrono::Utc::now(),
        answered_at: None,
        status: rustpbx::proxy::active_call_registry::ActiveProxyCallStatus::Ringing,
    };
    registry.upsert(entry, target_handle);
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SupervisorTakeover {
            supervisor_call_id: "supervisor-1".into(),
            target_call_id: "call-1".into(),
        })
        .await;

    let err = result.expect_err("session-level failure must surface");
    match err {
        CommandError::CommandFailed(message) => {
            assert!(
                message.contains("no dialog to hang up"),
                "failure message must carry the session error, got: {message}"
            );
        }
        other => panic!("expected CommandFailed, got: {other}"),
    }
}

#[tokio::test]
async fn test_supervisor_stop_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle = create_test_call(&registry, "call-1", "1001", "2000", DialDirection::Inbound);
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SupervisorStop {
            supervisor_call_id: "supervisor-1".into(),
            target_call_id: "call-1".into(),
        })
        .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_sip_message_no_server() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::SipMessage {
            call_id: "call-1".into(),
            content_type: "text/plain".into(),
            body: "Hello".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("SIP server not available")
    );
}

#[tokio::test]
async fn test_sip_notify_no_server() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::SipNotify {
            call_id: "call-1".into(),
            event: "check-sync".into(),
            content_type: "application/simple-message-summary".into(),
            body: "".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("SIP server not available")
    );
}

#[tokio::test]
async fn test_sip_options_ping_no_server() {
    let (processor, _cm) = create_test_processor();
    let result = processor
        .process_command(RwiCommandPayload::SipOptionsPing {
            call_id: "call-1".into(),
        })
        .await;
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("SIP server not available")
    );
}

#[tokio::test]
async fn test_conference_create_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let processor = Arc::new(RwiCommandProcessor::new(
        registry,
        gateway,
        Arc::new(ConferenceManager::new()),
    ));

    let result = processor
        .process_command(RwiCommandPayload::ConferenceCreate(
            ConferenceCreateRequest {
                conf_id: "room-1".into(),
                max_members: Some(10),
                host_call_id: None,
                max_duration_secs: None,
            },
        ))
        .await;
    assert!(result.is_ok());
    match result {
        Ok(CommandResult::ConferenceCreated { conf_id }) => {
            assert_eq!(conf_id, "room-1");
        }
        _ => panic!("Expected ConferenceCreated result"),
    }
}

#[tokio::test]
async fn test_conference_create_duplicate_fails() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let processor = Arc::new(RwiCommandProcessor::new(
        registry,
        gateway,
        Arc::new(ConferenceManager::new()),
    ));

    processor
        .process_command(RwiCommandPayload::ConferenceCreate(
            ConferenceCreateRequest {
                conf_id: "room-1".into(),
                max_members: None,
                host_call_id: None,
                max_duration_secs: None,
            },
        ))
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::ConferenceCreate(
            ConferenceCreateRequest {
                conf_id: "room-1".into(),
                max_members: None,
                host_call_id: None,
                max_duration_secs: None,
            },
        ))
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("already exists"));
}

#[tokio::test]
async fn test_conference_add_not_found_fails() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let processor = Arc::new(RwiCommandProcessor::new(
        registry,
        gateway,
        Arc::new(ConferenceManager::new()),
    ));

    let result = processor
        .process_command(RwiCommandPayload::ConferenceAdd {
            conf_id: "room-1".into(),
            call_id: "call-1".into(),
        })
        .await;
    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(err_msg.contains("not found"));
}

#[tokio::test]
async fn test_conference_destroy_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let processor = Arc::new(RwiCommandProcessor::new(
        registry,
        gateway,
        Arc::new(ConferenceManager::new()),
    ));

    processor
        .process_command(RwiCommandPayload::ConferenceCreate(
            ConferenceCreateRequest {
                conf_id: "room-1".into(),
                max_members: None,
                host_call_id: None,
                max_duration_secs: None,
            },
        ))
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::ConferenceDestroy {
            conf_id: "room-1".into(),
        })
        .await;
    assert!(result.is_ok());
    match result {
        Ok(CommandResult::ConferenceDestroyed { conf_id }) => {
            assert_eq!(conf_id, "room-1");
        }
        _ => panic!("Expected ConferenceDestroyed result"),
    }
}

#[tokio::test]
async fn test_conference_destroy_not_found_fails() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let processor = Arc::new(RwiCommandProcessor::new(
        registry,
        gateway,
        Arc::new(ConferenceManager::new()),
    ));

    let result = processor
        .process_command(RwiCommandPayload::ConferenceDestroy {
            conf_id: "nonexistent".into(),
        })
        .await;
    // destroy_conference is now idempotent: destroying a non-existent
    // conference succeeds (returns Ok + ConferenceDestroyed event).
    assert!(result.is_ok());
    match result {
        Ok(CommandResult::ConferenceDestroyed { conf_id }) => {
            assert_eq!(conf_id, "nonexistent");
        }
        _ => panic!("Expected ConferenceDestroyed result"),
    }
}

#[tokio::test]
async fn test_conference_mute_not_in_conference_fails() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway,
        cm.clone(),
    ));

    processor
        .process_command(RwiCommandPayload::ConferenceCreate(
            ConferenceCreateRequest {
                conf_id: "room-1".into(),
                max_members: None,
                host_call_id: None,
                max_duration_secs: None,
            },
        ))
        .await
        .unwrap();

    let _handle = create_test_call_with_conference_manager(
        &registry,
        "call-1",
        "1001",
        "2000",
        DialDirection::Inbound,
        Some(cm.clone()),
    );

    let result = processor
        .process_command(RwiCommandPayload::ConferenceMute {
            conf_id: "room-1".into(),
            call_id: "call-1".into(),
        })
        .await;
    assert!(result.is_err());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("not found in conference") || error.contains("is not in conference"));
}

#[tokio::test]
async fn test_conference_add_with_max_members() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway,
        cm.clone(),
    ));

    processor
        .process_command(RwiCommandPayload::ConferenceCreate(
            ConferenceCreateRequest {
                conf_id: "room-1".into(),
                max_members: Some(2),
                host_call_id: None,
                max_duration_secs: None,
            },
        ))
        .await
        .unwrap();

    let _handle1 = create_test_call_with_conference_manager(
        &registry,
        "call-1",
        "1001",
        "2000",
        DialDirection::Inbound,
        Some(cm.clone()),
    );
    let result = processor
        .process_command(RwiCommandPayload::ConferenceAdd {
            conf_id: "room-1".into(),
            call_id: "call-1".into(),
        })
        .await;
    assert!(result.is_ok());

    let _handle2 = create_test_call_with_conference_manager(
        &registry,
        "call-2",
        "1002",
        "2001",
        DialDirection::Inbound,
        Some(cm.clone()),
    );
    let result = processor
        .process_command(RwiCommandPayload::ConferenceAdd {
            conf_id: "room-1".into(),
            call_id: "call-2".into(),
        })
        .await;
    assert!(result.is_ok());

    let _handle3 = create_test_call_with_conference_manager(
        &registry,
        "call-3",
        "1003",
        "2002",
        DialDirection::Inbound,
        Some(cm.clone()),
    );
    let result = processor
        .process_command(RwiCommandPayload::ConferenceAdd {
            conf_id: "room-1".into(),
            call_id: "call-3".into(),
        })
        .await;
    assert!(result.is_err());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("maximum capacity") || error.contains("is full"));
}

#[tokio::test]
async fn test_transfer_attended_returns_consultation_call_id() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway,
        cm.clone(),
    ));

    let _handle = create_test_call(
        &registry,
        "call-attended-1",
        "1001",
        "2000",
        DialDirection::Inbound,
    );
    registry.update("call-attended-1", |entry| {
        entry.answered_at = Some(chrono::Utc::now());
        entry.status = rustpbx::proxy::active_call_registry::ActiveProxyCallStatus::Talking;
    });

    let result = processor
        .process_command(RwiCommandPayload::TransferAttended {
            call_id: "call-attended-1".into(),
            target: "sip:consult@local".into(),
            timeout_secs: Some(30),
        })
        .await;

    assert!(result.is_ok());
    match result.unwrap() {
        CommandResult::TransferAttended {
            original_call_id,
            consultation_call_id,
        } => {
            assert_eq!(original_call_id, "call-attended-1");
            assert!(!consultation_call_id.is_empty());
        }
        other => panic!("unexpected result: {:?}", other),
    }
}

#[tokio::test]
async fn test_conference_seat_replace_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway,
        cm.clone(),
    ));

    processor
        .process_command(RwiCommandPayload::ConferenceCreate(
            ConferenceCreateRequest {
                conf_id: "room-seat-1".into(),
                max_members: Some(2),
                host_call_id: None,
                max_duration_secs: None,
            },
        ))
        .await
        .unwrap();

    let _handle_a = create_test_call_with_conference_manager(
        &registry,
        "call-a",
        "1001",
        "2000",
        DialDirection::Inbound,
        Some(cm.clone()),
    );
    let _handle_a1 = create_test_call_with_conference_manager(
        &registry,
        "call-a1",
        "1002",
        "2001",
        DialDirection::Inbound,
        Some(cm.clone()),
    );

    processor
        .process_command(RwiCommandPayload::ConferenceAdd {
            conf_id: "room-seat-1".into(),
            call_id: "call-a".into(),
        })
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::ConferenceSeatReplace {
            conf_id: "room-seat-1".into(),
            old_call_id: "call-a".into(),
            new_call_id: "call-a1".into(),
        })
        .await;
    assert!(result.is_ok());

    let manager = processor.conference_manager();
    let conf = manager
        .get_conference(&"room-seat-1".into())
        .await
        .expect("conference should exist");
    assert!(!conf.participants.contains_key(&LegId::new("call-a")));
    assert!(conf.participants.contains_key(&LegId::new("call-a1")));
}

#[tokio::test]
async fn test_conference_seat_replace_failure_rolls_back_old_member() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway,
        cm.clone(),
    ));

    processor
        .process_command(RwiCommandPayload::ConferenceCreate(
            ConferenceCreateRequest {
                conf_id: "room-seat-2".into(),
                max_members: Some(3),
                host_call_id: None,
                max_duration_secs: None,
            },
        ))
        .await
        .unwrap();

    processor
        .process_command(RwiCommandPayload::ConferenceCreate(
            ConferenceCreateRequest {
                conf_id: "room-seat-3".into(),
                max_members: Some(2),
                host_call_id: None,
                max_duration_secs: None,
            },
        ))
        .await
        .unwrap();

    let _handle_a = create_test_call_with_conference_manager(
        &registry,
        "call-a",
        "1001",
        "2000",
        DialDirection::Inbound,
        Some(cm.clone()),
    );
    let _handle_b = create_test_call_with_conference_manager(
        &registry,
        "call-b",
        "1003",
        "2002",
        DialDirection::Inbound,
        Some(cm.clone()),
    );
    let _handle_a1 = create_test_call_with_conference_manager(
        &registry,
        "call-a1",
        "1002",
        "2001",
        DialDirection::Inbound,
        Some(cm.clone()),
    );

    processor
        .process_command(RwiCommandPayload::ConferenceAdd {
            conf_id: "room-seat-2".into(),
            call_id: "call-a".into(),
        })
        .await
        .unwrap();
    processor
        .process_command(RwiCommandPayload::ConferenceAdd {
            conf_id: "room-seat-2".into(),
            call_id: "call-b".into(),
        })
        .await
        .unwrap();
    processor
        .process_command(RwiCommandPayload::ConferenceAdd {
            conf_id: "room-seat-3".into(),
            call_id: "call-a1".into(),
        })
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::ConferenceSeatReplace {
            conf_id: "room-seat-2".into(),
            old_call_id: "call-a".into(),
            new_call_id: "call-a1".into(),
        })
        .await;
    assert!(result.is_err());

    let manager = processor.conference_manager();
    let conf = manager
        .get_conference(&"room-seat-2".into())
        .await
        .expect("conference should exist");
    assert!(conf.participants.contains_key(&LegId::new("call-a")));
    assert!(conf.participants.contains_key(&LegId::new("call-b")));
    assert!(!conf.participants.contains_key(&LegId::new("call-a1")));
}

#[tokio::test]
async fn test_conference_seat_replace_failure_emits_failed_event() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());

    let mut gateway_impl = RwiGateway::new();
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    gateway_impl.set_session_event_sender(&"test-session".to_string(), event_tx);
    let gateway = Arc::new(RwLock::new(gateway_impl));

    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway,
        cm.clone(),
    ));

    processor
        .process_command(RwiCommandPayload::ConferenceCreate(
            ConferenceCreateRequest {
                conf_id: "room-seat-4".into(),
                max_members: Some(3),
                host_call_id: None,
                max_duration_secs: None,
            },
        ))
        .await
        .unwrap();

    processor
        .process_command(RwiCommandPayload::ConferenceCreate(
            ConferenceCreateRequest {
                conf_id: "room-seat-5".into(),
                max_members: Some(2),
                host_call_id: None,
                max_duration_secs: None,
            },
        ))
        .await
        .unwrap();

    let _handle_a = create_test_call_with_conference_manager(
        &registry,
        "call-a",
        "1001",
        "2000",
        DialDirection::Inbound,
        Some(cm.clone()),
    );
    let _handle_b = create_test_call_with_conference_manager(
        &registry,
        "call-b",
        "1003",
        "2002",
        DialDirection::Inbound,
        Some(cm.clone()),
    );
    let _handle_a1 = create_test_call_with_conference_manager(
        &registry,
        "call-a1",
        "1002",
        "2001",
        DialDirection::Inbound,
        Some(cm.clone()),
    );

    processor
        .process_command(RwiCommandPayload::ConferenceAdd {
            conf_id: "room-seat-4".into(),
            call_id: "call-a".into(),
        })
        .await
        .unwrap();
    processor
        .process_command(RwiCommandPayload::ConferenceAdd {
            conf_id: "room-seat-4".into(),
            call_id: "call-b".into(),
        })
        .await
        .unwrap();
    processor
        .process_command(RwiCommandPayload::ConferenceAdd {
            conf_id: "room-seat-5".into(),
            call_id: "call-a1".into(),
        })
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::ConferenceSeatReplace {
            conf_id: "room-seat-4".into(),
            old_call_id: "call-a".into(),
            new_call_id: "call-a1".into(),
        })
        .await;
    assert!(result.is_err());

    let mut found = false;
    while let Ok(event) = event_rx.try_recv() {
        if event.get("reason").is_some() {
            found = true;
            break;
        }
    }
    assert!(found, "Expected conference_seat_replace_failed event");
}

#[tokio::test]
async fn test_queue_set_priority_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway,
        cm.clone(),
    ));

    let _handle = create_test_call(&registry, "call-1", "1001", "2000", DialDirection::Inbound);
    processor
        .process_command(RwiCommandPayload::QueueEnqueue(QueueEnqueueRequest {
            call_id: "call-1".into(),
            queue_id: "support".into(),
            priority: None,
            skill_groups: None,
        }))
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::QueueSetPriority {
            call_id: "call-1".into(),
            priority: 10,
        })
        .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_queue_set_priority_not_in_queue_fails() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway,
        cm.clone(),
    ));

    let _handle = create_test_call(&registry, "call-1", "1001", "2000", DialDirection::Inbound);

    let result = processor
        .process_command(RwiCommandPayload::QueueSetPriority {
            call_id: "call-1".into(),
            priority: 10,
        })
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("not in queue"));
}

/// Legacy semantics guard: WITHOUT a shared-queue DB (no CC addon) the command
/// must keep succeeding — pre-existing integrations rely on the old stub's
/// success return, and the in-memory path is all there is.
#[tokio::test]
async fn test_queue_set_priority_without_shared_db_still_succeeds() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    // NOTE: no `set_shared_queue_db` — the None path.
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway,
        cm.clone(),
    ));

    let _handle = create_test_call(&registry, "call-1", "1001", "2000", DialDirection::Inbound);
    processor
        .process_command(RwiCommandPayload::QueueEnqueue(QueueEnqueueRequest {
            call_id: "call-1".into(),
            queue_id: "support".into(),
            priority: None,
            skill_groups: None,
        }))
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::QueueSetPriority {
            call_id: "call-1".into(),
            priority: 10,
        })
        .await;
    assert!(result.is_ok(), "no-DB path must keep the legacy success");
}

#[tokio::test]
async fn test_queue_assign_agent_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway,
        cm.clone(),
    ));

    let _handle = create_test_call(&registry, "call-1", "1001", "2000", DialDirection::Inbound);
    processor
        .process_command(RwiCommandPayload::QueueEnqueue(QueueEnqueueRequest {
            call_id: "call-1".into(),
            queue_id: "support".into(),
            priority: None,
            skill_groups: None,
        }))
        .await
        .unwrap();

    let result = processor
        .process_command(RwiCommandPayload::QueueAssignAgent {
            call_id: "call-1".into(),
            agent_id: "agent-42".into(),
        })
        .await;
    assert!(result.is_ok());
}

/// Issue #325: two calls routed to `app = "rwi"` (`auto_answer = false`),
/// answered via RWI `call.answer`, then chained into the same conference via
/// RWI `app.chain("conference", {"id": "conf-8801"})` must actually join the
/// conference mixer and exchange audio in both directions.
#[tokio::test]
async fn test_rwi_app_chain_conference_joins_mixer_and_exchanges_audio() {
    use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
    use crate::common::rtp_utils::{RtpEndpoint, extract_media_endpoint};
    use rustpbx::config::ProxyConfig;
    use rustpbx::proxy::routing::{MatchConditions, RouteAction, RouteRule};

    let mut config = ProxyConfig::default();
    config.media_proxy = rustpbx::config::MediaProxyMode::All;
    config.routes = Some(vec![RouteRule {
        name: "rwi-conf-entry".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            request_uri_user: Some("^8801$".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            app: Some("rwi".to_string()),
            auto_answer: false,
            ..Default::default()
        },
        ..Default::default()
    }]);

    let gateway: Arc<RwLock<RwiGateway>> = Arc::new(RwLock::new(RwiGateway::new()));
    let inject = E2eTestServerInject {
            realtime_presets: None,
        rwi_gateway: Some(gateway.clone()),
        ..Default::default()
    };
    let server = E2eTestServer::start_with_inject(config, inject)
        .await
        .expect("start e2e server");

    let processor = RwiCommandProcessor::new(
        server.server_ref.active_call_registry.clone(),
        gateway.clone(),
        server.server_ref.conference_manager.clone(),
    )
    .with_sip_server(server.server_ref.clone());

    let conf_id = "conf-8801".to_string();
    processor
        .process_command(RwiCommandPayload::ConferenceCreate(
            ConferenceCreateRequest {
                conf_id: conf_id.clone(),
                max_members: Some(20),
                host_call_id: None,
                max_duration_secs: None,
            },
        ))
        .await
        .expect("conference.create must succeed");

    let alice = server.create_ua("alice").await.expect("create alice UA");
    let bob = server.create_ua("bob").await.expect("create bob UA");
    let alice_rtp = RtpEndpoint::bind(0).await.expect("bind alice rtp");
    let bob_rtp = RtpEndpoint::bind(0).await.expect("bind bob rtp");
    alice_rtp.start_receiving();
    bob_rtp.start_receiving();

    let alice_sdp =
        crate::common::test_helpers::pcmu_sdp("127.0.0.1", alice_rtp.local_port().unwrap());
    let bob_sdp =
        crate::common::test_helpers::pcmu_sdp("127.0.0.1", bob_rtp.local_port().unwrap());

    async fn dial_answer_and_chain(
        server_ref: &rustpbx::proxy::server::SipServerRef,
        processor: &RwiCommandProcessor,
        ua: &crate::common::test_ua::TestUa,
        sdp: String,
        conf_id: &str,
        expected_count: usize,
        prev_id: Option<&str>,
    ) -> (rsipstack::dialog::DialogId, String, std::net::SocketAddr) {
        let invite_fut = ua.make_call("8801", Some(sdp));
        let answer_and_chain = async {
            let call_id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let calls = server_ref.active_call_registry.session_ids();
                    if calls.len() >= expected_count {
                        if let Some(id) = calls
                            .into_iter()
                            .find(|id| prev_id != Some(id.as_str()))
                        {
                            return id;
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("inbound call must appear in active_call_registry");

            processor
                .process_command(RwiCommandPayload::Answer {
                    call_id: call_id.clone(),
                })
                .await
                .expect("call.answer must succeed");

            call_id
        };

        let (dialog_res, call_id) = tokio::join!(invite_fut, answer_and_chain);
        let dialog_id = dialog_res.expect("UA call to 8801 must be answered");
        let remote_sdp = ua
            .get_negotiated_answer_sdp(&dialog_id)
            .await
            .expect("answered call must have remote SDP");
        let remote_addr =
            extract_media_endpoint(&remote_sdp).expect("remote SDP must have RTP endpoint");

        processor
            .process_command(RwiCommandPayload::AppChain {
                call_id: call_id.clone(),
                app_name: "conference".to_string(),
                params: Some(serde_json::json!({ "id": conf_id })),
            })
            .await
            .expect("app.chain to conference must succeed");

        (dialog_id, call_id, remote_addr)
    }

    let (alice_dialog, alice_call_id, alice_remote) = dial_answer_and_chain(
        &server.server_ref,
        &processor,
        &alice,
        alice_sdp,
        &conf_id,
        1,
        None,
    )
    .await;
    let (bob_dialog, _bob_call_id, bob_remote) = dial_answer_and_chain(
        &server.server_ref,
        &processor,
        &bob,
        bob_sdp,
        &conf_id,
        2,
        Some(&alice_call_id),
    )
    .await;

    // Wait briefly for both JoinConference commands to establish the mixer bridges.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    // Non-silent PCMU frames (alternating +amplitude / -amplitude µ-law samples).
    let tone_a: Vec<u8> = (0..160).map(|i| if (i / 8) % 2 == 0 { 0x10 } else { 0x90 }).collect();
    let tone_b: Vec<u8> = (0..160).map(|i| if (i / 5) % 2 == 0 { 0x20 } else { 0xA0 }).collect();
    let packets_a = vec![tone_a; 40];
    let packets_b = vec![tone_b; 40];

    let (res_a, res_b) = tokio::join!(
        alice_rtp.send_pcmu_blocking(alice_remote, packets_a, 20),
        bob_rtp.send_pcmu_blocking(bob_remote, packets_b, 20),
    );
    res_a.expect("alice send rtp");
    res_b.expect("bob send rtp");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let alice_rx = alice_rtp.captured_pcmu_payloads();
    let bob_rx = bob_rtp.captured_pcmu_payloads();

    let has_non_silence = |payloads: &[Vec<u8>]| {
        payloads.iter().any(|p| {
            p.iter()
                .any(|&b| b != 0xFF && b != 0x7F && b != 0xFE && b != 0x7E)
        })
    };

    assert!(
        !alice_rx.is_empty() && has_non_silence(&alice_rx),
        "alice must receive mixed PCMU audio from bob in conference (got {} packets)",
        alice_rx.len()
    );
    assert!(
        !bob_rx.is_empty() && has_non_silence(&bob_rx),
        "bob must receive mixed PCMU audio from alice in conference (got {} packets)",
        bob_rx.len()
    );

    let _ = alice.hangup(&alice_dialog).await;
    let _ = bob.hangup(&bob_dialog).await;
    alice_rtp.stop();
    bob_rtp.stop();
    server.stop();
}

/// Issue #326: cross-session RWI `supervisor.listen` must:
/// 1. Bridge EVERY active leg (caller + callee) of the target call into the
///    supervisor mixer so the original call keeps two-way audio.
/// 2. Bridge the supervisor's single-leg inbound RWI session (`caller` leg)
///    into the mixer so the supervisor hears the target call.
/// 3. Mute the supervisor's uplink in the mixer so neither caller nor callee
///    hears the supervisor.
#[tokio::test]
async fn test_rwi_supervisor_listen_cross_session_preserves_call_audio_and_mutes_supervisor() {
    use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
    use crate::common::rtp_utils::{RtpEndpoint, extract_media_endpoint};
    use crate::common::test_ua::TestUaEvent;
    use rustpbx::config::ProxyConfig;
    use rustpbx::proxy::routing::{MatchConditions, RouteAction, RouteRule};

    let mut config = ProxyConfig::default();
    config.media_proxy = rustpbx::config::MediaProxyMode::All;
    config.routes = Some(vec![RouteRule {
        name: "rwi-supervisor-entry".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            request_uri_user: Some("^8802$".to_string()),
            ..Default::default()
        },
        action: RouteAction {
            app: Some("rwi".to_string()),
            auto_answer: false,
            ..Default::default()
        },
        ..Default::default()
    }]);

    let gateway: Arc<RwLock<RwiGateway>> = Arc::new(RwLock::new(RwiGateway::new()));
    let inject = E2eTestServerInject {
            realtime_presets: None,
        rwi_gateway: Some(gateway.clone()),
        ..Default::default()
    };
    let server = E2eTestServer::start_with_inject(config, inject)
        .await
        .expect("start e2e server");

    let processor = RwiCommandProcessor::new(
        server.server_ref.active_call_registry.clone(),
        gateway.clone(),
        server.server_ref.conference_manager.clone(),
    )
    .with_sip_server(server.server_ref.clone());

    let alice = server.create_ua("alice").await.expect("create alice UA");
    let bob = server.create_ua("bob").await.expect("create bob UA");
    let sup = server.create_ua("charlie").await.expect("create supervisor UA");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let alice_rtp = RtpEndpoint::bind(0).await.expect("bind alice rtp");
    let bob_rtp = RtpEndpoint::bind(0).await.expect("bind bob rtp");
    let sup_rtp = RtpEndpoint::bind(0).await.expect("bind supervisor rtp");
    alice_rtp.start_receiving();
    bob_rtp.start_receiving();
    sup_rtp.start_receiving();

    let alice_sdp =
        crate::common::test_helpers::pcmu_sdp("127.0.0.1", alice_rtp.local_port().unwrap());
    let bob_sdp =
        crate::common::test_helpers::pcmu_sdp("127.0.0.1", bob_rtp.local_port().unwrap());
    let sup_sdp =
        crate::common::test_helpers::pcmu_sdp("127.0.0.1", sup_rtp.local_port().unwrap());

    // 1. Establish target call: alice -> bob
    let alice_call_fut = alice.make_call("bob", Some(alice_sdp));
    let bob_answer_fut = async {
        for _ in 0..100 {
            for event in bob.process_dialog_events().await.expect("bob events") {
                if let TestUaEvent::IncomingCall(id, offer) = event {
                    bob.answer_call(&id, Some(bob_sdp.clone()))
                        .await
                        .expect("bob answers");
                    return (id, offer);
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("bob never received INVITE from alice");
    };
    let (alice_dialog_res, (bob_dialog, bob_offer)) = tokio::join!(alice_call_fut, bob_answer_fut);
    let alice_dialog = alice_dialog_res.expect("alice call answered");
    let alice_remote = extract_media_endpoint(
        &alice
            .get_negotiated_answer_sdp(&alice_dialog)
            .await
            .expect("alice answer SDP"),
    )
    .expect("alice remote RTP");
    let bob_remote = extract_media_endpoint(&bob_offer.expect("bob offer SDP"))
        .expect("bob remote RTP");

    let target_call_id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let ids = server.server_ref.active_call_registry.session_ids();
            if let Some(id) = ids.into_iter().next() {
                return id;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("target call must be registered");

    // 2. Establish supervisor leg via `app = "rwi"` (`auto_answer = false`) + RWI `call.answer`
    let sup_call_fut = sup.make_call("8802", Some(sup_sdp));
    let sup_answer_fut = async {
        let sup_id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let ids = server.server_ref.active_call_registry.session_ids();
                if let Some(id) = ids.into_iter().find(|id| id != &target_call_id) {
                    return id;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("supervisor call must be registered");
        processor
            .process_command(RwiCommandPayload::Answer {
                call_id: sup_id.clone(),
            })
            .await
            .expect("supervisor call.answer must succeed");
        sup_id
    };
    let (sup_dialog_res, sup_call_id) = tokio::join!(sup_call_fut, sup_answer_fut);
    let sup_dialog = sup_dialog_res.expect("supervisor call answered");
    let sup_remote = extract_media_endpoint(
        &sup.get_negotiated_answer_sdp(&sup_dialog)
            .await
            .expect("supervisor answer SDP"),
    )
    .expect("supervisor remote RTP");

    // 3. Issue cross-session `supervisor.listen`
    processor
        .process_command(RwiCommandPayload::SupervisorListen {
            supervisor_call_id: sup_call_id.clone(),
            target_call_id: target_call_id.clone(),
        })
        .await
        .expect("supervisor.listen must succeed");

    // Allow JoinMixer command on supervisor session to establish bridge + mute.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    let is_non_silence = |payload: &[u8]| {
        payload
            .iter()
            .any(|&b| b != 0xFF && b != 0x7F && b != 0xFE && b != 0x7E)
    };
    let tone_a: Vec<u8> = (0..160).map(|i| if (i / 8) % 2 == 0 { 0x10 } else { 0x90 }).collect();
    let tone_b: Vec<u8> = (0..160).map(|i| if (i / 5) % 2 == 0 { 0x20 } else { 0xA0 }).collect();
    let tone_sup: Vec<u8> = (0..160).map(|i| if (i / 3) % 2 == 0 { 0x08 } else { 0x88 }).collect();
    let silence = vec![0xFFu8; 160];

    // Phase 1: alice & bob send audio, supervisor sends silence ->
    // alice, bob, AND supervisor must all receive non-silent PCMU audio.
    let (r1, r2, r3) = tokio::join!(
        alice_rtp.send_pcmu_blocking(alice_remote, vec![tone_a; 35], 20),
        bob_rtp.send_pcmu_blocking(bob_remote, vec![tone_b; 35], 20),
        sup_rtp.send_pcmu_blocking(sup_remote, vec![silence.clone(); 35], 20),
    );
    r1.expect("alice rtp");
    r2.expect("bob rtp");
    r3.expect("sup rtp");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let alice_p1 = alice_rtp.captured_pcmu_payloads();
    let bob_p1 = bob_rtp.captured_pcmu_payloads();
    let sup_p1 = sup_rtp.captured_pcmu_payloads();
    assert!(
        alice_p1.iter().any(|p| is_non_silence(p)),
        "alice must still hear bob during supervisor.listen (got {} packets)",
        alice_p1.len()
    );
    assert!(
        bob_p1.iter().any(|p| is_non_silence(p)),
        "bob must still hear alice during supervisor.listen (got {} packets)",
        bob_p1.len()
    );
    let confs = server.server_ref.conference_server.list_conferences_detail().await;
    assert!(
        sup_p1.iter().any(|p| is_non_silence(p)),
        "supervisor must hear mixed target call audio (got {} packets); confs={confs:?}",
        sup_p1.len()
    );

    // Phase 2: drain mixer jitter buffer with silence from all 3, then ONLY
    // supervisor sends loud audio -> neither alice nor bob may hear supervisor.
    let _ = tokio::join!(
        alice_rtp.send_pcmu_blocking(alice_remote, vec![silence.clone(); 15], 20),
        bob_rtp.send_pcmu_blocking(bob_remote, vec![silence.clone(); 15], 20),
        sup_rtp.send_pcmu_blocking(sup_remote, vec![silence.clone(); 15], 20),
    );
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let alice_before_p2 = alice_rtp.captured_pcmu_payloads().len();
    let bob_before_p2 = bob_rtp.captured_pcmu_payloads().len();

    let (r1, r2, r3) = tokio::join!(
        alice_rtp.send_pcmu_blocking(alice_remote, vec![silence.clone(); 30], 20),
        bob_rtp.send_pcmu_blocking(bob_remote, vec![silence; 30], 20),
        sup_rtp.send_pcmu_blocking(sup_remote, vec![tone_sup; 30], 20),
    );
    r1.expect("alice silence");
    r2.expect("bob silence");
    r3.expect("sup tone");
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    let alice_p2 = &alice_rtp.captured_pcmu_payloads()[alice_before_p2..];
    let bob_p2 = &bob_rtp.captured_pcmu_payloads()[bob_before_p2..];
    assert!(
        !alice_p2.iter().any(|p| is_non_silence(p)),
        "alice must NOT hear muted supervisor during supervisor.listen"
    );
    assert!(
        !bob_p2.iter().any(|p| is_non_silence(p)),
        "bob must NOT hear muted supervisor during supervisor.listen"
    );

    let _ = sup.hangup(&sup_dialog).await;
    let _ = alice.hangup(&alice_dialog).await;
    let _ = bob.hangup(&bob_dialog).await;
    alice_rtp.stop();
    bob_rtp.stop();
    sup_rtp.stop();
    server.stop();
}


/// Wait for the next event of the given type on the gateway event tap,
/// skipping unrelated events (e.g. agent_state_changed, record_started).
async fn wait_for_tap_event(
    rx: &mut tokio::sync::broadcast::Receiver<rustpbx::rwi::gateway::EventCacheEntry>,
    event_type: &str,
    timeout: std::time::Duration,
) -> Option<rustpbx::rwi::gateway::EventCacheEntry> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(entry)) => {
                if entry.event.event_type == event_type {
                    return Some(entry);
                }
            }
            // Lagged receivers just skip the missed entries and keep waiting.
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            _ => return None,
        }
    }
}
#[tokio::test]
async fn test_queue_requeue_success() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let cm = Arc::new(ConferenceManager::new());
    let processor = Arc::new(RwiCommandProcessor::new(
        registry.clone(),
        gateway.clone(),
        cm.clone(),
    ));

    let _handle = create_test_call(&registry, "call-1", "1001", "2000", DialDirection::Inbound);
    processor
        .process_command(RwiCommandPayload::QueueEnqueue(QueueEnqueueRequest {
            call_id: "call-1".into(),
            queue_id: "support".into(),
            priority: None,
            skill_groups: None,
        }))
        .await
        .unwrap();

    // Tap AFTER the initial enqueue so the first `queue_joined` observed on
    // the tap is the requeue's.
    let mut tap = gateway.read().subscribe_events();

    let result = processor
        .process_command(RwiCommandPayload::QueueRequeue {
            call_id: "call-1".into(),
            queue_id: "sales".into(),
            priority: Some(5),
            // Explicit pass-through: the management path has no dial targets,
            // so callers supply the groups reported on `queue_joined`.
            skill_groups: Some(vec!["G_Srzj_1043133_382_G".into()]),
        })
        .await;
    assert!(result.is_ok());

    let joined =
        wait_for_tap_event(&mut tap, "queue_joined", std::time::Duration::from_secs(2)).await;
    let joined = joined.expect("requeue must broadcast queue_joined");
    assert_eq!(joined.event.payload["queue_id"], "sales");
    assert_eq!(
        joined.event.payload["skill_groups"],
        serde_json::json!(["G_Srzj_1043133_382_G"])
    );
    // Regression guard: the shared-queue tap re-registers the row from this
    // event — a dropped priority field would reset the caller to the default
    // tier on EVERY requeue.
    assert_eq!(
        joined.event.payload["priority"], 5,
        "requeue must carry the requested priority on queue_joined"
    );
}

#[tokio::test]
async fn test_sip_message_send() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle = create_test_call(&registry, "call-1", "1001", "2000", DialDirection::Inbound);
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SipMessage {
            call_id: "call-1".into(),
            content_type: "text/plain".into(),
            body: "Hello".into(),
        })
        .await;

    let err = result.expect_err("no SIP server is wired into this harness");
    assert!(err.to_string().contains("SIP server not available"));
}

#[tokio::test]
async fn test_sip_notify_send() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle = create_test_call(&registry, "call-1", "1001", "2000", DialDirection::Inbound);
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SipNotify {
            call_id: "call-1".into(),
            event: "refer".into(),
            content_type: "message/sipfrag".into(),
            body: "SIP/2.0 200 OK".into(),
        })
        .await;

    let err = result.expect_err("no SIP server is wired into this harness");
    assert!(err.to_string().contains("SIP server not available"));
}

#[tokio::test]
async fn test_sip_options_ping() {
    let registry = Arc::new(ActiveProxyCallRegistry::new());
    let _handle = create_test_call(&registry, "call-1", "1001", "2000", DialDirection::Inbound);
    let (processor, _cm) = create_test_processor_with_registry(registry);

    let result = processor
        .process_command(RwiCommandPayload::SipOptionsPing {
            call_id: "call-1".into(),
        })
        .await;

    let err = result.expect_err("no SIP server is wired into this harness");
    assert!(err.to_string().contains("SIP server not available"));
}
