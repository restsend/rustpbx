use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use std::collections::HashMap;

/// Top-level wrapper for the TOML file (`[ivr]` table).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct IvrFileConfig {
    pub ivr: IvrDefinition,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BusinessHoursSchedule {
    pub days: Vec<String>,
    pub start: String,
    pub end: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct BusinessHours {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default)]
    pub work_days: Option<Vec<u8>>,
    #[serde(default)]
    pub work_start: Option<String>,
    #[serde(default)]
    pub work_end: Option<String>,
    #[serde(default)]
    pub break_start: Option<String>,
    #[serde(default)]
    pub break_end: Option<String>,
    #[serde(default)]
    pub closed_text: Option<String>,
    #[serde(default)]
    pub schedules: Vec<BusinessHoursSchedule>,
    #[serde(default)]
    pub closed_action: Option<EntryAction>,
    #[serde(default)]
    pub closed_greeting: Option<String>,
}

fn default_timezone() -> String {
    "UTC".to_string()
}

impl BusinessHours {
    /// Whether `now` (UTC) falls inside the business hours.
    ///
    /// Evaluated by the shared weekly [`Schedule`](crate::call::app::schedule)
    /// — the same model the contact-center ACD uses. A definition without
    /// any `schedules` is always open: the IVR editor stores weekday
    /// windows in `work_days` / `work_start` / `work_end` and converts them
    /// into `schedules` when it builds the project. An unparsable timezone
    /// falls back to UTC and an unparsable window is skipped, both with a
    /// warning naming `ivr_name` — neither fails the call.
    pub fn is_open_at(&self, now: chrono::DateTime<chrono::Utc>, ivr_name: &str) -> bool {
        use crate::call::app::schedule::{Schedule, WindowSpec};

        if self.schedules.is_empty() {
            return true;
        }
        let (mut schedule, tz_ok) = Schedule::in_timezone(&self.timezone);
        if !tz_ok {
            tracing::warn!(
                ivr = ivr_name,
                timezone = %self.timezone,
                "Invalid timezone, defaulting to UTC"
            );
        }
        for window in &self.schedules {
            if let Err(error) = schedule.push_window(WindowSpec {
                days: &window.days,
                start: &window.start,
                end: &window.end,
            }) {
                tracing::warn!(
                    ivr = ivr_name,
                    days = ?error.days,
                    start = %error.start,
                    end = %error.end,
                    reason = error.reason,
                    "Business-hours window ignored"
                );
            }
        }
        schedule.contains_utc(now)
    }

    /// [`Self::is_open_at`] at the current instant.
    pub fn is_open_now(&self, ivr_name: &str) -> bool {
        self.is_open_at(chrono::Utc::now(), ivr_name)
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct IvrDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default)]
    pub default_voice: Option<String>,
    #[serde(default)]
    pub dynamic_build: bool,
    #[serde(default)]
    pub ivr_mode: Option<String>,
    #[serde(default)]
    pub provider: Option<IvrProviderConfig>,
    #[serde(default)]
    pub business_hours: Option<BusinessHours>,
    #[serde(default)]
    pub tts: Option<crate::tts::TtsConfig>,
    #[serde(default)]
    pub root: Option<MenuNode>,
    #[serde(default)]
    pub menus: HashMap<String, MenuNode>,
    /// Step-mode session recovery when provider `/step` or `/fail` fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ivr_fallback: Option<crate::config::IvrFallbackConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct IvrProviderConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default = "default_provider_retries")]
    pub max_retries: u32,
    #[serde(default = "default_provider_delay")]
    pub retry_delay_ms: u64,
    #[serde(default = "default_provider_timeout")]
    pub timeout_secs: u64,
    /// Action when provider HTTP retries are exhausted and session IVR fallback is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_action: Option<ActionNode>,
    /// Wire format for the resumed-flow first event (`ProviderEvent::Resume`).
    ///
    /// - `"resume"` (default): POST `{"type":"resume", …}`; an endpoint that
    ///   rejects the event is auto-downgraded to `session_start` for the
    ///   process lifetime (per `/step` URL).
    /// - `"session_start"`: never emit `resume` on the wire (legacy provider
    ///   escape hatch). The `ivr_status=resuming` and
    ///   `ivr_resume_from_step_id` variables still mark the continuation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_event_mode: Option<String>,
}

impl IvrProviderConfig {
    pub fn validate_address(&self) -> Result<(), String> {
        match (&self.url, &self.endpoint) {
            (Some(url), None) if !url.trim().is_empty() => Ok(()),
            (None, Some(endpoint)) if !endpoint.trim().is_empty() => Ok(()),
            (Some(_), None) => Err("IVR provider 'url' must not be empty".to_string()),
            (None, Some(_)) => Err("IVR provider 'endpoint' must not be empty".to_string()),
            _ => Err("IVR provider must configure exactly one of 'url' or 'endpoint'".to_string()),
        }
    }

    pub fn resolve_url(
        &self,
        endpoints: &HashMap<String, crate::config::IvrEndpointConfig>,
    ) -> Result<String, String> {
        self.validate_address()?;
        if let Some(url) = self.url.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            return Ok(url.to_string());
        }

        let name = self.endpoint.as_deref().map(str::trim).unwrap_or_default();
        endpoints
            .get(name)
            .map(|config| config.url.trim())
            .filter(|url| !url.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("IVR endpoint '{name}' is not configured"))
    }
}

fn default_provider_retries() -> u32 {
    3
}
fn default_provider_delay() -> u64 {
    1000
}
fn default_provider_timeout() -> u64 {
    10
}

impl IvrDefinition {
    pub fn is_step_mode(&self) -> bool {
        self.ivr_mode.as_deref() == Some("step")
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MenuNode {
    #[serde(default)]
    pub greeting: String,
    #[serde(default)]
    pub greeting_text: Option<String>,
    #[serde(default)]
    pub greeting_voice: Option<String>,
    /// DTMF wait timeout in milliseconds. `None` (= TOML `timeout_ms = 0`)
    /// means the menu never waits for input: greeting playback and the DTMF
    /// window are skipped and `timeout_action` executes immediately —
    /// `max_retries` never applies. Requires `timeout_action` to be set.
    #[serde(
        default = "default_menu_timeout_ms",
        deserialize_with = "deserialize_menu_timeout_ms",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout_ms: Option<u64>,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default)]
    pub invalid_prompt: Option<String>,
    #[serde(default)]
    pub invalid_text: Option<String>,
    #[serde(default)]
    pub invalid_voice: Option<String>,
    #[serde(default)]
    pub timeout_action: Option<EntryAction>,
    #[serde(default)]
    pub max_retries_action: Option<EntryAction>,
    #[serde(default)]
    pub unknown_key_action: Option<EntryAction>,
    #[serde(default)]
    pub entries: Vec<MenuEntry>,
}

