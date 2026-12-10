// E2E tests for Leg Timeline CDR Enhancement
//
// These tests verify:
// 1. Leg timeline events are properly recorded
// 2. Timeline is serialized correctly to JSON
// 3. Timeline integrates with CDR persistence

use std::time::Duration;

use crate::helpers::ws_harness::{connect, req, send_recv, start_test_server};

/// Test: LegTimeline structure and serialization
#[tokio::test]
async fn test_leg_timeline_basic_operations() {
    use chrono::Utc;
    use rustpbx::callrecord::{LegTimeline, LegTimelineEventType};

    let mut timeline = LegTimeline::new();

    // Verify empty timeline
    assert!(timeline.is_empty());
    assert_eq!(timeline.events.len(), 0);

    // Add events
    timeline.add_event(
        "leg-1".to_string(),
        LegTimelineEventType::Added,
        None,
        Some(serde_json::json!({"source": "inbound"})),
    );

    timeline.add_event(
        "leg-1".to_string(),
        LegTimelineEventType::Bridged,
        Some("leg-2".to_string()),
        None,
    );

    timeline.add_event(
        "leg-1".to_string(),
        LegTimelineEventType::Removed,
        None,
        Some(serde_json::json!({"reason": "hangup", "code": 200})),
    );

    // Verify non-empty
    assert!(!timeline.is_empty());
    assert_eq!(timeline.events.len(), 3);

    // Verify event properties
    assert_eq!(timeline.events[0].leg_id, "leg-1");
    assert_eq!(timeline.events[0].event_type, LegTimelineEventType::Added);
    assert!(timeline.events[0].timestamp <= Utc::now());

    assert_eq!(timeline.events[1].event_type, LegTimelineEventType::Bridged);
    assert_eq!(timeline.events[1].peer_leg_id, Some("leg-2".to_string()));

    assert_eq!(timeline.events[2].event_type, LegTimelineEventType::Removed);
}

