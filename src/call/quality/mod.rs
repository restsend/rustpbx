//! External realtime quality service: PCM input and text/trace/hangup output.
use serde::{Deserialize, Serialize};

use crate::callrecord::CallRecordHangupReason;

/// Default SIP failure status code returned upstream when early-media quality
/// intercepts a ringing call before 200 OK.
pub const DEFAULT_EARLY_REJECT_CODE: u16 = 480;

/// Select logical call legs, independent of agent/customer identity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QualitySides {
    Caller,
    Callee,
    #[default]
    Both,
}

/// Media phase for realtime quality inspection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityPhase {
    #[default]
    Accepted,
    EarlyMedia,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct QualityConfig {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub parameters: serde_json::Map<String, serde_json::Value>,
    /// Start inspection automatically when enabled.
    pub enabled: bool,
    pub sides: QualitySides,
    /// Maximum seconds without a message from the quality service.
    pub receive_timeout_secs: u64,
    /// Upstream SIP failure status code returned when cancelling before 200 OK
    /// (default: 480 on `early_quality`, unset on post-answer `quality`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reject_code: Option<u16>,
    /// CDR hangup reason recorded when quality inspection terminates the call
    /// (default: `Autohangup`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hangup_reason: Option<CallRecordHangupReason>,
}

impl Default for QualityConfig {
    fn default() -> Self {
        Self {
            url: String::new(), headers: Vec::new(), parameters: Default::default(),
            enabled: false, sides: QualitySides::default(), receive_timeout_secs: 15,
            reject_code: None,
            hangup_reason: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct QualityPlan {
    pub routing: QualityRoutingContext,
    pub enabled: Option<bool>,
    pub sides: Option<QualitySides>,
    pub receive_timeout_secs: Option<u64>,
    pub url: Option<String>,
    pub headers: Option<Vec<(String, String)>>,
    pub parameters: serde_json::Map<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reject_code: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hangup_reason: Option<CallRecordHangupReason>,
}

/// Separate per-call / routing override for `[proxy.early_quality]`,
/// stored independently in `dialplan.extensions` alongside [`QualityPlan`].
///
/// Uses the same [`QualityPlan`] schema; early-media inspection always starts
/// on 183 early media and stops on 200 OK.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct EarlyQualityPlan(pub QualityPlan);

impl QualityConfig {
    pub fn apply(&mut self, plan: &QualityPlan) {
        if let Some(sides) = plan.sides { self.sides = sides; }
        if let Some(seconds) = plan.receive_timeout_secs { self.receive_timeout_secs = seconds; }
        if let Some(url) = &plan.url { self.url = url.clone(); }
        if let Some(headers) = &plan.headers { self.headers = headers.clone(); }
        self.parameters.extend(plan.parameters.clone());
        if let Some(enabled) = plan.enabled { self.enabled = enabled; }
        if let Some(code) = plan.reject_code { self.reject_code = Some(code); }
        if let Some(reason) = &plan.hangup_reason { self.hangup_reason = Some(reason.clone()); }
    }

    /// Effective CDR hangup reason for quality-initiated hangups.
    pub fn effective_hangup_reason(&self) -> CallRecordHangupReason {
        self.hangup_reason
            .clone()
            .unwrap_or(CallRecordHangupReason::Autohangup)
    }

    /// Effective SIP status code when intercepting before 200 OK (default: 480).
    pub fn effective_early_reject_code(&self) -> u16 {
        self.reject_code.unwrap_or(DEFAULT_EARLY_REJECT_CODE)
    }
}

/// Trusted routing identifiers supplied by the routing addon, never ASR parameters.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct QualityRoutingContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbound_trunk_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outbound_trunk_id: Option<i64>,
}

/// Which call participant produced the audio for a segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QualitySide {
    Caller,
    Callee,
}

impl QualitySide {
    pub fn as_str(&self) -> &'static str {
        match self {
            QualitySide::Caller => "caller",
            QualitySide::Callee => "callee",
        }
    }

    pub fn from_leg_side(side: crate::media::media_bridge::LegSide) -> Self {
        match side {
            crate::media::media_bridge::LegSide::A => QualitySide::Caller,
            crate::media::media_bridge::LegSide::B => QualitySide::Callee,
        }
    }
}

/// Text returned for the single audio track on a quality connection.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TranscriptSegment {
    /// Recognized text. May be refined across consecutive partials of the
    /// same utterance; the final segment (`partial == false`) is definitive.
    pub text: String,
    /// `true` for interim hypotheses, `false` for the finalized utterance.
    #[serde(default)]
    pub partial: bool,
    /// Offset from transcription start, in milliseconds.
    pub start_ms: u64,
    /// Offset from transcription start, in milliseconds.
    pub end_ms: u64,
    /// Detected / configured language, when known.
    pub lang: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_and_legacy_fields_are_ignored_on_deserialize() {
        let config: QualityConfig =
            serde_json::from_str(r#"{"enabled":true,"start_when":"early_media"}"#).unwrap();
        assert!(config.enabled);
        let plan: QualityPlan =
            serde_json::from_str(r#"{"enabled":true,"start_when":"accepted"}"#).unwrap();
        assert_eq!(plan.enabled, Some(true));
    }

    #[test]
    fn receive_timeout_defaults_and_overrides() {
        assert_eq!(QualityConfig::default().receive_timeout_secs, 15);
        let mut config: QualityConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.receive_timeout_secs, 15);
        let plan: QualityPlan = serde_json::from_str(r#"{"receive_timeout_secs":30}"#).unwrap();
        config.apply(&plan);
        assert_eq!(config.receive_timeout_secs, 30);
        config.apply(&QualityPlan::default());
        assert_eq!(config.receive_timeout_secs, 30);
    }

    #[test]
    fn enable_policy_inherits_unless_explicitly_overridden() {
        let mut config = QualityConfig::default();
        config.apply(&QualityPlan { url: Some("ws://tenant/quality".into()), ..Default::default() });
        assert!(!config.enabled, "endpoint-only overrides must not enable inspection");
        config.apply(&QualityPlan { enabled: Some(true), ..Default::default() });
        assert!(config.enabled);
        config.apply(&QualityPlan::default());
        assert!(config.enabled);
        config.apply(&QualityPlan { enabled: Some(false), ..Default::default() });
        assert!(!config.enabled);
    }

    #[test]
    fn early_media_config_defaults_and_plan_overrides() {
        let mut config = QualityConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.effective_hangup_reason(), CallRecordHangupReason::Autohangup);
        assert_eq!(config.effective_early_reject_code(), DEFAULT_EARLY_REJECT_CODE);

        let plan: EarlyQualityPlan = serde_json::from_str(
            r#"{
                "enabled": true,
                "url": "ws://early.local/v1/quality",
                "sides": "callee",
                "reject_code": 486,
                "hangup_reason": "answerMachine",
                "parameters": {"mode": "early_vm"}
            }"#,
        )
        .unwrap();
        config.apply(&plan.0);
        assert!(config.enabled);
        assert_eq!(config.url, "ws://early.local/v1/quality");
        assert_eq!(config.sides, QualitySides::Callee);
        assert_eq!(config.effective_early_reject_code(), 486);
        assert_eq!(config.effective_hangup_reason(), CallRecordHangupReason::AnswerMachine);
        assert_eq!(config.parameters.get("mode").and_then(|v| v.as_str()), Some("early_vm"));
    }
}
