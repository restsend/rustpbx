//! Remote phonebook addon — serves the extension directory to desk phones.
//!
//! Desk phones do not learn names from SIP registrations; they fetch a
//! directory from a URL ("Remote Phonebook"). This addon renders the
//! extensions stored in RustPBX (plus optional static contacts) in the
//! formats the phones expect:
//!
//! | URL (default base `/phonebook`)          | Phones           |
//! |------------------------------------------|------------------|
//! | `/phonebook/yealink.xml`, `fanvil.xml`   | Yealink, Fanvil  |
//! | `/phonebook/snom.xml`                    | Snom             |
//! | `/phonebook/grandstream/phonebook.xml`   | Grandstream      |
//! | `/phonebook/phonebook.csv`               | import / others  |
//!
//! ## Access control
//!
//! The directory exposes names, so every request must authenticate:
//!
//! * **HTTP Basic** with an extension's SIP username and password
//!   (`sip_auth = true`, default). Phones already hold these credentials.
//! * **Static token** (`?token=…` or `/phonebook/t/<token>/yealink.xml`),
//!   accepted only from clients inside `allowed_ips`. Tokens shorter than
//!   16 characters are ignored.
//!
//! `allowed_ips` additionally restricts every request when set, and
//! `require_tls` refuses plain HTTP. Failed attempts feed the SIP ban list
//! (`[security]`), and banned addresses are refused here too.

use crate::addons::{Addon, AddonCategory, AuthAttempt, AuthAttemptOutcome};
use crate::app::AppState;
use crate::handler::middleware::clientaddr::ClientAddr;
use async_trait::async_trait;
use axum::{
    Router,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use ipnet::IpNet;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use std::net::IpAddr;
use std::sync::Arc;

pub mod config;
pub mod format;

pub use config::PhonebookConfig;
use format::{Entry, Format};

pub const ADDON_ID: &str = "phonebook";
const AUTH_METHOD: &str = "PHONEBOOK";

pub struct PhonebookAddon;

impl Default for PhonebookAddon {
    fn default() -> Self {
        Self::new()
    }
}

impl PhonebookAddon {
    pub fn new() -> Self {
        Self
    }
}

/// Everything a request needs, resolved once when the router is built.
struct Ctx {
    state: AppState,
    config: PhonebookConfig,
    networks: Vec<IpNet>,
    tokens: Vec<String>,
}

#[async_trait]
impl Addon for PhonebookAddon {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn id(&self) -> &'static str {
        ADDON_ID
    }

    fn name(&self) -> &'static str {
        "Phonebook"
    }

    fn description(&self) -> &'static str {
        "Remote phonebook (XML/CSV) of all extensions for Yealink, Fanvil, Snom and Grandstream desk phones."
    }

    fn category(&self) -> AddonCategory {
        AddonCategory::Community
    }

    fn has_console_pages(&self) -> bool {
        false
    }

    async fn initialize(&self, _state: AppState) -> anyhow::Result<()> {
        Ok(())
    }

    fn router(&self, state: AppState) -> Option<Router> {
        let config = match PhonebookConfig::from_toml(state.addon_config(ADDON_ID)) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "invalid [addons.phonebook] section, phonebook disabled");
                return None;
            }
        };
        let (networks, invalid) = config.parsed_networks();
        for entry in &invalid {
            tracing::warn!(entry, "phonebook: ignoring invalid allowed_ips entry");
        }
        let mut tokens = config.usable_tokens();
        if tokens.len() < config.tokens.len() {
            tracing::warn!(
                min_len = config::MIN_TOKEN_LEN,
                "phonebook: ignoring tokens shorter than the minimum length"
            );
        }
        if !tokens.is_empty() && networks.is_empty() {
            tracing::warn!("phonebook: tokens need allowed_ips; token access is disabled");
            tokens.clear();
        }
        if !config.sip_auth && tokens.is_empty() {
            tracing::warn!(
                "phonebook: neither sip_auth nor usable tokens; every request is refused"
            );
        }
        let base = config.base_path();
        tracing::info!(path = %base, sip_auth = config.sip_auth, tokens = tokens.len(), acl = networks.len(), "phonebook ready");

        let ctx = Arc::new(Ctx {
            state,
            config,
            networks,
            tokens,
        });
        Some(
            Router::new()
                .route(&format!("{base}/{{*rest}}"), get(phonebook_handler))
                .with_state(ctx),
        )
    }
}

/// How a request proved it may read the directory.
#[derive(Debug, PartialEq, Eq)]
enum Access {
    Granted,
    /// No credentials: answer 401 with a Basic challenge, count nothing.
    Challenge,
    /// Wrong credentials: count towards the ban threshold.
    Denied {
        username: String,
    },
}