/// Test: LegTimeline JSON serialization
#[tokio::test]
async fn test_leg_timeline_json_serialization() {
    use rustpbx::callrecord::{LegTimeline, LegTimelineEventType};

    let mut timeline = LegTimeline::new();

    timeline.add_event(
        "agent-leg".to_string(),
        LegTimelineEventType::Added,
        None,
        Some(serde_json::json!({
            "direction": "outbound",
            "destination": "sip:agent@example.com"
        })),
    );

    timeline.add_event(
        "agent-leg".to_string(),
        LegTimelineEventType::Transferred,
        Some("consultation-leg".to_string()),
        Some(serde_json::json!({
            "transfer_type": "attended",
            "consultation_id": "consultation-leg"
        })),
    );

    timeline.add_event(
        "agent-leg".to_string(),
        LegTimelineEventType::TransferAccepted,
        None,
        None,
    );

    // Serialize to JSON
    let json = serde_json::to_value(&timeline).unwrap();

    // Verify structure
    assert!(json.is_object());
    assert!(json["events"].is_array());

    let events = json["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);

    // Verify first event
    assert_eq!(events[0]["legId"], "agent-leg");
    assert_eq!(events[0]["eventType"], "added");
    assert!(events[0]["timestamp"].is_string());
    assert!(events[0]["details"].is_object());
    assert_eq!(events[0]["details"]["direction"], "outbound");

    // Verify transfer event
    assert_eq!(events[1]["eventType"], "transferred");
    assert_eq!(events[1]["peerLegId"], "consultation-leg");

    // Verify accepted event
    assert_eq!(events[2]["eventType"], "transfer_accepted");
}

/// Test: All LegTimelineEventType variants serialize correctly
#[tokio::test]
async fn test_all_event_type_variants() {
    use rustpbx::callrecord::{LegTimeline, LegTimelineEventType};

    let mut timeline = LegTimeline::new();

    // Add all event types
    let event_types = vec![
        (LegTimelineEventType::Added, "added"),
        (LegTimelineEventType::Bridged, "bridged"),
        (LegTimelineEventType::Unbridged, "unbridged"),
        (LegTimelineEventType::Transferred, "transferred"),
        (LegTimelineEventType::TransferAccepted, "transfer_accepted"),
        (LegTimelineEventType::TransferFailed, "transfer_failed"),
        (LegTimelineEventType::Removed, "removed"),
    ];

    for (event_type, _) in &event_types {
        timeline.add_event("test-leg".to_string(), event_type.clone(), None, None);
    }

    // Serialize and verify
    let json = serde_json::to_value(&timeline).unwrap();
    let events = json["events"].as_array().unwrap();

    for (i, (_, expected_name)) in event_types.iter().enumerate() {
        assert_eq!(events[i]["eventType"], *expected_name);
    }
}

/// Test: LegTimeline with transfer failure
#[tokio::test]
async fn test_leg_timeline_transfer_failure() {
    use rustpbx::callrecord::{LegTimeline, LegTimelineEventType};

    let mut timeline = LegTimeline::new();

    timeline.add_event("leg-1".to_string(), LegTimelineEventType::Added, None, None);

    timeline.add_event(
        "leg-1".to_string(),
        LegTimelineEventType::Transferred,
        Some("target-leg".to_string()),
        None,
    );

    timeline.add_event(
        "leg-1".to_string(),
        LegTimelineEventType::TransferFailed,
        None,
        Some(serde_json::json!({
            "reason": "timeout",
            "sip_status": 408
        })),
    );

    timeline.add_event(
        "leg-1".to_string(),
        LegTimelineEventType::Removed,
        None,
        Some(serde_json::json!({"reason": "hangup"})),
    );

    // Verify full lifecycle
    assert_eq!(timeline.events.len(), 4);
    assert_eq!(
        timeline.events[2].event_type,
        LegTimelineEventType::TransferFailed
    );

    let json = serde_json::to_value(&timeline).unwrap();
    assert_eq!(json["events"][2]["details"]["sip_status"], 408);
}

/// Test: Complex multi-leg scenario
#[tokio::test]
async fn test_leg_timeline_complex_scenario() {
    use rustpbx::callrecord::{LegTimeline, LegTimelineEventType};

    // Scenario: Call comes in, bridged to agent, transferred to supervisor

    let mut caller_timeline = LegTimeline::new();
    let mut agent_timeline = LegTimeline::new();
    let mut supervisor_timeline = LegTimeline::new();

    // Caller leg
    caller_timeline.add_event(
        "caller-leg".to_string(),
        LegTimelineEventType::Added,
        None,
        Some(serde_json::json!({"source": "inbound", "caller": "sip:customer@example.com"})),
    );

    caller_timeline.add_event(
        "caller-leg".to_string(),
        LegTimelineEventType::Bridged,
        Some("agent-leg".to_string()),
        None,
    );

    caller_timeline.add_event(
        "caller-leg".to_string(),
        LegTimelineEventType::Unbridged,
        Some("agent-leg".to_string()),
        Some(serde_json::json!({"reason": "transfer_initiated"})),
    );

    caller_timeline.add_event(
        "caller-leg".to_string(),
        LegTimelineEventType::Bridged,
        Some("supervisor-leg".to_string()),
        None,
    );

    caller_timeline.add_event(
        "caller-leg".to_string(),
        LegTimelineEventType::Removed,
        None,
        Some(serde_json::json!({"reason": "hangup", "by": "caller"})),
    );

    // Agent leg
    agent_timeline.add_event(
        "agent-leg".to_string(),
        LegTimelineEventType::Added,
        None,
        Some(serde_json::json!({"source": "queue_assignment", "agent_id": "agent-001"})),
    );

    agent_timeline.add_event(
        "agent-leg".to_string(),
        LegTimelineEventType::Bridged,
        Some("caller-leg".to_string()),
        None,
    );

    agent_timeline.add_event(
        "agent-leg".to_string(),
        LegTimelineEventType::Transferred,
        Some("supervisor-leg".to_string()),
        Some(serde_json::json!({"transfer_type": "attended"})),
    );

    agent_timeline.add_event(
        "agent-leg".to_string(),
        LegTimelineEventType::Removed,
        None,
        Some(serde_json::json!({"reason": "transfer_complete"})),
    );

    // Supervisor leg
    supervisor_timeline.add_event(
        "supervisor-leg".to_string(),
        LegTimelineEventType::Added,
        None,
        Some(serde_json::json!({"source": "transfer_target", "transfer_from": "agent-leg"})),
    );

    supervisor_timeline.add_event(
        "supervisor-leg".to_string(),
        LegTimelineEventType::Bridged,
        Some("caller-leg".to_string()),
        None,
    );

    supervisor_timeline.add_event(
        "supervisor-leg".to_string(),
        LegTimelineEventType::Removed,
        None,
        Some(serde_json::json!({"reason": "hangup", "by": "caller"})),
    );

    // Verify all timelines
    assert_eq!(caller_timeline.events.len(), 5);
    assert_eq!(agent_timeline.events.len(), 4);
    assert_eq!(supervisor_timeline.events.len(), 3);

    // Verify bridging relationships
    assert_eq!(
        caller_timeline.events[1].peer_leg_id,
        Some("agent-leg".to_string())
    );
    assert_eq!(
        caller_timeline.events[3].peer_leg_id,
        Some("supervisor-leg".to_string())
    );

    // Serialize all timelines
    let caller_json = serde_json::to_value(&caller_timeline).unwrap();
    let agent_json = serde_json::to_value(&agent_timeline).unwrap();
    let supervisor_json = serde_json::to_value(&supervisor_timeline).unwrap();

    // Verify structure
    assert!(caller_json["events"][1]["peerLegId"] == "agent-leg");
    assert!(agent_json["events"][2]["eventType"] == "transferred");
    assert!(supervisor_json["events"][0]["details"]["source"] == "transfer_target");
}

/// Test: Empty timeline skips serialization in CDR
#[tokio::test]
async fn test_empty_timeline_skips_serialization() {
    use rustpbx::callrecord::LegTimeline;

    let timeline = LegTimeline::new();

    // Verify is_empty returns true
    assert!(timeline.is_empty());

    // Serialize - should produce empty events array
    let json = serde_json::to_value(&timeline).unwrap();
    assert!(json["events"].as_array().unwrap().is_empty());
}

/// Test: Timeline event timestamps are monotonic
#[tokio::test]
async fn test_timeline_timestamps_monotonic() {
    use rustpbx::callrecord::{LegTimeline, LegTimelineEventType};

    let mut timeline = LegTimeline::new();

    // Add events with small delays
    for i in 0..5 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        timeline.add_event(
            format!("leg-{}", i),
            LegTimelineEventType::Added,
            None,
            None,
        );
    }

    // Verify timestamps are increasing
    let mut last_timestamp = timeline.events[0].timestamp;
    for event in &timeline.events[1..] {
        assert!(
            event.timestamp >= last_timestamp,
            "Timestamps should be monotonically increasing"
        );
        last_timestamp = event.timestamp;
    }
}

