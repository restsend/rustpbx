//! The realtime (AI voice) app end-to-end over a real session.
//!
//! An offline callee with `always` forwarding to `realtime:<preset>` starts
//! the AI-voice bridge against an in-process mock OpenAI-style WebSocket
//! endpoint. This pins, at the session level:
//!   * prompt template variables (`{{caller}}` / `{{callee}}` /
//!     `{{headers.NAME}}` / `{{time}}`) substituted before the provider
//!     ever sees the instructions,
//!   * the configured tools announced in `session.update`,
//!   * the builtin `hangup` tool actually ending the call, acknowledged
//!     upstream (`conversation.item.create`) WITHOUT a follow-up
//!     `response.create` (terminal tool — the conversation is over).
//!
//! NOTE on event accumulation: the tool hangup can end the call within
//! milliseconds of the answer, so `CallEstablished` and `CallTerminated`
//! may both be buffered before the test's first poll. Waits therefore
//! ACCUMULATE drained events instead of discarding non-matching ones
//! (a `wait_for_value(find_map)` would swallow the sibling event).

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::test_ua::{create_test_sdp, TestUaEvent};
use anyhow::Result;
use futures::{SinkExt, StreamExt};
use rustpbx::call::user::SipUser;
use rustpbx::config::{RealtimePreset, RealtimeToolConfig};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use rsipstack::dialog::DialogId;

/// In-process mock "OpenAI Realtime" endpoint. Records the client handshake
/// (session.update payload + the ordered client→server message types),
/// replies `session.created`, then delivers one model function call.
async fn spawn_mock_realtime(
    fn_name: &'static str,
    call_id: &'static str,
) -> Result<(u16, mpsc::Receiver<String>, mpsc::Receiver<String>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let (types_tx, types_rx) = mpsc::channel(64);
    let (update_tx, update_rx) = mpsc::channel(4);
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("mock realtime accept");
        let ws = tokio_tungstenite::accept_async(stream)
            .await
            .expect("mock realtime ws handshake");
        let (mut sink, mut read) = ws.split();
        let mut sent_call = false;
        while let Some(Ok(msg)) = read.next().await {
            let Message::Text(text) = msg else {
                continue;
            };
            let value: serde_json::Value = serde_json::from_str(text.as_str()).unwrap_or_default();
            let kind = value["type"].as_str().unwrap_or_default().to_string();
            if kind == "session.update" && !sent_call {
                let _ = update_tx.send(text.to_string()).await;
                // Session ready, then the model invokes the tool.
                let _ = sink
                    .send(Message::text(
                        serde_json::json!({ "type": "session.created" }).to_string(),
                    ))
                    .await;
                let _ = sink
                    .send(Message::text(
                        serde_json::json!({
                            "type": "response.output_item.done",
                            "item": {
                                "type": "function_call",
                                "name": fn_name,
                                "arguments": "{}",
                                "call_id": call_id,
                            },
                        })
                        .to_string(),
                    ))
                    .await;
                sent_call = true;
                continue;
            }
            let _ = types_tx.send(kind).await;
        }
    });
    Ok((port, types_rx, update_rx))
}

fn bot_preset(mock_port: u16) -> RealtimePreset {
    let mut tools: BTreeMap<String, RealtimeToolConfig> = BTreeMap::new();
    tools.insert(
        "hangup".to_string(),
        RealtimeToolConfig {
            description: None,
            parameters: None,
        },
    );
    RealtimePreset {
        name: "bot".into(),
        url: format!("ws://127.0.0.1:{mock_port}/v1/realtime"),
        protocol: Some("openai".into()),
        api_key: None,
        model: None,
        voice: None,
        instructions: Some(
            "Caller is {{caller}} dialing {{callee}}; order {{headers.Vendor-Order}} at {{time}}."
                .into(),
        ),
        sample_rate: None,
        timeout_ms: Some(3000),
        hangup_on_disconnect: None,
        query: Default::default(),
        headers: Default::default(),
        tools,
    }
}