impl Default for MenuNode {
    fn default() -> Self {
        Self {
            greeting: String::new(),
            greeting_text: None,
            greeting_voice: None,
            timeout_ms: Some(5000),
            max_retries: 3,
            invalid_prompt: None,
            invalid_text: None,
            invalid_voice: None,
            timeout_action: None,
            max_retries_action: None,
            unknown_key_action: None,
            entries: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MenuEntry {
    pub key: String,
    #[serde(default)]
    pub label: Option<String>,
    pub action: EntryAction,
}

/// Effective digit-length policy for `collect_extension` actions.
///
/// Derived from the optional `min_digits`/`max_digits` fields:
/// - both set and equal (`Min(N) && Max(N)`) → exact `N` digits;
/// - both set, `min < max` (`Min(a) && Max(N)`) → accept `a..=N` digits
///   (terminator / inter-digit timeout commits once `>= a` digits arrived);
/// - only `max_digits` (`Max(N)`) → accept `1..=N` digits;
/// - only `min_digits` (`Min(N)`) → exact `N` digits;
/// - neither set → legacy default `3..=4`.
///
/// Termination is uniform: reaching `max` ends collection immediately,
/// `end_key` or inter-digit timeout ends it too, and the collected digits are
/// accepted iff `min <= len <= max` (invalid otherwise). When `min == max`
/// this naturally requires the full length because collection ends on reaching
/// `max` and a shorter result falls below `min`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigitCountPolicy {
    pub min: usize,
    pub max: usize,
}

/// Upper bound for `collect_extension` digit counts.
pub const MAX_EXTENSION_DIGITS: usize = 16;

impl DigitCountPolicy {
    /// Derive the effective policy from the optional config fields.
    pub fn from_fields(
        min_digits: Option<usize>,
        max_digits: Option<usize>,
    ) -> Result<Self, String> {
        let (min, max) = match (min_digits, max_digits) {
            (None, None) => (default_min_digits(), default_max_digits()),
            (Some(min), None) => (min, min),
            (None, Some(max)) => (1, max),
            (Some(min), Some(max)) => (min, max),
        };
        Self::new(min, max)
    }

    /// Validate explicit bounds (`min >= 1`, `min <= max <= 16`).
    pub fn new(min: usize, max: usize) -> Result<Self, String> {
        if min == 0 {
            return Err("collect_extension min_digits must be >= 1".to_string());
        }
        if max < min {
            return Err(format!(
                "collect_extension max_digits ({max}) must be >= min_digits ({min})"
            ));
        }
        if max > MAX_EXTENSION_DIGITS {
            return Err(format!(
                "collect_extension max_digits ({max}) must be <= {MAX_EXTENSION_DIGITS}"
            ));
        }
        Ok(Self { min, max })
    }

    pub fn is_exact(&self) -> bool {
        self.min == self.max
    }

    /// Whether `len` collected digits are an acceptable extension.
    pub fn accepts(&self, len: usize) -> bool {
        len >= self.min && len <= self.max
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EntryAction {
    Transfer {
        target: String,
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        headers: HashMap<String, String>,
        #[serde(default)]
        params: HashMap<String, String>,
        #[serde(default)]
        return_app: Option<String>,
        #[serde(default, alias = "return_to_ivr")]
        return_target: Option<String>,
    },
    Queue {
        target: String,
        /// Extra query params encoded into the queue transfer URI
        /// (e.g. `overflow_group` / `overflow_after` / `overflow_wait` /
        /// `overflow_mode`).
        #[serde(default)]
        params: HashMap<String, String>,
        #[serde(default)]
        return_app: Option<String>,
        #[serde(default, alias = "return_to_ivr")]
        return_target: Option<String>,
    },
    Menu {
        menu: String,
    },
    Voicemail {
        target: String,
    },
    Play {
        prompt: String,
        #[serde(default)]
        prompt_text: Option<String>,
        #[serde(default)]
        prompt_voice: Option<String>,
        /// Silence to hold before the prompt starts playing.
        #[serde(default)]
        delay_before_ms: u64,
        /// Silence to hold after the prompt finishes before the next action
        /// runs (on top of the media layer's built-in EOF tail). Useful to
        /// keep a pause before e.g. hangup or the next announcement.
        #[serde(default)]
        delay_after_ms: u64,
    },
    Repeat,
    Exit,
    Hangup {
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        prompt_text: Option<String>,
        #[serde(default)]
        prompt_voice: Option<String>,
        /// Silence to hold before the prompt starts playing.
        #[serde(default)]
        delay_before_ms: u64,
        /// Silence to hold after the prompt finishes before the call hangs up
        /// (on top of the media layer's built-in EOF tail).
        #[serde(default)]
        delay_after_ms: u64,
    },
    CollectExtension {
        prompt: String,
        #[serde(default)]
        prompt_text: Option<String>,
        #[serde(default)]
        prompt_voice: Option<String>,
        /// Minimum digits to accept. See [`DigitCountPolicy`] for how
        /// `min_digits`/`max_digits` combine into a length policy:
        /// `min == max` means an exact length, `min < max` means a range
        /// (`min..=max`, so an inter-digit timeout / terminator commits once
        /// at least `min` digits arrived), only `max_digits` means `1..=max`,
        /// and neither falls back to the legacy `3..=4` default.
        #[serde(default)]
        min_digits: Option<usize>,
        #[serde(default)]
        max_digits: Option<usize>,
        /// Digit that ends collection immediately and submits the digits
        /// collected so far. Omitted = `#`; empty string disables it.
        #[serde(default)]
        end_key: Option<String>,
        /// Prompt played after an incomplete digit collection before a retry
        /// (only used when `max_attempts > 1`).
        #[serde(default)]
        invalid_prompt: Option<String>,
        #[serde(default)]
        invalid_text: Option<String>,
        #[serde(default)]
        invalid_voice: Option<String>,
        /// Total collection attempts including the first one (default 1:
        /// incomplete input returns to the current menu).
        #[serde(default)]
        max_attempts: Option<u32>,
        #[serde(default = "default_inter_digit_timeout_ms")]
        inter_digit_timeout_ms: u64,
    },
    Collect {
        variable: String,
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        prompt_text: Option<String>,
        #[serde(default)]
        prompt_voice: Option<String>,
        #[serde(default = "default_min_digits")]
        min_digits: usize,
        #[serde(default = "default_max_digits")]
        max_digits: usize,
        #[serde(default)]
        end_key: Option<String>,
        #[serde(default = "default_inter_digit_timeout_ms")]
        inter_digit_timeout_ms: u64,
    },
    Webhook {
        url: String,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        headers: HashMap<String, String>,
        #[serde(default)]
        variables: Option<String>,
        #[serde(default = "default_webhook_timeout")]
        timeout: u64,
    },
    PlayAndHangup {
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        prompt_text: Option<String>,
        #[serde(default)]
        prompt_voice: Option<String>,
        #[serde(default)]
        code: Option<u16>,
        /// Silence to hold before the prompt starts playing.
        #[serde(default)]
        delay_before_ms: u64,
        /// Silence to hold after the prompt finishes before the call hangs up
        /// (on top of the media layer's built-in EOF tail).
        #[serde(default)]
        delay_after_ms: u64,
    },
    Back,

    Prompt {
        #[serde(default)]
        file: Option<String>,
        #[serde(default)]
        tts_text: Option<String>,
        #[serde(default)]
        tts_voice: Option<String>,
        #[serde(default)]
        record_name_list: Option<String>,
        #[serde(default)]
        interruptible: bool,
        #[serde(default)]
        tts_api_url: Option<String>,
        /// Silence to hold before the prompt starts playing.
        #[serde(default)]
        delay_before_ms: u64,
        /// Silence to hold after the prompt finishes before the flow advances
        /// (on top of the media layer's built-in EOF tail).
        #[serde(default)]
        delay_after_ms: u64,
    },

    DtmfMenu {
        #[serde(default)]
        greeting: Option<String>,
        #[serde(default)]
        greeting_text: Option<String>,
        #[serde(default)]
        greeting_record_list: Option<String>,
        #[serde(default)]
        greeting_voice: Option<String>,
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u64,
        #[serde(default = "default_max_retries")]
        max_retries: u32,
        #[serde(default)]
        entries: HashMap<String, ActionNode>,
        #[serde(default)]
        timeout_action: Option<Box<ActionNode>>,
        #[serde(default)]
        invalid_action: Option<Box<ActionNode>>,
        #[serde(default)]
        greeting_api_url: Option<String>,
    },

    CollectDtmf {
        #[serde(default = "default_min_digits")]
        min_digits: usize,
        #[serde(default = "default_max_digits")]
        max_digits: usize,
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u64,
        #[serde(default)]
        terminator: Option<String>,
        #[serde(default)]
        prompt: Option<String>,
    },

    InputPhone {
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        prompt_text: Option<String>,
        #[serde(default)]
        prompt_voice: Option<String>,
        #[serde(default = "default_phone_digits")]
        min_digits: usize,
        #[serde(default = "default_phone_digits")]
        max_digits: usize,
        #[serde(
            default = "default_input_phone_timeout_ms",
            deserialize_with = "deserialize_input_phone_timeout_ms"
        )]
        timeout_ms: u64,
        #[serde(
            default = "default_input_phone_inter_digit_timeout_ms",
            deserialize_with = "deserialize_input_phone_inter_digit_timeout_ms"
        )]
        inter_digit_timeout_ms: u64,
        #[serde(
            default = "default_input_phone_terminator",
            deserialize_with = "deserialize_input_phone_terminator"
        )]
        terminator: String,
    },

    InputVoice {
        scene: String,
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u64,
    },

    Api {
        url: String,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        headers: HashMap<String, String>,
        #[serde(default)]
        variables: Option<String>,
        #[serde(default = "default_webhook_timeout")]
        timeout: u64,
        #[serde(default)]
        get_dynamic_tree: Option<bool>,
    },

    Torecord {
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        beep: bool,
        #[serde(default)]
        max_duration_secs: Option<u32>,
    },

    /// Start a mid-call recording segment (call must have recording enabled;
    /// typically `auto_start = false`). Does not wait for completion.
    RecordStart {
        /// Segment kind (`ivr`, `consult`, …). Defaults to `ivr`.
        #[serde(default, alias = "type_id")]
        segment_type: Option<String>,
        /// Optional stable id; a short uuid is generated when omitted.
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        beep: bool,
        #[serde(default)]
        max_duration_secs: Option<u32>,
    },

    /// Stop the active mid-call recording segment. Prefer this before
    /// `transfer` / REFER so the slice is closed cleanly.
    RecordStop {
        #[serde(default)]
        reason: Option<String>,
    },

    JumpIvr {
        route_point: String,
        #[serde(default)]
        params: HashMap<String, String>,
    },

    RouteToAgent {
        target: String,
        #[serde(default)]
        skill_group_id: Option<String>,
        #[serde(default)]
        key_id: Option<String>,
        #[serde(default)]
        channel_code: Option<String>,
    },
    #[serde(rename = "bridge", alias = "voip_bridge")]
    Bridge {
        create_room_uri: String,
        #[serde(default)]
        headers: HashMap<String, String>,
        #[serde(default)]
        timeout_ms: Option<u64>,
        #[serde(default)]
        return_app: Option<String>,
        #[serde(default, alias = "return_to_ivr")]
        return_target: Option<String>,
        #[serde(default)]
        success: Option<Box<ActionNode>>,
        #[serde(default)]
        failure: Option<Box<ActionNode>>,
    },

    /// Chain to another registered [`CallApp`] (voicemail, csat_survey, …).
    /// When `return_app` / `return_target` are set the sub-app exit resumes
    /// the caller flow (typically back into this IVR).
    StartApp {
        app: String,
        #[serde(default)]
        params: Option<serde_json::Value>,
        #[serde(default)]
        return_app: Option<String>,
        #[serde(default, alias = "return_to_ivr")]
        return_target: Option<String>,
        #[serde(default)]
        return_menu: Option<String>,
    },
}