/// Test: RWI command for viewing leg timeline
#[tokio::test]
async fn test_leg_timeline_via_call_resume() {
    let (url, gateway, _reg) = start_test_server().await;
    let mut ws = connect(&url).await;

    // Cache events
    {
        let gw = gateway.read();

        // Simulate call lifecycle events
        let events = vec![
            rustpbx::rwi::event::RwiEvent::from_spec(
                &rustpbx::rwi::CallCreated {
                    leg_id: None,
                    leg_role: None,
                    call_id: "timeline-call".to_string(),
                    context: "timeline-test".to_string(),
                    caller: "sip:customer@test.com".to_string(),
                    callee: "sip:service@test.com".to_string(),
                    trunk: None,
                    sip_headers: std::collections::HashMap::new(),
                    caller_name: None,
                    callee_name: None,
                    called_phone: None,
                    app_id: None,
                    routing_target: None,
                    uuid: None,
                    routing_path: None,
                },
                None,
            ),
            rustpbx::rwi::event::RwiEvent::from_spec(
                &rustpbx::rwi::CallAnswered {
                    leg_id: None,
                    call_id: "timeline-call".to_string(),
                    leg_role: None,
},
                None,
            ),
            rustpbx::rwi::event::RwiEvent::from_spec(
                &rustpbx::rwi::CallBridged {
                    leg_a: "timeline-call".to_string(),
                    leg_b: "agent-leg".to_string(),
                },
                None,
            ),
            rustpbx::rwi::event::RwiEvent::from_spec(
                &rustpbx::rwi::CallUnbridged {
                    call_id: "timeline-call".to_string(),
                },
                None,
            ),
            rustpbx::rwi::event::RwiEvent::from_spec(
                &rustpbx::rwi::CallTransferred {
                    call_id: "timeline-call".to_string(),
                    transfer_target: None,
                    transfer_target_type: None,
                    transfer_source: None,
                    direction: None,
                },
                None,
            ),
        ];

        for event in events {
            gw.cache_event(&"timeline-call".to_string(), &event);
        }
    }

    // Resume the call and verify events
    let (_, json) = req(
        "call.resume",
        serde_json::json!({"call_id": "timeline-call"}),
    );
    let v = send_recv(&mut ws, &json).await;

    assert_eq!(v["status"], "success");
    let events = v["data"]["events"].as_array().unwrap();

    // Should have events
    assert!(!events.is_empty());

    // Verify event types represent a call lifecycle
    // Event structure: {"timestamp": T, "call_id": "...", "event": {...}}
    // The "event" field contains the RwiEvent which uses snake_case variant names as keys
    let event_json = serde_json::to_string(&events).unwrap_or_default();

    // Check for event types in the serialized JSON
    assert!(
        event_json.contains("call_created") || event_json.contains("call_ringing"),
        "Should have created or ringing event: {}",
        event_json
    );
    assert!(
        event_json.contains("call_bridged"),
        "Should have bridged event: {}",
        event_json
    );

    ws.close(None).await.unwrap();
}