#[tokio::test]
async fn realtime_app_substitutes_prompt_variables_and_hangup_tool_ends_call() -> Result<()> {
    let (mock_port, mut types_rx, mut update_rx) =
        spawn_mock_realtime("hangup", "call-42").await?;
    let sip_port = portpicker::pick_unused_port().ok_or_else(|| anyhow::anyhow!("no port"))?;
    let server = E2eTestServer::start_with_inject(
        crate::common::test_helpers::test_proxy_config(sip_port),
        E2eTestServerInject {
            realtime_presets: Some(vec![bot_preset(mock_port)]),
            ..Default::default()
        },
    )
    .await?;

    // Offline callee with `always` forwarding to the realtime preset.
    server
        .server_ref
        .user_backend
        .create_user(SipUser {
            id: 11,
            username: "bob".to_string(),
            password: Some("password456".to_string()),
            enabled: true,
            realm: Some("127.0.0.1".to_string()),
            call_forwarding_mode: Some("always".to_string()),
            call_forwarding_destination: Some("realtime:bot".to_string()),
            ..Default::default()
        })
        .await?;
    let alice = server.create_ua("alice").await?;

    let sdp = create_test_sdp("127.0.0.1", 12345, false);
    // NOTE: make_call resolves once the call is answered; with the instant
    // tool hangup below the call may already be TERMINATED when it returns.
    alice
        .make_call_with_headers(
            "bob",
            Some(sdp),
            vec![("Vendor-Order".to_string(), "PO-42".to_string())],
        )
        .await?;

    // Accumulate caller events — never discard: the established and
    // terminated events can land in the same drain batch.
    let mut established: Option<rsipstack::dialog::DialogId> = None;
    let mut terminated = false;
    let events_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while (established.is_none() || !terminated)
        && tokio::time::Instant::now() < events_deadline
    {
        for event in alice.process_dialog_events().await.unwrap_or_default() {
            match event {
                TestUaEvent::CallEstablished(id) => established = Some(id),
                TestUaEvent::CallTerminated(id) => {
                    if established.as_ref().is_some_and(|d| *d == id) {
                        terminated = true;
                    }
                }
                _ => {}
            }
        }
        if established.is_none() || !terminated {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let dialog = established.expect("realtime app answered the forwarded call");
    assert!(
        terminated,
        "hangup tool ended the call (dialog {dialog:?})"
    );

    // The provider handshake carries substituted variables and the tools.
    let update = tokio::time::timeout(Duration::from_secs(5), update_rx.recv())
        .await
        .expect("session.update reached the mock in time")
        .expect("mock channel alive");
    let session: serde_json::Value = serde_json::from_str(&update)?;
    let instructions = session["session"]["instructions"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        !instructions.contains("{{"),
        "no unsubstituted placeholders: {instructions}"
    );
    assert!(
        instructions.contains("alice"),
        "caller substituted: {instructions}"
    );
    assert!(
        instructions.contains("bob"),
        "callee substituted: {instructions}"
    );
    assert!(
        instructions.contains("PO-42"),
        "INVITE header substituted: {instructions}"
    );
    let tools = session["session"]["tools"]
        .as_array()
        .expect("tools announced to the provider");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "hangup");
    assert_eq!(tools[0]["type"], "function");

    // Ordered client→server messages: collect everything the mock saw, then
    // assert the ack ordering — the opening greeting (response.create)
    // precedes the ack; the terminal tool must NOT resume the conversation.
    let mut seq = Vec::new();
    let drain_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    while tokio::time::Instant::now() < drain_deadline {
        match tokio::time::timeout(
            drain_deadline.saturating_duration_since(tokio::time::Instant::now()),
            types_rx.recv(),
        )
        .await
        {
            Ok(Some(kind)) => seq.push(kind),
            _ => break,
        }
    }
    let ack_pos = seq
        .iter()
        .rposition(|kind| kind == "conversation.item.create")
        .expect("function call acknowledged upstream");
    assert!(
        seq[..ack_pos].iter().any(|kind| kind == "response.create"),
        "opening greeting present: {seq:?}"
    );
    assert!(
        !seq[ack_pos + 1..].iter().any(|kind| kind == "response.create"),
        "terminal tool must not resume the conversation: {seq:?}"
    );

    Ok(())
}
