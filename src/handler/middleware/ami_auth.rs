use crate::{app::AppState, handler::middleware::clientaddr::ClientAddr};
use axum::{
    Json,
    extract::{ConnectInfo, Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use tracing::warn;

#[cfg(feature = "console")]
use crate::console::middleware::extract_session_cookie;

pub async fn ami_auth_middleware(
    State(state): State<AppState>,
    client_ip: ClientAddr,
    request: Request,
    next: Next,
) -> Response {
    let allowed_ip = |ip: std::net::IpAddr| {
        let addr = ip.to_string();
        state
            .config()
            .ami
            .as_ref()
            .is_some_and(|ami| ami.is_allowed(&addr))
            || state
                .config()
                .cluster
                .as_ref()
                .is_some_and(|cluster| cluster.peers.iter().any(|peer| peer.addr == addr))
    };
    let drain_method = match request.uri().path() {
        "/drain" => Some("GET"),
        "/drain/start" | "/drain/release" => Some("POST"),
        _ => None,
    };
    // Legacy AMI uses ClientAddr. Only drain routes also require a trusted transport peer.
    let mut allowed = allowed_ip(client_ip.ip())
        && (drain_method.is_none()
            || request
                .extensions()
                .get::<ConnectInfo<std::net::SocketAddr>>()
                .is_some_and(|peer| peer.0.ip() == client_ip.ip() || allowed_ip(peer.0.ip())));

    if !allowed
        && drain_method == Some(request.method().as_str())
        && let Some(expected) = state
            .config()
            .ami
            .as_ref()
            .and_then(|ami| ami.drain_token_sha256.as_ref())
        && let Some(token) = super::extract_bearer_token(request.headers())
        && !token.is_empty()
    {
        use sha2::{Digest, Sha256};
        allowed = hex::encode(Sha256::digest(token.as_bytes())) == *expected;
    }

    #[cfg(feature = "console")]
    if !allowed {
        // Let authenticated console superusers bypass AMI IP checks.
        if let Some(console_state) = &state.console
            && let Some(cookie_value) = extract_session_cookie(request.headers())
        {
            match console_state.current_user(Some(&cookie_value)).await {
                Ok(Some(user)) => {
                    if user.is_superuser
                        || console_state.has_permission(&user, "ami", "access").await
                    {
                        allowed = true;
                    }
                }
                Ok(None) => {
                    // Session cookie present but no active user; fall back to IP checks
                }
                Err(err) => {
                    warn!(%client_ip, error = %err, "Failed to resolve console user for AMI access");
                }
            }
        }
    }

    if !allowed {
        warn!(
            %client_ip,
            "AMI access denied for client"
        );

        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "Access denied",
                "message": "You don't have permission to access AMI interfaces"
            })),
        )
            .into_response();
    }

    next.run(request).await
}

#[cfg(test)]
mod tests {
    use crate::config::AmiConfig;

    #[test]
    fn ami_config_allows_localhost_by_default() {
        let cfg = AmiConfig::default();
        assert!(cfg.is_allowed("127.0.0.1"));
        assert!(cfg.is_allowed("::1"));
        assert!(cfg.is_allowed("localhost"));
    }

    #[test]
    fn ami_config_denies_remote_ip_by_default() {
        let cfg = AmiConfig::default();
        assert!(!cfg.is_allowed("203.0.113.42"));
        assert!(!cfg.is_allowed("10.0.0.1"));
    }

    #[test]
    fn ami_config_wildcard_allows_any_ip() {
        let cfg = AmiConfig {
            drain_token_sha256: None,
            allows: Some(vec!["*".into()]),
        };
        assert!(cfg.is_allowed("203.0.113.42"));
        assert!(cfg.is_allowed("127.0.0.1"));
        assert!(cfg.is_allowed("10.0.0.1"));
    }

    #[test]
    fn ami_config_explicit_list_allows_only_listed() {
        let cfg = AmiConfig {
            drain_token_sha256: None,
            allows: Some(vec!["10.0.0.1".into(), "192.168.1.100".into()]),
        };
        assert!(cfg.is_allowed("10.0.0.1"));
        assert!(cfg.is_allowed("192.168.1.100"));
        assert!(!cfg.is_allowed("127.0.0.1"));
        assert!(!cfg.is_allowed("203.0.113.42"));
    }

    #[test]
    fn ami_config_cidr_allows_matching_ipv4_network() {
        let cfg = AmiConfig {
            drain_token_sha256: None,
            allows: Some(vec!["10.20.0.0/16".into()]),
        };
        assert!(cfg.is_allowed("10.20.30.40"));
        assert!(!cfg.is_allowed("10.21.30.40"));
    }

    #[test]
    fn ami_config_cidr_allows_matching_ipv6_network() {
        let cfg = AmiConfig {
            drain_token_sha256: None,
            allows: Some(vec!["2001:db8::/32".into()]),
        };
        assert!(cfg.is_allowed("2001:db8::1"));
        assert!(!cfg.is_allowed("2001:db9::1"));
    }

    #[test]
    fn ami_config_empty_allows_list_denies_all() {
        let cfg = AmiConfig {
            drain_token_sha256: None,
            allows: Some(vec![]),
        };
        assert!(!cfg.is_allowed("127.0.0.1"));
        assert!(!cfg.is_allowed("::1"));
        assert!(!cfg.is_allowed("10.0.0.1"));
    }
}