impl EntryAction {
    /// Create a Transfer action with no extra params.
    pub fn transfer(target: impl Into<String>) -> Self {
        EntryAction::Transfer {
            target: target.into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        }
    }

    /// A plain hangup with no prompt and no delays.
    pub fn hangup_none() -> Self {
        EntryAction::Hangup {
            prompt: None,
            prompt_text: None,
            prompt_voice: None,
            delay_before_ms: 0,
            delay_after_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionNode {
    #[serde(flatten)]
    pub action: EntryAction,
    /// Ignore caller digits while this non-interruptible prompt is playing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ignore_prompt_dtmf: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub wait_for_result: bool,
    /// Optional deadlines for an awaited SIP transfer, never forwarded as SIP URI headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_timeouts: Option<crate::call::domain::TransferTimeouts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<Box<ActionNode>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<serde_json::Value>,
    /// Variables returned to the invoker when this node exits an injected IVR.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub result_variables: HashMap<String, String>,
}

impl ActionNode {
    pub fn new(action: EntryAction) -> Self {
        Self {
            action,
            ignore_prompt_dtmf: false,
            wait_for_result: false,
            transfer_timeouts: None,
            next: None,
            step_id: None,
            step_name: None,
            extra: None,
            result_variables: HashMap::new(),
        }
    }

    pub fn with_next(action: EntryAction, next: ActionNode) -> Self {
        Self {
            action,
            ignore_prompt_dtmf: false,
            wait_for_result: false,
            transfer_timeouts: None,
            next: Some(Box::new(next)),
            step_id: None,
            step_name: None,
            extra: None,
            result_variables: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "action", content = "params", rename_all = "snake_case")]
pub enum WebhookResponse {
    Transfer {
        target: String,
        #[serde(default)]
        return_app: Option<String>,
        #[serde(default, alias = "return_to_ivr")]
        return_target: Option<String>,
    },
    Queue {
        target: String,
        #[serde(default)]
        return_app: Option<String>,
        #[serde(default, alias = "return_to_ivr")]
        return_target: Option<String>,
    },
    Menu {
        menu: String,
    },
    Voicemail {
        target: String,
    },
    Play {
        prompt: String,
        #[serde(default)]
        data: Option<String>,
    },
    Repeat,
    Hangup {
        #[serde(default)]
        prompt: Option<String>,
    },
    CollectExtension {
        prompt: String,
        #[serde(default)]
        min_digits: Option<usize>,
        #[serde(default)]
        max_digits: Option<usize>,
        #[serde(default)]
        inter_digit_timeout_ms: Option<u64>,
    },
    Collect {
        variable: String,
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        min_digits: Option<usize>,
        #[serde(default)]
        max_digits: Option<usize>,
        #[serde(default)]
        end_key: Option<String>,
        #[serde(default)]
        inter_digit_timeout_ms: Option<u64>,
    },
    PlayAndHangup {
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        code: Option<u16>,
    },
    Back,
    /// Mid-flow HTTP call (acceptance §3.2.1.1 api row): the executor runs
    /// the request and hands the status/body back to the provider as an
    /// `api_response` event — branching on the body is the provider's job.
    /// (Wire counterpart of `EntryAction::Api`; without it an HTTP step
    /// provider cannot express the node.)
    Api {
        url: String,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        timeout: Option<u64>,
    },
}

impl WebhookResponse {
    pub fn into_entry_action(self) -> EntryAction {
        match self {
            WebhookResponse::Transfer {
                target,
                return_app,
                return_target,
            } => EntryAction::Transfer {
                target,
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app,
                return_target,
            },
            WebhookResponse::Queue {
                target,
                return_app,
                return_target,
            } => EntryAction::Queue {
                target,
                params: HashMap::new(),
                return_app,
                return_target,
            },
            WebhookResponse::Menu { menu } => EntryAction::Menu { menu },
            WebhookResponse::Voicemail { target } => EntryAction::Voicemail { target },
            WebhookResponse::Play { prompt, .. } => EntryAction::Play {
                prompt,
                prompt_text: None,
                prompt_voice: None,
                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            WebhookResponse::Repeat => EntryAction::Repeat,
            WebhookResponse::Hangup { prompt } => EntryAction::Hangup {
                prompt,
                prompt_text: None,
                prompt_voice: None,
                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            WebhookResponse::CollectExtension {
                prompt,
                min_digits,
                max_digits,
                inter_digit_timeout_ms,
            } => EntryAction::CollectExtension {
                prompt,
                prompt_text: None,
                prompt_voice: None,
                // Preserve the pre-existing webhook contract: missing
                // min/max fall back to the legacy 3/4 defaults individually.
                min_digits: Some(min_digits.unwrap_or_else(default_min_digits)),
                max_digits: Some(max_digits.unwrap_or_else(default_max_digits)),
                end_key: None,
                invalid_prompt: None,
                invalid_text: None,
                invalid_voice: None,
                max_attempts: None,
                inter_digit_timeout_ms: inter_digit_timeout_ms
                    .unwrap_or_else(default_inter_digit_timeout_ms),
            },
            WebhookResponse::Collect {
                variable,
                prompt,
                min_digits,
                max_digits,
                end_key,
                inter_digit_timeout_ms,
            } => EntryAction::Collect {
                variable,
                prompt,
                prompt_text: None,
                prompt_voice: None,
                min_digits: min_digits.unwrap_or_else(default_min_digits),
                max_digits: max_digits.unwrap_or_else(default_max_digits),
                end_key,
                inter_digit_timeout_ms: inter_digit_timeout_ms
                    .unwrap_or_else(default_inter_digit_timeout_ms),
            },
            WebhookResponse::PlayAndHangup { prompt, code } => EntryAction::PlayAndHangup {
                prompt,
                prompt_text: None,
                prompt_voice: None,
                code,
                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            WebhookResponse::Back => EntryAction::Back,
            WebhookResponse::Api {
                url,
                method,
                timeout,
            } => EntryAction::Api {
                url,
                method,
                headers: HashMap::new(),
                variables: None,
                timeout: timeout.unwrap_or_else(default_webhook_timeout),
                get_dynamic_tree: None,
            },
        }
    }
}

impl IvrDefinition {
    pub fn get_menu(&self, key: &str) -> Option<&MenuNode> {
        if key == "root" {
            self.root.as_ref()
        } else {
            self.menus.get(key)
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.is_step_mode() {
            return self
                .provider
                .as_ref()
                .ok_or_else(|| "step IVR requires a provider".to_string())?
                .validate_address();
        }
        if let Some(ref root) = self.root {
            Self::validate_menu_refs(root, "root", &self.menus)?;
        }
        for (key, menu) in &self.menus {
            Self::validate_menu_refs(menu, key, &self.menus)?;
        }
        Ok(())
    }

    fn validate_menu_refs(
        menu: &MenuNode,
        menu_key: &str,
        menus: &HashMap<String, MenuNode>,
    ) -> Result<(), String> {
        // A menu that never waits for input is a pure trampoline: without a
        // timeout_action there is nothing to execute and no way to leave it.
        if menu.timeout_ms.is_none() && menu.timeout_action.is_none() {
            return Err(format!(
                "menu '{}' has no DTMF wait (timeout_ms absent or 0) but no \
                 timeout_action to execute — the menu would dead-end",
                menu_key
            ));
        }
        for entry in &menu.entries {
            Self::validate_action(
                &entry.action,
                &format!("menu '{}' entry key '{}'", menu_key, entry.key),
            )?;
            if let EntryAction::Menu { menu: ref target } = entry.action
                && target != "root"
                && !menus.contains_key(target)
            {
                return Err(format!(
                    "menu '{}' entry key '{}' references unknown menu '{}'",
                    menu_key, entry.key, target
                ));
            }
        }
        if let Some(action) = &menu.timeout_action {
            Self::validate_action(action, &format!("menu '{}' timeout_action", menu_key))?;
        }
        if let Some(action) = &menu.max_retries_action {
            Self::validate_action(action, &format!("menu '{}' max_retries_action", menu_key))?;
        }
        if let Some(action) = &menu.unknown_key_action {
            Self::validate_action(action, &format!("menu '{}' unknown_key_action", menu_key))?;
        }
        if let Some(EntryAction::Menu { menu: ref target }) = menu.timeout_action
            && target != "root"
            && !menus.contains_key(target)
        {
            return Err(format!(
                "menu '{}' timeout_action references unknown menu '{}'",
                menu_key, target
            ));
        }
        if let Some(EntryAction::Menu { menu: ref target }) = menu.max_retries_action {
            if target != "root" && !menus.contains_key(target) {
                return Err(format!(
                    "menu '{}' max_retries_action references unknown menu '{}'",
                    menu_key, target
                ));
            }
        }
        Ok(())
    }

    /// Validate action-level configuration (currently `collect_extension`
    /// digit-count policy and retry bounds).
    fn validate_action(action: &EntryAction, location: &str) -> Result<(), String> {
        if let EntryAction::CollectExtension {
            min_digits,
            max_digits,
            max_attempts,
            ..
        } = action
        {
            DigitCountPolicy::from_fields(*min_digits, *max_digits)
                .map_err(|err| format!("{location}: {err}"))?;
            if let Some(attempts) = max_attempts
                && *attempts == 0
            {
                return Err(format!(
                    "{location}: collect_extension max_attempts must be >= 1"
                ));
            }
        }
        Ok(())
    }
}

fn default_timeout_ms() -> u64 {
    5000
}

/// `MenuNode.timeout_ms` field default: the usual 5 s DTMF wait (as `Some`).
fn default_menu_timeout_ms() -> Option<u64> {
    Some(5000)
}

/// `timeout_ms = 0` (TOML/JSON) normalizes to `None` — "never wait for DTMF,
/// execute `timeout_action` immediately". Absent keeps the 5000 ms default.
fn deserialize_menu_timeout_ms<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<u64>::deserialize(deserializer)?;
    Ok(raw.filter(|ms| *ms > 0))
}
fn default_max_retries() -> u32 {
    3
}
fn is_false(value: &bool) -> bool {
    !*value
}
fn default_min_digits() -> usize {
    3
}
fn default_max_digits() -> usize {
    4
}
fn default_inter_digit_timeout_ms() -> u64 {
    3000
}
fn default_webhook_timeout() -> u64 {
    10
}
fn default_phone_digits() -> usize {
    11
}
const MAX_INPUT_PHONE_TIMEOUT_MS: u64 = 300_000;
const MAX_INPUT_PHONE_INTER_DIGIT_TIMEOUT_MS: u64 = 60_000;

fn default_input_phone_timeout_ms() -> u64 {
    10_000
}
fn default_input_phone_inter_digit_timeout_ms() -> u64 {
    3_000
}
fn default_input_phone_terminator() -> String {
    "#".to_string()
}

fn deserialize_input_phone_timeout_ms<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bounded_u64(
        deserializer,
        MAX_INPUT_PHONE_TIMEOUT_MS,
        "input_phone timeout_ms",
    )
}

fn deserialize_input_phone_inter_digit_timeout_ms<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bounded_u64(
        deserializer,
        MAX_INPUT_PHONE_INTER_DIGIT_TIMEOUT_MS,
        "input_phone inter_digit_timeout_ms",
    )
}

fn deserialize_bounded_u64<'de, D>(deserializer: D, max: u64, field: &str) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = u64::deserialize(deserializer)?;
    if (1..=max).contains(&value) {
        Ok(value)
    } else {
        Err(D::Error::custom(format!(
            "{field} must be between 1 and {max}"
        )))
    }
}

fn deserialize_input_phone_terminator<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    let mut chars = value.chars();
    let Some(terminator) = chars.next() else {
        return Err(D::Error::custom("input_phone terminator must not be empty"));
    };
    if chars.next().is_some() || !matches!(terminator, '0'..='9' | '*' | '#' | 'A'..='D') {
        return Err(D::Error::custom(
            "input_phone terminator must be one DTMF character",
        ));
    }
    Ok(value)
}

impl EntryAction {
    pub fn is_dtmf_menu(&self) -> bool {
        matches!(self, EntryAction::DtmfMenu { .. })
    }

    pub fn is_interruptible(&self) -> bool {
        matches!(
            self,
            EntryAction::Prompt {
                interruptible: true,
                ..
            }
        )
    }

    /// Node-configured post-playback hold (`delay_after_ms`) for the
    /// playback-capable variants; 0 for everything else.
    pub fn delay_after_ms(&self) -> u64 {
        match self {
            EntryAction::Play { delay_after_ms, .. }
            | EntryAction::Hangup { delay_after_ms, .. }
            | EntryAction::PlayAndHangup { delay_after_ms, .. }
            | EntryAction::Prompt { delay_after_ms, .. } => *delay_after_ms,
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_address_requires_one_present_non_empty_field() {
        let cases = [
            (None, None, false),
            (Some(""), None, false),
            (Some("   "), None, false),
            (None, Some(""), false),
            (None, Some("   "), false),
            (Some("https://provider.example.test/ivr/step"), None, true),
            (None, Some("example-step"), true),
            (
                Some("https://provider.example.test/ivr/step"),
                Some(""),
                false,
            ),
            (Some(""), Some("example-step"), false),
            (
                Some("https://provider.example.test/ivr/step"),
                Some("example-step"),
                false,
            ),
        ];

        for (url, endpoint, expected_valid) in cases {
            let provider = IvrProviderConfig {
                url: url.map(str::to_string),
                endpoint: endpoint.map(str::to_string),
                headers: HashMap::new(),
                max_retries: default_provider_retries(),
                retry_delay_ms: default_provider_delay(),
                timeout_secs: default_provider_timeout(),
                fallback_action: None,
                resume_event_mode: None,
            };
            assert_eq!(
                provider.validate_address().is_ok(),
                expected_valid,
                "unexpected validation result for url={url:?}, endpoint={endpoint:?}"
            );
        }
    }

    #[test]
    fn test_parse_basic_ivr_toml() {
        let toml_str = r##"
[ivr]
name = "main"
description = "main menu"
lang = "zh"

[ivr.root]
greeting = "sounds/ivr/welcome.wav"
timeout_ms = 5000
max_retries = 3
invalid_prompt = "sounds/ivr/invalid.wav"
timeout_action = { type = "repeat" }
max_retries_action = { type = "transfer", target = "operator" }

[[ivr.root.entries]]
key = "1"
label = "Sales"
action = { type = "menu", menu = "sales" }

[[ivr.root.entries]]
key = "2"
label = "Support"
action = { type = "menu", menu = "support" }

[ivr.menus.sales]
greeting = "sounds/ivr/sales_menu.wav"
timeout_ms = 5000
max_retries = 2
timeout_action = { type = "transfer", target = "2000" }

[[ivr.menus.sales.entries]]
key = "1"
label = "East"
action = { type = "transfer", target = "2001" }

[[ivr.menus.sales.entries]]
key = "2"
label = "South"
action = { type = "transfer", target = "2002" }

[[ivr.menus.sales.entries]]
key = "9"
label = "Back"
action = { type = "menu", menu = "root" }

[ivr.menus.support]
greeting = "sounds/ivr/support_menu.wav"
timeout_ms = 5000
max_retries = 3

[[ivr.menus.support.entries]]
key = "0"
label = "Back"
action = { type = "menu", menu = "root" }
"##;
        let config: IvrFileConfig = toml::from_str(toml_str).expect("parse TOML");
        let ivr = &config.ivr;
        assert_eq!(ivr.name, "main");
        let root = ivr.root.as_ref().expect("root menu");
        assert_eq!(root.greeting, "sounds/ivr/welcome.wav");
        assert_eq!(root.entries.len(), 2);
        assert_eq!(root.timeout_ms, Some(5000));
        assert_eq!(root.max_retries, 3);
        let sales = ivr.menus.get("sales").expect("sales menu");
        assert_eq!(sales.entries.len(), 3);
        ivr.validate().expect("validation should pass");
    }

    #[test]
    fn test_menu_timeout_ms_zero_normalizes_to_none() {
        // `timeout_ms = 0` means "never wait for DTMF" — the trampoline mode
        // used by the builtin post_call_csat / check_voicemail definitions.
        let toml_str = r#"
[ivr]
name = "trampoline"

[ivr.root]
timeout_ms = 0
timeout_action = { type = "start_app", app = "csat_survey" }
entries = []
"#;
        let config: IvrFileConfig = toml::from_str(toml_str).expect("parse TOML");
        let root = config.ivr.root.as_ref().expect("root menu");
        assert_eq!(root.timeout_ms, None);
        assert!(root.timeout_action.is_some());
        config.ivr.validate().expect("validation should pass");
    }

    #[test]
    fn test_menu_timeout_ms_absent_defaults_to_5000() {
        let toml_str = r#"
[ivr]
name = "classic"

[ivr.root]
greeting = "hello.wav"
entries = []
"#;
        let config: IvrFileConfig = toml::from_str(toml_str).expect("parse TOML");
        let root = config.ivr.root.as_ref().expect("root menu");
        assert_eq!(root.timeout_ms, Some(5000));
    }

    #[test]
    fn test_menu_timeout_none_without_timeout_action_fails_validation() {
        let def = IvrDefinition {
            name: "dead-end".into(),
            root: Some(MenuNode {
                timeout_ms: None,
                timeout_action: None,
                ..MenuNode::default()
            }),
            ..Default::default()
        };
        let err = def.validate().expect_err("must reject dead-end menu");
        assert!(err.contains("no DTMF wait"), "unexpected error: {err}");
    }

    #[test]
    fn test_menu_timeout_none_omitted_on_serialize() {
        // ivr_editor serializes definitions with toml::to_string — a raw None
        // would error there, hence skip_serializing_if.
        let def = IvrDefinition {
            name: "trampoline".into(),
            root: Some(MenuNode {
                timeout_ms: None,
                timeout_action: Some(EntryAction::Hangup {
                    prompt: None,
                    prompt_text: None,
                    prompt_voice: None,
                    delay_before_ms: 0,
                    delay_after_ms: 0,
                }),
                ..MenuNode::default()
            }),
            ..Default::default()
        };
        let rendered = toml::to_string_pretty(&IvrFileConfig { ivr: def }).expect("serialize TOML");
        assert!(
            !rendered.contains("timeout_ms"),
            "None must be omitted: {rendered}"
        );
    }

    #[test]
    fn test_action_node_serialize_roundtrip() {
        let node = ActionNode::with_next(
            EntryAction::Prompt {
                file: Some("welcome.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: true,
                tts_api_url: None,
                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );
        let json = serde_json::to_value(&node).unwrap();
        assert_eq!(json["type"], "prompt");
        assert_eq!(json["file"], "welcome.wav");
        assert_eq!(json["interruptible"], true);
        assert!(json.get("next").is_some());
        assert_eq!(json["next"]["type"], "transfer");
        assert_eq!(json["next"]["target"], "2001");
    }

    #[test]
    fn test_action_node_deserialize_prompt_chain() {
        let json = serde_json::json!({
            "type": "prompt",
            "file": "welcome.wav",
            "interruptible": true,
            "next": {
                "type": "transfer",
                "target": "2001",
                "headers": {
                    "Vendor-Route-Metadata": "workflow=example"
                }
            }
        });
        let node: ActionNode = serde_json::from_value(json).unwrap();
        match &node.action {
            EntryAction::Prompt {
                file,
                interruptible,
                ..
            } => {
                assert_eq!(file.as_deref(), Some("welcome.wav"));
                assert_eq!(*interruptible, true);
            }
            _ => panic!("expected Prompt"),
        }
        let next = node.next.expect("expected next");
        match &next.action {
            EntryAction::Transfer {
                target, headers, ..
            } => {
                assert_eq!(target, "2001");
                assert_eq!(headers["Vendor-Route-Metadata"], "workflow=example");
            }
            _ => panic!("expected Transfer"),
        }
    }

    #[test]
    fn test_action_node_no_next() {
        let json = serde_json::json!({
            "type": "hangup",
            "prompt": "goodbye.wav"
        });
        let node: ActionNode = serde_json::from_value(json).unwrap();
        assert!(node.next.is_none());
        match &node.action {
            EntryAction::Hangup { prompt, .. } => {
                assert_eq!(prompt.as_deref(), Some("goodbye.wav"))
            }
            _ => panic!("expected Hangup"),
        }
    }

    #[test]
    fn test_dtmf_menu_serialize() {
        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries: HashMap::from([
                (
                    "1".into(),
                    ActionNode::new(EntryAction::Transfer {
                        target: "2001".into(),
                        headers: HashMap::new(),
                        params: HashMap::new(),
                        return_app: None,
                        return_target: None,
                    }),
                ),
                (
                    "2".into(),
                    ActionNode::new(EntryAction::Queue {
                        target: "support".into(),
                        params: HashMap::new(),
                        return_app: None,
                        return_target: None,
                    }),
                ),
            ]),
            timeout_action: Some(Box::new(ActionNode::new(EntryAction::Repeat))),
            invalid_action: Some(Box::new(ActionNode::new(EntryAction::Repeat))),
            greeting_api_url: None,
        });
        let json = serde_json::to_value(&menu).unwrap();
        assert_eq!(json["type"], "dtmf_menu");
        assert_eq!(json["greeting"], "menu.wav");
        assert_eq!(json["entries"]["1"]["type"], "transfer");
        assert_eq!(json["timeout_action"]["type"], "repeat");
    }

    #[test]
    fn test_bridge_serialize() {
        let node = ActionNode::new(EntryAction::Bridge {
            create_room_uri: "https://voip.example.com/rooms".into(),
            headers: HashMap::from([("Authorization".into(), "Bearer token123".into())]),
            timeout_ms: Some(30000),
            return_app: None,
            return_target: None,
            success: None,
            failure: None,
        });
        let json = serde_json::to_value(&node).unwrap();
        assert_eq!(json["type"], "bridge");
        assert_eq!(json["create_room_uri"], "https://voip.example.com/rooms");
        assert_eq!(json["headers"]["Authorization"], "Bearer token123");
    }

    #[test]
    fn test_voip_bridge_alias_deserialize() {
        let json = r#"{"type":"voip_bridge","create_room_uri":"wss://voip.example.com/ws"}"#;
        let node: ActionNode = serde_json::from_str(json).unwrap();
        assert!(matches!(node.action, EntryAction::Bridge { .. }));
    }

    #[test]
    fn test_bridge_return_to_ivr_alias_deserialize() {
        // Legacy CCF contract: `return_to_ivr` maps onto `return_target`.
        let json = r#"{"type":"bridge","create_room_uri":"wss://voip.example.com/ws","return_to_ivr":"step-ivr"}"#;
        let node: ActionNode = serde_json::from_str(json).unwrap();
        match node.action {
            EntryAction::Bridge {
                return_app,
                return_target,
                ..
            } => {
                assert_eq!(return_app, None);
                assert_eq!(return_target.as_deref(), Some("step-ivr"));
            }
            other => panic!("expected Bridge, got {other:?}"),
        }
    }

    #[test]
    fn test_transfer_return_to_ivr_alias_deserialize() {
        let json = r#"{"type":"transfer","target":"1001","return_to_ivr":"step-ivr","wait_for_result":true}"#;
        let node: ActionNode = serde_json::from_str(json).unwrap();
        assert!(node.wait_for_result);
        match node.action {
            EntryAction::Transfer { return_target, .. } => {
                assert_eq!(return_target.as_deref(), Some("step-ivr"));
            }
            other => panic!("expected Transfer, got {other:?}"),
        }
    }

    #[test]
    fn test_queue_return_to_ivr_alias_deserialize() {
        let json = r#"{"type":"queue","target":"q1","return_to_ivr":"step-ivr"}"#;
        let node: ActionNode = serde_json::from_str(json).unwrap();
        match node.action {
            EntryAction::Queue { return_target, .. } => {
                assert_eq!(return_target.as_deref(), Some("step-ivr"));
            }
            other => panic!("expected Queue, got {other:?}"),
        }
    }

    #[test]
    fn test_all_entry_action_types_parse() {
        let toml_str = r#"
[ivr]
name = "all-actions"

[ivr.root]
greeting = "hello.wav"

[[ivr.root.entries]]
key = "1"
action = { type = "transfer", target = "1001" }

[[ivr.root.entries]]
key = "2"
action = { type = "queue", target = "q1" }

[[ivr.root.entries]]
key = "3"
action = { type = "voicemail", target = "1001" }

[[ivr.root.entries]]
key = "4"
action = { type = "play", prompt = "address.wav" }

[[ivr.root.entries]]
key = "5"
action = { type = "repeat" }

[[ivr.root.entries]]
key = "6"
action = { type = "hangup", prompt = "goodbye.wav" }

[[ivr.root.entries]]
key = "7"
action = { type = "collect_extension", prompt = "ext.wav" }

[[ivr.root.entries]]
key = "8"
action = { type = "webhook", url = "https://example.com/hook", method = "POST" }

[[ivr.root.entries]]
key = "9"
action = { type = "menu", menu = "sub" }

[ivr.menus.sub]
greeting = "sub.wav"

[[ivr.menus.sub.entries]]
key = "0"
action = { type = "menu", menu = "root" }
"#;
        let config: IvrFileConfig = toml::from_str(toml_str).expect("parse TOML");
        let root = config.ivr.root.as_ref().expect("root menu");
        assert_eq!(root.entries.len(), 9);
        config.ivr.validate().expect("all refs valid");
    }

    #[test]
    fn test_new_action_types_json() {
        // prompt
        let node: ActionNode =
            serde_json::from_str(r#"{"type":"prompt","file":"hello.wav","interruptible":true}"#)
                .unwrap();
        assert!(matches!(
            node.action,
            EntryAction::Prompt {
                interruptible: true,
                ..
            }
        ));

        // api
        let node: ActionNode = serde_json::from_str(
            r#"{"type":"api","url":"https://api.example.com","method":"POST"}"#,
        )
        .unwrap();
        assert!(
            matches!(node.action, EntryAction::Api { url, .. } if url == "https://api.example.com")
        );

        // dtmf_menu
        let node: ActionNode = serde_json::from_str(r#"{"type":"dtmf_menu","greeting":"m.wav","entries":{"1":{"type":"transfer","target":"2001"}}}"#).unwrap();
        assert!(matches!(node.action, EntryAction::DtmfMenu { entries, .. } if entries.len() == 1));

        // route_to_agent
        let node: ActionNode = serde_json::from_str(
            r#"{"type":"route_to_agent","target":"9200","skill_group_id":"sales"}"#,
        )
        .unwrap();
        assert!(
            matches!(node.action, EntryAction::RouteToAgent { target, skill_group_id, .. }
            if target == "9200" && skill_group_id.as_deref() == Some("sales"))
        );

        // jump_ivr
        let node: ActionNode = serde_json::from_str(
            r#"{"type":"jump_ivr","route_point":"39290","params":{"businessType":"7"}}"#,
        )
        .unwrap();
        assert!(
            matches!(node.action, EntryAction::JumpIvr { route_point, params, .. }
            if route_point == "39290" && params.get("businessType") == Some(&"7".into()))
        );

        // input_voice
        let node: ActionNode = serde_json::from_str(
            r#"{"type":"input_voice","scene":"order_scene","timeout_ms":8000}"#,
        )
        .unwrap();
        assert!(
            matches!(node.action, EntryAction::InputVoice { scene, .. } if scene == "order_scene")
        );

        // torecord
        let node: ActionNode =
            serde_json::from_str(r#"{"type":"torecord","prompt":"leave_msg.wav","beep":true}"#)
                .unwrap();
        assert!(matches!(
            node.action,
            EntryAction::Torecord { beep: true, .. }
        ));

        // record_start / record_stop
        let node: ActionNode =
            serde_json::from_str(r#"{"type":"record_start","segment_type":"ivr","id":"seg1"}"#)
                .unwrap();
        assert!(matches!(
            node.action,
            EntryAction::RecordStart {
                segment_type: Some(ref t),
                id: Some(ref i),
                ..
            } if t == "ivr" && i == "seg1"
        ));
        let node: ActionNode =
            serde_json::from_str(r#"{"type":"record_stop","reason":"before_transfer"}"#).unwrap();
        assert!(matches!(
            node.action,
            EntryAction::RecordStop {
                reason: Some(ref r)
            } if r == "before_transfer"
        ));

        // bridge (with legacy alias)
        let node: ActionNode = serde_json::from_str(r#"{"type":"bridge","create_room_uri":"https://voip.example.com/room","headers":{"Authorization":"Bearer x"}}"#).unwrap();
        assert!(
            matches!(node.action, EntryAction::Bridge { create_room_uri, headers, .. }
            if create_room_uri == "https://voip.example.com/room"
            && headers.get("Authorization") == Some(&"Bearer x".into()))
        );

        // collect_dtmf
        let node: ActionNode =
            serde_json::from_str(r#"{"type":"collect_dtmf","min_digits":1,"max_digits":4}"#)
                .unwrap();
        assert!(matches!(
            node.action,
            EntryAction::CollectDtmf { min_digits: 1, .. }
        ));

        // input_phone
        let node: ActionNode = serde_json::from_str(
            r##"{"type":"input_phone","prompt":"input_phone.wav","timeout_ms":25000,"inter_digit_timeout_ms":4000,"terminator":"#"}"##,
        )
        .unwrap();
        assert!(matches!(
            node.action,
            EntryAction::InputPhone {
                timeout_ms: 25_000,
                inter_digit_timeout_ms: 4_000,
                ref terminator,
                ..
            } if terminator == "#"
        ));
        for invalid in [
            r##"{"type":"input_phone","timeout_ms":0}"##,
            r##"{"type":"input_phone","inter_digit_timeout_ms":0}"##,
            r##"{"type":"input_phone","terminator":"X"}"##,
        ] {
            assert!(serde_json::from_str::<ActionNode>(invalid).is_err());
        }

        // start_app
        let node: ActionNode = serde_json::from_str(
            r#"{"type":"start_app","app":"check_voicemail","return_target":"main"}"#,
        )
        .unwrap();
        assert!(
            matches!(node.action, EntryAction::StartApp { app, return_target, .. }
            if app == "check_voicemail" && return_target.as_deref() == Some("main"))
        );

        let node: ActionNode = serde_json::from_str(r#"{"type":"exit"}"#).unwrap();
        assert!(matches!(node.action, EntryAction::Exit));
    }

    #[test]
    fn test_tree_mode_toml_parses_bridge_entry() {
        let toml_str = r#"
[ivr]
name = "bridge-tree"

[ivr.root]
greeting = "sounds/bridge.wav"
timeout_ms = 5000
max_retries = 1

[[ivr.root.entries]]
key = "1"
label = "Bridge"
action = { type = "bridge", create_room_uri = "wss://voip.example.com/ws", headers = { Authorization = "Bearer token" }, timeout_ms = 30000, return_app = "ivr", return_target = "bridge-tree" }
"#;
        let config: IvrFileConfig = toml::from_str(toml_str).expect("parse TOML");
        let root = config.ivr.root.as_ref().expect("root menu");
        assert_eq!(root.entries.len(), 1);
        let entry = &root.entries[0];
        match &entry.action {
            EntryAction::Bridge {
                create_room_uri,
                headers,
                timeout_ms,
                return_app: _,
                return_target,
                ..
            } => {
                assert_eq!(create_room_uri, "wss://voip.example.com/ws");
                assert_eq!(
                    headers.get("Authorization"),
                    Some(&"Bearer token".to_string())
                );
                assert_eq!(*timeout_ms, Some(30000));
                assert_eq!(return_target.as_deref(), Some("bridge-tree"));
            }
            other => panic!("expected Bridge action, got {other:?}"),
        }
    }

    #[test]
    fn test_playback_delay_fields_parse_and_default() {
        // Explicit delay fields are parsed from ms values.
        let toml_str = r##"
[ivr]
name = "delay-ivr"

[ivr.root]
greeting = "welcome.wav"
timeout_ms = 5000

[[ivr.root.entries]]
key = "1"
action = { type = "play_and_hangup", prompt = "goodbye.wav", delay_before_ms = 150, delay_after_ms = 500 }
"##;
        let config: IvrFileConfig = toml::from_str(toml_str).expect("parse TOML");
        let root = config.ivr.root.as_ref().expect("root menu");
        match &root.entries[0].action {
            EntryAction::PlayAndHangup {
                delay_before_ms,
                delay_after_ms,
                ..
            } => {
                assert_eq!(*delay_before_ms, 150);
                assert_eq!(*delay_after_ms, 500);
            }
            other => panic!("expected PlayAndHangup, got {other:?}"),
        }

        // Legacy configs without the fields default to 0 (fully compatible).
        let toml_str = r##"
[ivr]
name = "legacy-ivr"

[ivr.root]
greeting = "welcome.wav"

[[ivr.root.entries]]
key = "1"
action = { type = "prompt", file = "hello.wav" }
"##;
        let config: IvrFileConfig = toml::from_str(toml_str).expect("parse TOML");
        let root = config.ivr.root.as_ref().expect("root menu");
        match &root.entries[0].action {
            EntryAction::Prompt {
                delay_before_ms,
                delay_after_ms,
                file,
                ..
            } => {
                assert_eq!(file.as_deref(), Some("hello.wav"));
                assert_eq!(*delay_before_ms, 0);
                assert_eq!(*delay_after_ms, 0);
            }
            other => panic!("expected Prompt, got {other:?}"),
        }

        // delay_after_ms() accessor: playback variants expose it, others 0.
        let play = EntryAction::Play {
            prompt: "x.wav".into(),
            prompt_text: None,
            prompt_voice: None,
            delay_before_ms: 0,
            delay_after_ms: 700,
        };
        assert_eq!(play.delay_after_ms(), 700);
        let transfer = EntryAction::Transfer {
            target: "2000".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        };
        assert_eq!(transfer.delay_after_ms(), 0);
    }
}


#[cfg(test)]
mod business_hours_tests {
    use super::{BusinessHours, BusinessHoursSchedule};
    use chrono::{DateTime, Datelike, TimeZone, Utc};

    fn window(days: &[&str], start: &str, end: &str) -> BusinessHoursSchedule {
        BusinessHoursSchedule {
            days: days.iter().map(|d| d.to_string()).collect(),
            start: start.to_string(),
            end: end.to_string(),
        }
    }

    fn hours(tz: &str, schedules: Vec<BusinessHoursSchedule>) -> BusinessHours {
        BusinessHours {
            timezone: tz.to_string(),
            schedules,
            ..Default::default()
        }
    }

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap()
    }

    #[test]
    fn no_schedules_is_always_open() {
        let bh = hours("UTC", Vec::new());
        // A definition that only carries the editor's work_days form (no
        // schedules yet) stays open around the clock.
        for (d, h) in [(16, 3), (17, 12), (21, 23)] {
            assert!(bh.is_open_at(utc(2030, 6, d, h, 0, 0), "ivr-test"));
        }
    }

    #[test]
    fn weekday_windows_are_inclusive_and_evaluated_in_the_configured_timezone() {
        // Mon–Fri 09:00–18:00 in Shanghai.
        let bh = hours("Asia/Shanghai", vec![window(&["mon", "fri"], "09:00", "18:00")]);
        // 2030-06-17 is a Monday.
        // 01:30 UTC = 09:30 Shanghai → open. 01:00 UTC = 09:00 → open (inclusive).
        assert!(bh.is_open_at(utc(2030, 6, 17, 1, 30, 0), "ivr-test"));
        assert!(bh.is_open_at(utc(2030, 6, 17, 1, 0, 0), "ivr-test"));
        // 10:00 UTC = 18:00 Shanghai → the end instant is inside; 10:00:01 outside.
        assert!(bh.is_open_at(utc(2030, 6, 17, 10, 0, 0), "ivr-test"));
        assert!(!bh.is_open_at(utc(2030, 6, 17, 10, 0, 1), "ivr-test"));
        // 00:30 UTC = 08:30 Shanghai → closed. Saturday → closed.
        assert!(!bh.is_open_at(utc(2030, 6, 17, 0, 30, 0), "ivr-test"));
        assert!(!bh.is_open_at(utc(2030, 6, 22, 4, 0, 0), "ivr-test"), "2030-06-22 is a Saturday");
        // The same wall-clock time is open in Shanghai and closed in UTC.
        let utc_bh = hours("UTC", vec![window(&["mon", "fri"], "09:00", "18:00")]);
        assert!(!utc_bh.is_open_at(utc(2030, 6, 17, 1, 30, 0), "ivr-test"));
    }

    #[test]
    fn several_windows_union_and_bad_entries_are_skipped_with_a_warning() {
        // Morning and afternoon windows with a lunch gap, plus one broken entry.
        let bh = hours(
            "UTC",
            vec![
                window(&["mon"], "09:00", "12:00"),
                window(&["mon"], "13:00", "17:00"),
                window(&["mon"], "nine", "10:00"), // unparsable start → ignored
                window(&["mon"], "10:00", "5pm"),  // unparsable end → ignored
            ],
        );
        assert!(bh.is_open_at(utc(2030, 6, 17, 10, 0, 0), "ivr-test"));
        assert!(!bh.is_open_at(utc(2030, 6, 17, 12, 30, 0), "ivr-test"), "lunch gap");
        assert!(bh.is_open_at(utc(2030, 6, 17, 15, 0, 0), "ivr-test"));
        assert!(!bh.is_open_at(utc(2030, 6, 17, 17, 0, 1), "ivr-test"));
    }

    #[test]
    fn invalid_timezone_falls_back_to_utc_and_unknown_day_never_matches() {
        let bh = hours("Mars/Olympus", vec![window(&["mon"], "09:00", "17:00")]);
        // Evaluated as UTC.
        assert!(bh.is_open_at(utc(2030, 6, 17, 12, 0, 0), "ivr-test"));
        assert!(!bh.is_open_at(utc(2030, 6, 17, 20, 0, 0), "ivr-test"));
        // A window whose day list is unknown matches no day.
        let bh = hours("UTC", vec![window(&["funday"], "00:00", "23:59")]);
        assert!(!bh.is_open_at(utc(2030, 6, 17, 12, 0, 0), "ivr-test"));
    }

    #[test]
    fn full_day_names_now_match_where_they_never_did_before() {
        // The IVR editor only ever writes the three-letter form; a hand-written
        // project using "Monday" used to be silently always closed.
        let bh = hours("UTC", vec![window(&["Monday", "SUNDAY"], "00:00", "23:59")]);
        assert!(bh.is_open_at(utc(2030, 6, 17, 12, 0, 0), "ivr-test"), "Monday");
        assert!(bh.is_open_at(utc(2030, 6, 23, 12, 0, 0), "ivr-test"), "Sunday");
        assert!(!bh.is_open_at(utc(2030, 6, 18, 12, 0, 0), "ivr-test"), "Tuesday");
        assert_eq!(utc(2030, 6, 17, 0, 0, 0).weekday(), chrono::Weekday::Mon);
    }
}

#[cfg(test)]
mod collect_extension_config_tests {
    use super::{
        DigitCountPolicy, EntryAction, IvrFileConfig, MAX_EXTENSION_DIGITS, WebhookResponse,
    };

    #[test]
    fn collect_extension_digit_policy_combinations() {
        // Neither set: legacy 3..=4 default.
        assert_eq!(
            DigitCountPolicy::from_fields(None, None).unwrap(),
            DigitCountPolicy { min: 3, max: 4 }
        );
        // Min(4) alone → exact 4.
        assert_eq!(
            DigitCountPolicy::from_fields(Some(4), None).unwrap(),
            DigitCountPolicy { min: 4, max: 4 }
        );
        // Max(4) alone → 1..=4.
        assert_eq!(
            DigitCountPolicy::from_fields(None, Some(4)).unwrap(),
            DigitCountPolicy { min: 1, max: 4 }
        );
        // Min(2) && Max(4) → range.
        let range = DigitCountPolicy::from_fields(Some(2), Some(4)).unwrap();
        assert_eq!(range, DigitCountPolicy { min: 2, max: 4 });
        assert!(!range.is_exact());
        assert!(!range.accepts(1));
        assert!(range.accepts(2));
        assert!(range.accepts(4));
        assert!(!range.accepts(5));
        // Min(4) && Max(4) → exact.
        let exact = DigitCountPolicy::from_fields(Some(4), Some(4)).unwrap();
        assert!(exact.is_exact());
        assert!(!exact.accepts(3));
        assert!(exact.accepts(4));
        // Invalid bounds.
        assert!(DigitCountPolicy::from_fields(Some(0), Some(4)).is_err());
        assert!(DigitCountPolicy::from_fields(Some(5), Some(4)).is_err());
        assert!(
            DigitCountPolicy::from_fields(None, Some(MAX_EXTENSION_DIGITS + 1)).is_err()
        );
    }

    #[test]
    fn collect_extension_config_parses_and_validates() {
        let toml_str = r#"
[ivr]
name = "direct-dial-test"

[ivr.root]
greeting = "sounds/welcome.wav"
timeout_ms = 5000

[ivr.root.unknown_key_action]
type = "collect_extension"
prompt = "sounds/enter-extension.wav"
min_digits = 2
max_digits = 4
end_key = "*"
invalid_prompt = "sounds/invalid-extension.wav"
max_attempts = 3
inter_digit_timeout_ms = 2500
"#;
        let config: IvrFileConfig = toml::from_str(toml_str).unwrap();
        assert!(config.ivr.validate().is_ok());
        let root = config.ivr.root.as_ref().unwrap();
        match root.unknown_key_action.as_ref().unwrap() {
            EntryAction::CollectExtension {
                min_digits,
                max_digits,
                end_key,
                invalid_prompt,
                max_attempts,
                inter_digit_timeout_ms,
                ..
            } => {
                assert_eq!(*min_digits, Some(2));
                assert_eq!(*max_digits, Some(4));
                assert_eq!(end_key.as_deref(), Some("*"));
                assert_eq!(
                    invalid_prompt.as_deref(),
                    Some("sounds/invalid-extension.wav")
                );
                assert_eq!(*max_attempts, Some(3));
                assert_eq!(*inter_digit_timeout_ms, 2500);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn collect_extension_invalid_policy_is_rejected_by_validate() {
        let toml_str = r#"
[ivr]
name = "bad-policy"

[ivr.root]
greeting = "sounds/welcome.wav"
timeout_ms = 5000

[ivr.root.unknown_key_action]
type = "collect_extension"
prompt = "sounds/enter-extension.wav"
min_digits = 5
max_digits = 2
"#;
        let config: IvrFileConfig = toml::from_str(toml_str).unwrap();
        let err = config.ivr.validate().unwrap_err();
        assert!(err.contains("min_digits"), "unexpected error: {err}");
    }

    #[test]
    fn webhook_collect_extension_keeps_legacy_defaults_for_missing_fields() {
        let response = WebhookResponse::CollectExtension {
            prompt: "sounds/enter-extension.wav".to_string(),
            min_digits: None,
            max_digits: None,
            inter_digit_timeout_ms: None,
        };
        match response.into_entry_action() {
            EntryAction::CollectExtension {
                min_digits,
                max_digits,
                inter_digit_timeout_ms,
                ..
            } => {
                assert_eq!(min_digits, Some(3));
                assert_eq!(max_digits, Some(4));
                assert_eq!(inter_digit_timeout_ms, 3000);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
}