async fn phonebook_handler(
    State(ctx): State<Arc<Ctx>>,
    client: ClientAddr,
    Path(rest): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let ip = client.ip();
    let bans = ctx.state.sip_server().inner.bans.clone();

    if bans.as_ref().is_some_and(|b| b.is_banned(&ip)) {
        tracing::warn!(%ip, "phonebook request from banned source");
        return StatusCode::FORBIDDEN.into_response();
    }
    if ctx.config.require_tls && !client.is_secure {
        return (StatusCode::FORBIDDEN, "HTTPS required").into_response();
    }
    let in_acl = ctx.networks.iter().any(|n| n.contains(&ip));
    if !ctx.networks.is_empty() && !in_acl {
        tracing::warn!(%ip, "phonebook request outside allowed_ips");
        return StatusCode::FORBIDDEN.into_response();
    }

    let (path_token, file) = split_token(&rest);
    let token = path_token.or_else(|| query_token(query.as_deref()));

    let access = match token {
        Some(token) => check_token(&ctx.tokens, in_acl, &token),
        None => check_basic(&ctx, &headers, ip).await,
    };
    match access {
        Access::Granted => {}
        Access::Challenge => return challenge(),
        Access::Denied { username } => {
            report_failure(bans.as_deref(), ip, &username).await;
            return challenge();
        }
    }

    let Some(format) = Format::from_file(file) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let entries = match load_entries(&ctx).await {
        Ok(e) => e,
        Err(e) => {
            tracing::error!(error = %e, "phonebook: loading extensions failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let body = format.render(&ctx.config.title, &entries);
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(format.content_type()),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response()
}

/// Split an optional `t/<token>/` prefix off the request path.
fn split_token(rest: &str) -> (Option<String>, &str) {
    if let Some(after) = rest.strip_prefix("t/")
        && let Some((token, file)) = after.split_once('/')
    {
        return (Some(token.to_string()), file);
    }
    (None, rest)
}

fn query_token(query: Option<&str>) -> Option<String> {
    url::form_urlencoded::parse(query?.as_bytes())
        .find(|(k, _)| k == "token")
        .map(|(_, v)| v.into_owned())
}

fn check_token(tokens: &[String], in_acl: bool, presented: &str) -> Access {
    // `tokens` is already empty when no ACL is configured; `in_acl` guards
    // the case anyway so a token never works from outside allowed_ips.
    let ok = in_acl
        && tokens
            .iter()
            .any(|t| constant_time_eq(t.as_bytes(), presented.as_bytes()));
    if ok {
        Access::Granted
    } else {
        Access::Denied {
            username: "<token>".to_string(),
        }
    }
}

async fn check_basic(ctx: &Ctx, headers: &HeaderMap, ip: IpAddr) -> Access {
    if !ctx.config.sip_auth {
        return Access::Challenge;
    }
    let Some((username, password)) = basic_credentials(headers) else {
        return Access::Challenge;
    };
    let user = ctx
        .state
        .sip_server()
        .inner
        .user_backend
        .get_user(&username, None, None)
        .await;
    let (granted, outcome) = match user {
        Ok(Some(user)) if !user.enabled => (false, AuthAttemptOutcome::Disabled),
        Ok(Some(user)) => match user.password.as_deref() {
            Some(stored) if constant_time_eq(stored.as_bytes(), password.as_bytes()) => {
                (true, AuthAttemptOutcome::Success)
            }
            _ => (false, AuthAttemptOutcome::BadCredentials),
        },
        Ok(None) => (false, AuthAttemptOutcome::UnknownUser),
        Err(e) => {
            tracing::warn!(error = %e, "phonebook: user lookup failed");
            (false, AuthAttemptOutcome::BadCredentials)
        }
    };
    ctx.state
        .addon_registry
        .dispatch_auth_attempt(&AuthAttempt {
            username: username.clone(),
            realm: None,
            method: AUTH_METHOD.to_string(),
            source: Some(ip.to_string()),
            outcome,
        });
    if granted {
        Access::Granted
    } else {
        Access::Denied { username }
    }
}

fn basic_credentials(headers: &HeaderMap) -> Option<(String, String)> {
    use base64::Engine as _;
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = value.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let (user, pass) = decoded.split_once(':')?;
    if user.is_empty() {
        return None;
    }
    Some((user.to_string(), pass.to_string()))
}

async fn report_failure(bans: Option<&crate::security::BanStore>, ip: IpAddr, username: &str) {
    tracing::warn!(%ip, username, "phonebook authentication failed");
    if let Some(bans) = bans {
        bans.record_auth_failure(ip, username, AUTH_METHOD).await;
    }
}

fn challenge() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"Phonebook\", charset=\"UTF-8\""),
        )],
    )
        .into_response()
}

/// Compare secrets without an early exit on the first differing byte.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u8 | u8::from(a.len() != b.len());
    for (i, x) in a.iter().enumerate() {
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
}

async fn load_entries(ctx: &Ctx) -> anyhow::Result<Vec<Entry>> {
    use crate::models::extension;
    let mut query = extension::Entity::find();
    if !ctx.config.include_disabled {
        query = query.filter(extension::Column::LoginDisabled.eq(false));
    }
    let rows = query.all(ctx.state.db()).await?;
    let mut entries: Vec<Entry> = rows
        .into_iter()
        .map(|row| Entry {
            name: row
                .display_name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| row.extension.clone()),
            number: row.extension,
        })
        .collect();
    entries.extend(ctx.config.contacts.iter().map(|c| Entry {
        name: c.name.clone(),
        number: c.number.clone(),
    }));
    entries.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.number.cmp(&b.number))
    });
    Ok(entries)
}

#[cfg(test)]
mod tests;
