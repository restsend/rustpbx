use crate::config::Config;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RwiTokenConfig {
    pub token: String,
    pub scopes: Vec<String>,
    /// What the token is for. Surfaced as the audit actor for actions taken
    /// over this token's RWI connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RwiConfig {
    #[serde(default = "default_rwi_max_connections")]
    pub max_connections: usize,
    #[serde(default = "default_rwi_max_calls_per_connection")]
    pub max_calls_per_connection: usize,
    #[serde(default = "default_orphan_hold_secs")]
    pub orphan_hold_secs: u32,
    #[serde(default = "default_originate_rate_limit")]
    pub originate_rate_limit: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tokens: Vec<RwiTokenConfig>,
}

impl Default for RwiConfig {
    fn default() -> Self {
        Self {
            max_connections: default_rwi_max_connections(),
            max_calls_per_connection: default_rwi_max_calls_per_connection(),
            orphan_hold_secs: default_orphan_hold_secs(),
            originate_rate_limit: default_originate_rate_limit(),
            tokens: Vec::new(),
        }
    }
}

fn default_rwi_max_connections() -> usize {
    2000
}

fn default_rwi_max_calls_per_connection() -> usize {
    200
}

fn default_orphan_hold_secs() -> u32 {
    30
}

fn default_originate_rate_limit() -> usize {
    10
}

impl RwiConfig {
    pub fn from_config(config: &Config) -> Option<&Self> {
        config.rwi.as_ref()
    }
}

/// Typed RWI authorization scope parsed from token configuration strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RwiScope {
    All,
    Session,
    Call,
    Media,
    Record,
    Queue,
    Conference,
    Supervisor,
    Message,
}

