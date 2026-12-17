use anyhow::Result;
use async_trait::async_trait;
use rsipstack::sip::Header;
use tracing::{info, warn};

use crate::call::{TransactionCookie, user::SipUser};
use crate::proxy::auth::{AuthBackend, AuthError};
use crate::proxy::user::UserBackend;

use super::jwt_validator::JwtValidator;

/// The standard SIP carrier for the JWT: `Authorization: Bearer <token>`
/// (RFC 6750 scheme on the SIP `Authorization` header field). SIP has no
/// standard JWT auth scheme, so the Bearer scheme on the standard
/// Authorization field is the protocol-red-line-approved carrier; the
/// legacy `X-Auth-Token` header (name operator-configurable via
/// `[proxy.jwt_auth].sip_header_name`) is dual-read with a warning for one
/// release window and then removed.
pub(crate) const JWT_BEARER_PREFIX: &str = "bearer ";

pub struct JwtAuthBackend {
    validator: JwtValidator,
    user_backend: Option<Box<dyn UserBackend>>,
    sip_header_name: String,
}

impl JwtAuthBackend {
    pub fn new(
        validator: JwtValidator,
        user_backend: Option<Box<dyn UserBackend>>,
        sip_header_name: String,
    ) -> Self {
        Self {
            validator,
            user_backend,
            sip_header_name,
        }
    }
}

/// Extract the JWT from a request: the standard `Authorization: Bearer`
/// scheme first (several SIP stacks allow multiple Authorization headers and
/// the digest challenge/response rides the same field — only the Bearer
/// scheme is consumed here), then the legacy configured header (warns).
pub(crate) fn extract_sip_jwt<'a>(
    headers: impl IntoIterator<Item = &'a Header>,
    legacy_header_name: &str,
) -> Option<(String, &'static str)> {
    let headers: Vec<&Header> = headers.into_iter().collect();
    // 1. Standard: `Authorization: Bearer <token>`.
    for header in &headers {
        let value = match header {
            Header::Authorization(auth) => auth.value(),
            Header::Other(name, value) if name.eq_ignore_ascii_case("Authorization") => value,
            _ => continue,
        };
        if value.len() > JWT_BEARER_PREFIX.len()
            && value[..JWT_BEARER_PREFIX.len()].eq_ignore_ascii_case(JWT_BEARER_PREFIX)
        {
            return Some((
                value[JWT_BEARER_PREFIX.len()..].trim().to_string(),
                "authorization-bearer",
            ));
        }
    }
    // 2. Legacy configured header (one release window, then removed).
    let legacy = headers.iter().find_map(|h| {
        if let Header::Other(name, val) = h {
            name.eq_ignore_ascii_case(legacy_header_name)
                .then(|| val.clone())
        } else {
            None
        }
    });
    legacy.map(|token| {
        warn!(
            header = %legacy_header_name,
            "Legacy JWT SIP header received; send Authorization: Bearer instead (removal planned)"
        );
        (token, "legacy-header")
    })
}

#[async_trait]
impl AuthBackend for JwtAuthBackend {
    async fn authenticate(
        &self,
        original: &rsipstack::sip::Request,
        _cookie: &TransactionCookie,
    ) -> Result<Option<SipUser>, AuthError> {
        let Some((jwt, carrier)) = extract_sip_jwt(original.headers.iter(), &self.sip_header_name)
        else {
            return Ok(None);
        };

        let claims = match self.validator.validate(jwt.trim()) {
            Ok(c) => c,
            // Review 2026-12-16 #1: a run of rejections while the issuer
            // rotated its signing key is exactly how the pre-release
            // "invalid signature" incident presented. Log the verifier's
            // key fingerprint and the rejection class (never the token or
            // key material) so both ends can compare which key each
            // resolved.
            Err(e) => {
                warn!(
                    reason = %e,
                    carrier,
                    secret_fingerprint = %self.validator.secret_fingerprint(),
                    "JWT validation rejected a token"
                );
                return Ok(None);
            }
        };

        let user_id = match self.validator.extract_user_id(&claims) {
            Some(id) => id,
            None => {
                warn!(
                    reason = "missing_user_id",
                    carrier,
                    secret_fingerprint = %self.validator.secret_fingerprint(),
                    "JWT valid but missing user_id claim"
                );
                return Ok(None);
            }
        };

        let realm = original.uri().host().to_string();

        if let Some(ref ub) = self.user_backend {
            match ub.get_user(&user_id, Some(&realm), Some(original)).await {
                Ok(Some(mut user)) => {
                    if !user.enabled {
                        info!(username = %user_id, "User from JWT is disabled");
                        return Ok(None);
                    }
                    user.username = user_id;
                    return Ok(Some(user));
                }
                Ok(None) => {
                    info!(username = %user_id, "User from JWT not found in local backend");
                    return Ok(None);
                }
                Err(e) => {
                    info!(error = %e, "Error looking up JWT user in local backend");
                    return Ok(None);
                }
            }
        }

        let display_name = claims
            .get("name")
            .and_then(|v| v.as_str())
            .map(String::from);

        let user = SipUser {
            username: user_id,
            enabled: true,
            realm: Some(realm),
            display_name,
            ..Default::default()
        };

        Ok(Some(user))
    }
}
