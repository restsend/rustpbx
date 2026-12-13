pub mod common;
#[cfg(test)]
mod locator_db_test;
#[cfg(test)]
mod test_acl;
#[cfg(test)]
mod test_auth;
#[cfg(test)]
mod test_inbound_refer;
#[cfg(test)]
mod test_indialog_unknown_dialog;
#[cfg(test)]
mod test_presence;
#[cfg(test)]
mod test_presence_e2e;
#[cfg(test)]
mod test_presence_subscription_leak;
mod test_dialog_package;
mod test_direction_classification;
mod test_recording_scopes;
#[cfg(test)]
mod test_drain_eviction;
mod test_proxy;
#[cfg(test)]
#[cfg(test)]
mod test_registrar;
pub mod test_ua;
#[cfg(test)]
mod user_db_test;
#[cfg(test)]
mod user_http_test;

pub mod test_helpers;

// Shared condition-wait helpers, single-sourced from tests/common/wait.rs so
// in-lib tests and integration binaries use the exact same implementation.
#[cfg(any(test, feature = "e2e-testing"))]
#[path = "../../../tests/common/wait.rs"]
pub mod wait;

// E2E testing infrastructure
pub mod cdr_capture;
pub mod e2e_test_server;
#[cfg(test)]
mod rtp_packet_tests;
pub mod rtp_utils;
// Downstream addon crates' tests drive real sessions through these helpers
// (test-support / e2e-testing consumers; see src/prelude.rs contract).
#[cfg(any(test, feature = "test-support", feature = "e2e-testing"))]
pub mod test_sip_session_regressions;
#[cfg(any(test, feature = "test-support", feature = "e2e-testing"))]
pub mod test_ws_call_recovery;
#[cfg(test)]
mod test_trunk_config_tests;
#[cfg(test)]
mod test_call;
#[cfg(test)]
mod test_rolling_trunk_ip;

#[cfg(test)]
mod test_sipp_media_network;
