#[path = "queue_e2e/test_queue_routing.rs"]
mod test_queue_routing;

#[path = "queue_e2e/test_queue_hold_audio.rs"]
mod test_queue_hold_audio;

#[path = "queue_e2e/test_queue_concurrent.rs"]
#[cfg(feature = "addon-cc")]
mod test_queue_concurrent;

#[path = "queue_e2e/test_queue_escalation_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_queue_escalation_e2e;

#[path = "queue_e2e/test_queue_wait_retention_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_queue_wait_retention_e2e;

#[path = "queue_e2e/test_ivr_queue_agent_full_rwi_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_ivr_queue_agent_full_rwi_e2e;

#[path = "queue_e2e/test_ivr_bridge_then_queue_counts_root_row_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_ivr_bridge_then_queue_counts_root_row_e2e;

#[path = "queue_e2e/test_agent_leg_callid_rwi_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_agent_leg_callid_rwi_e2e;

#[path = "queue_e2e/test_queue_no_answer_requeue_rwi_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_queue_no_answer_requeue_rwi_e2e;

#[path = "queue_e2e/test_queue_no_answer_rotation_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_queue_no_answer_rotation_e2e;

#[path = "queue_e2e/test_queue_rejected_rwi_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_queue_rejected_rwi_e2e;

#[path = "queue_e2e/test_queue_agent_hangup_recording_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_queue_agent_hangup_recording_e2e;

#[path = "queue_e2e/test_ivr_agent_refer_back_ivr_recording_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_ivr_agent_refer_back_ivr_recording_e2e;

#[path = "queue_e2e/test_agent_outbound_recording_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_agent_outbound_recording_e2e;

#[path = "queue_e2e/test_queue_overflow_uri_override_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_queue_overflow_uri_override_e2e;

#[path = "queue_e2e/test_queue_transfer_screenpop_headers_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_queue_transfer_screenpop_headers_e2e;

#[path = "queue_e2e/test_queue_consult_state_marker_relay_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_queue_consult_state_marker_relay_e2e;

#[path = "queue_e2e/test_queue_dispatched_attended_takeover_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_queue_dispatched_attended_takeover_e2e;

#[path = "queue_e2e/test_blind_transfer_customer_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_blind_transfer_customer_e2e;

#[path = "queue_e2e/test_agent_acw_status_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_agent_acw_status_e2e;

#[path = "queue_e2e/test_agent_event_contract_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_agent_event_contract_e2e;

#[path = "queue_e2e/test_queue_blind_transfer_dispatch_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_queue_blind_transfer_dispatch_e2e;

#[path = "queue_e2e/test_inbound_self_queue_retransfer_e2e.rs"]
#[cfg(feature = "addon-cc")]
mod test_inbound_self_queue_retransfer_e2e;