impl RwiScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "*",
            Self::Session => "session.control",
            Self::Call => "call.control",
            Self::Media => "media.control",
            Self::Record => "record.control",
            Self::Queue => "queue.control",
            Self::Conference => "conference.control",
            Self::Supervisor => "supervisor.control",
            Self::Message => "message.send",
        }
    }

    /// Parse a configured scope string (dotted, namespace prefix, wildcard, or alias).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "*" => Some(Self::All),
            "session" | "session.*" | "session.control" => Some(Self::Session),
            "call" | "call.*" | "call.control" => Some(Self::Call),
            "media" | "media.*" | "media.control" => Some(Self::Media),
            "record" | "record.*" | "record.control" | "recording" => Some(Self::Record),
            "queue" | "queue.*" | "queue.control" => Some(Self::Queue),
            "conference" | "conference.*" | "conference.control" => Some(Self::Conference),
            "supervisor" | "supervisor.*" | "supervisor.control" => Some(Self::Supervisor),
            "message" | "message.*" | "message.send" => Some(Self::Message),
            _ => None,
        }
    }

    /// Whether holding `self` grants access to a command requiring `required`.
    pub fn grants(self, required: Self) -> bool {
        self == Self::All || self == required
    }

    pub fn for_command(command: &crate::rwi::session::RwiCommandPayload) -> Self {
        use crate::rwi::session::RwiCommandPayload as P;
        match command {
            P::Subscribe { .. }
            | P::Unsubscribe { .. }
            | P::AttachCall { .. }
            | P::DetachCall { .. }
            | P::ListCalls
            | P::SessionResume { .. } => Self::Session,

            P::MediaPlay(_) | P::MediaStop { .. } => Self::Media,

            P::RecordStart(_)
            | P::RecordPause { .. }
            | P::RecordResume { .. }
            | P::RecordStop { .. } => Self::Record,

            P::QueueEnqueue(_)
            | P::QueueDequeue { .. }
            | P::QueueHold { .. }
            | P::QueueUnhold { .. }
            | P::QueueSetPriority { .. }
            | P::QueueAssignAgent { .. }
            | P::QueueRequeue { .. } => Self::Queue,

            P::ConferenceCreate(_)
            | P::ConferenceAdd { .. }
            | P::ConferenceRemove { .. }
            | P::ConferenceMute { .. }
            | P::ConferenceUnmute { .. }
            | P::ConferenceDestroy { .. }
            | P::ConferenceEnd { .. }
            | P::ConferenceMerge { .. }
            | P::ConferenceSeatReplace { .. } => Self::Conference,

            P::SupervisorListen { .. }
            | P::SupervisorWhisper { .. }
            | P::SupervisorBarge { .. }
            | P::SupervisorTakeover { .. }
            | P::SupervisorStop { .. } => Self::Supervisor,

            P::SipMessagePager { .. } => Self::Message,

            P::SetVar { .. }
            | P::GetVar { .. }
            | P::SetUserData { .. }
            | P::GetUserData { .. }
            | P::Originate(_)
            | P::Answer { .. }
            | P::AnswerDevice { .. }
            | P::Reject { .. }
            | P::Ring { .. }
            | P::Hangup { .. }
            | P::Bridge { .. }
            | P::Unbridge { .. }
            | P::Transfer { .. }
            | P::TransferReplace { .. }
            | P::TransferAttended { .. }
            | P::TransferComplete { .. }
            | P::TransferCancel { .. }
            | P::CallHold { .. }
            | P::CallUnhold { .. }
            | P::SetRingbackSource { .. }
            | P::CallSendDtmf { .. }
            | P::DtmfCollect(_)
            | P::SipMessage { .. }
            | P::SipNotify { .. }
            | P::SipOptionsPing { .. }
            | P::LegAdd { .. }
            | P::LegRemove { .. }
            | P::AppStart { .. }
            | P::AppStop { .. }
            | P::AppChain { .. }
            | P::CallResume { .. } => Self::Call,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RwiIdentity {
    pub token: String,
    pub scopes: Vec<String>,
    /// The token's configured description, when set.
    pub description: Option<String>,
}

impl RwiIdentity {
    /// Check whether this identity is authorized to execute `command`.
    ///
    /// Fail-closed: an empty `scopes` list grants no permissions, `"*"` grants
    /// all commands, and otherwise a matching [`RwiScope`] or exact action name
    /// must be present.
    pub fn authorize_command(
        &self,
        action: &str,
        command: &crate::rwi::session::RwiCommandPayload,
    ) -> Result<(), String> {
        let required = RwiScope::for_command(command);
        let allowed = self.scopes.iter().any(|raw| {
            let s = raw.trim();
            RwiScope::parse(s).is_some_and(|grant| grant.grants(required))
                || (!action.is_empty() && s == action)
        });
        if allowed {
            Ok(())
        } else {
            Err(format!("token lacks required scope '{}'", required.as_str()))
        }
    }
}

pub struct RwiAuth {
    tokens: HashMap<String, RwiTokenConfig>,
}

impl RwiAuth {
    pub fn new(config: &RwiConfig) -> Self {
        let tokens = config
            .tokens
            .iter()
            .map(|t| (t.token.clone(), t.clone()))
            .collect();

        Self { tokens }
    }

    pub fn validate_token(&self, token: &str) -> Option<RwiIdentity> {
        self.tokens.get(token).map(|t| RwiIdentity {
            token: t.token.clone(),
            scopes: t.scopes.clone(),
            description: t.description.clone(),
        })
    }
}

pub type RwiAuthRef = Arc<RwLock<RwiAuth>>;

/// Rebuild the RWI auth (tokens/contexts) from a freshly loaded config and
/// swap it into the existing live `RwiAuthRef`, so existing WebSocket auth
/// checks observe the new credentials immediately.
pub async fn reload_rwi_auth(auth: &RwiAuthRef, config: &Config) {
    if let Some(cfg) = RwiConfig::from_config(config) {
        *auth.write().await = RwiAuth::new(cfg);
    }
}

pub fn create_rwi_auth(config: &Config) -> Option<RwiAuthRef> {
    RwiConfig::from_config(config).map(|cfg| Arc::new(RwLock::new(RwiAuth::new(cfg))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_config() -> RwiConfig {
        RwiConfig {
            max_connections: 100,
            max_calls_per_connection: 50,
            orphan_hold_secs: 30,
            originate_rate_limit: 10,
            tokens: vec![
                RwiTokenConfig {
                    token: "token1".to_string(),
                    scopes: vec!["call.control".to_string()],
                    description: None,
                },
                RwiTokenConfig {
                    token: "token2".to_string(),
                    scopes: vec!["call.control".to_string(), "supervisor.control".to_string()],
                    description: Some("ops console".into()),
                },
            ],
        }
    }

    #[test]
    fn test_rwi_auth_validate_token_valid() {
        let config = create_test_config();
        let auth = RwiAuth::new(&config);

        let identity = auth.validate_token("token1");
        assert!(identity.is_some());
        let identity = identity.unwrap();
        assert_eq!(identity.token, "token1");
        assert_eq!(identity.scopes, vec!["call.control"]);
        assert_eq!(identity.description, None);
    }

    #[test]
    fn token_description_carries_into_the_identity() {
        let config = create_test_config();
        let auth = RwiAuth::new(&config);
        let identity = auth.validate_token("token2").expect("token2 validates");
        assert_eq!(
            identity.description.as_deref(),
            Some("ops console"),
            "the token description becomes the audit actor"
        );
    }

    #[test]
    fn test_rwi_auth_validate_token_invalid() {
        let config = create_test_config();
        let auth = RwiAuth::new(&config);

        let identity = auth.validate_token("invalid-token");
        assert!(identity.is_none());
    }

    #[test]
    fn test_rwi_config_defaults() {
        let config = RwiConfig::default();
        assert_eq!(config.max_connections, 2000);
        assert_eq!(config.max_calls_per_connection, 200);
        assert_eq!(config.orphan_hold_secs, 30);
        assert_eq!(config.originate_rate_limit, 10);
        assert!(config.tokens.is_empty());
    }

    #[test]
    fn test_rwi_scope_authorization_matrix() {
        use crate::rwi::session::RwiCommandPayload;

        let pager = RwiCommandPayload::SipMessagePager {
            aor: "sip:1001@pbx.example.org".into(),
            contact: None,
            from: None,
            content_type: "text/plain".into(),
            body: "hi".into(),
            timeout_ms: None,
        };
        let answer = RwiCommandPayload::Answer {
            call_id: "c1".into(),
        };
        let listen = RwiCommandPayload::SupervisorListen {
            supervisor_call_id: "s1".into(),
            target_call_id: "c1".into(),
        };
        let list_calls = RwiCommandPayload::ListCalls;

        // Empty scopes = no permissions (fail-closed); "*" grants all.
        let empty = RwiIdentity {
            token: "none".into(),
            scopes: vec![],
            description: None,
        };
        assert!(empty.authorize_command("sip.message.pager", &pager).is_err());
        assert!(empty.authorize_command("supervisor.listen", &listen).is_err());
        assert!(empty.authorize_command("call.answer", &answer).is_err());
        assert!(empty.authorize_command("session.list_calls", &list_calls).is_err());

        // In-dialog sip / sip.* must NOT grant out-of-dialog sip.message.pager
        let sip_only = RwiIdentity {
            token: "sip".into(),
            scopes: vec!["sip.*".into()],
            description: None,
        };
        assert!(sip_only.authorize_command("sip.message.pager", &pager).is_err());

        // Flat independent scopes: call.control allows call.*, NOT session/supervisor/pager
        let call_only = RwiIdentity {
            token: "call".into(),
            scopes: vec![RwiScope::Call.as_str().into()],
            description: None,
        };
        assert!(call_only.authorize_command("call.answer", &answer).is_ok());
        assert!(call_only.authorize_command("session.list_calls", &list_calls).is_err());
        assert!(call_only.authorize_command("supervisor.listen", &listen).is_err());
        assert!(call_only.authorize_command("sip.message.pager", &pager).is_err());

        // Combining multiple scopes: call + session + supervisor (still no pager)
        let prefix = RwiIdentity {
            token: "dev".into(),
            scopes: vec!["call".into(), "session".into(), "supervisor".into()],
            description: None,
        };
        assert!(prefix.authorize_command("call.answer", &answer).is_ok());
        assert!(prefix.authorize_command("session.list_calls", &list_calls).is_ok());
        assert!(prefix.authorize_command("supervisor.listen", &listen).is_ok());
        assert!(prefix.authorize_command("sip.message.pager", &pager).is_err());

        // Explicit message.send scope
        let msg_only = RwiIdentity {
            token: "msg".into(),
            scopes: vec![RwiScope::Message.as_str().into()],
            description: None,
        };
        assert!(msg_only.authorize_command("sip.message.pager", &pager).is_ok());
        assert!(msg_only.authorize_command("call.answer", &answer).is_err());

        // Wildcard "*"
        let admin = RwiIdentity {
            token: "admin".into(),
            scopes: vec!["*".into()],
            description: None,
        };
        assert!(admin.authorize_command("sip.message.pager", &pager).is_ok());
        assert!(admin.authorize_command("supervisor.listen", &listen).is_ok());
    }
}
