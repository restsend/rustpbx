use super::{
    ProxyAction, ProxyModule,
    dialog_auth_cache::{AuthCacheKey, DialogAuthCache},
    server::SipServerRef,
};
use crate::call::cookie::{AuthenticatedSipUser, SpamResult};
use crate::call::user::SipUser;
use crate::call::{CalleeDisplayName, TransactionCookie, TrunkContext};
use crate::config::ProxyConfig;
use crate::addons::events::{AuthAttempt, AuthAttemptOutcome};
use anyhow::{Error, Result};
use async_trait::async_trait;
use rsipstack::dialog::authenticate::verify_digest;
use rsipstack::sip::Header;
use rsipstack::sip::headers::{ProxyAuthenticate, WwwAuthenticate};
use rsipstack::sip::prelude::{HeadersExt, ToTypedHeader};
use rsipstack::sip::typed::Authorization;
use rsipstack::transaction::transaction::Transaction;
use rsipstack::transport::SipAddr;
use std::net::IpAddr;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, trace, warn};

#[derive(Debug)]
pub enum AuthError {
    NotFound,
    Disabled,
    InvalidCredentials,
    SpamDetected,
    PaymentRequired,
    Other(Error),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::NotFound => write!(f, "User not found"),
            AuthError::InvalidCredentials => write!(f, "Invalid credentials"),
            AuthError::SpamDetected => write!(f, "Spam detected"),
            AuthError::PaymentRequired => write!(f, "Payment required"),
            AuthError::Disabled => write!(f, "User is disabled"),
            AuthError::Other(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for AuthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            AuthError::Other(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}

impl From<Error> for AuthError {
    fn from(e: Error) -> Self {
        AuthError::Other(e)
    }
}

#[async_trait]
pub trait AuthBackend: Send + Sync {
    async fn authenticate(
        &self,
        original: &rsipstack::sip::Request,
        cookie: &TransactionCookie,
    ) -> Result<Option<SipUser>, AuthError>;
}

#[derive(Clone)]
pub struct AuthModule {
    server: SipServerRef,
    dialog_auth_cache: Option<DialogAuthCache>,
}

impl AuthModule {
    pub fn create(server: SipServerRef, config: Arc<ProxyConfig>) -> Result<Box<dyn ProxyModule>> {
        let module = AuthModule::new(server, config);
        Ok(Box::new(module))
    }

    pub fn new(server: SipServerRef, config: Arc<ProxyConfig>) -> Self {
        let dialog_auth_cache = config.dialog_auth_cache.as_ref().and_then(|cache_config| {
            if cache_config.enabled {
                Some(DialogAuthCache::new(cache_config))
            } else {
                None
            }
        });

        Self {
            server,
            dialog_auth_cache,
        }
    }

    pub async fn authenticate_request(
        &self,
        tx: &Transaction,
    ) -> Result<Option<SipUser>, AuthError> {
        self.authenticate_request_with_outcome(tx)
            .await
            .map(|(user, _, _)| user)
    }

    pub async fn authenticate_request_with_outcome(
        &self,
        tx: &Transaction,
    ) -> Result<(Option<SipUser>, Option<AuthAttemptOutcome>, String), AuthError> {
        let (user, outcome, username, realm) = self.authenticate_request_inner(tx).await?;
        if outcome != AuthAttemptOutcome::NoCredentials
            && let Some(registry) = self.server.addon_registry.as_ref()
        {
            registry.dispatch_auth_attempt(&AuthAttempt {
                username: username.clone(),
                realm,
                method: tx.original.method.to_string(),
                source: self.get_source_addr(tx).map(|a| a.to_string()),
                outcome,
            });
        }
        let observable = (outcome != AuthAttemptOutcome::NoCredentials).then_some(outcome);
        Ok((user, observable, username))
    }

    async fn authenticate_request_inner(
        &self,
        tx: &Transaction,
    ) -> Result<(Option<SipUser>, AuthAttemptOutcome, String, Option<String>), AuthError> {
        let mut auth_inner: Option<(Authorization, &str)> = None;
        for header in tx.original.headers.iter() {
            match header {
                Header::Authorization(h) => {
                    auth_inner = Authorization::parse(h.value())
                        .ok()
                        .map(|auth| (auth, h.value()));
                    break;
                }
                Header::ProxyAuthorization(h) => {
                    auth_inner = Authorization::parse(h.value())
                        .ok()
                        .map(|auth| (auth, h.value()));
                    break;
                }
                _ => {}
            }
        }
        let (auth_inner, raw_auth_header) = match auth_inner {
            Some(auth) => auth,
            None => {
                return Ok((None, AuthAttemptOutcome::NoCredentials, String::new(), None));
            }
        };
        let user = SipUser::try_from(tx).map_err(AuthError::Other)?;
        let username = user.username.clone();
        let realm = user.realm.clone();
        // Check if user exists and is enabled
        match self
            .server
            .user_backend
            .get_user(&user.username, user.realm.as_deref(), Some(&tx.original))
            .await?
        {
            Some(mut stored_user) => {
                if !stored_user.enabled {
                    info!(username = user.username, realm = ?user.realm, "User is disabled");
                    return Ok((None, AuthAttemptOutcome::Disabled, username, realm));
                }
                if let Some(request_realm) = user.realm.as_ref()
                    && !self.server.is_same_realm(request_realm).await
                {
                    info!(username = user.username, realm = ?user.realm, "User is not in the same realm");
                    return Ok((None, AuthAttemptOutcome::RealmMismatch, username, realm));
                }
                stored_user.merge_with(&user);
                match self.verify_credentials(
                    &stored_user,
                    &tx.original.method,
                    &auth_inner,
                    raw_auth_header,
                ) {
                    true => Ok((
                        Some(stored_user),
                        AuthAttemptOutcome::Success,
                        username,
                        realm,
                    )),
                    false => Ok((None, AuthAttemptOutcome::BadCredentials, username, realm)),
                }
            }
            None => {
                info!(username = user.username, realm = ?user.realm, "authenticate_request missing");
                Ok((None, AuthAttemptOutcome::UnknownUser, username, realm))
            }
        }
    }

    fn verify_credentials(
        &self,
        user: &SipUser,
        method: &rsipstack::sip::Method,
        auth: &Authorization,
        raw_auth_header: &str,
    ) -> bool {
        let empty_string = "".to_string();
        let password = user.password.as_ref().unwrap_or(&empty_string);

        verify_digest(auth, password, method, raw_auth_header)
    }

    /// Check if a request is an in-dialog request (has To tag)
    fn is_in_dialog_request(&self, tx: &Transaction) -> bool {
        if let Ok(to_header) = tx.original.to_header() {
            if let Ok(typed_to) = to_header.typed() {
                // In-dialog requests have a tag parameter in the To header
                return typed_to
                    .params
                    .iter()
                    .any(|p| matches!(p, rsipstack::sip::Param::Tag(_)));
            }
        }
        false
    }

    /// Get the source address from the transaction
    fn get_source_addr(&self, tx: &Transaction) -> Option<SipAddr> {
        tx.connection
            .as_ref()
            .and_then(|conn| conn.get_remote_addr().cloned())
    }

    fn source_ip(&self, tx: &Transaction) -> Option<IpAddr> {
        self.get_source_addr(tx)
            .and_then(|a| crate::security::ip_from_source(&a.to_string()))
    }

    fn extract_call_id(&self, tx: &Transaction) -> Option<String> {
        tx.original
            .call_id_header()
            .ok()
            .map(|h| h.value().to_string())
    }

    /// Extract cache key (call_id, from_tag) from a transaction.
    /// Uses from_tag because it is stable throughout the dialog lifetime,
    /// unlike to_tag which is absent in the initial INVITE.
    fn extract_auth_cache_key(&self, tx: &Transaction) -> Option<AuthCacheKey> {
        let call_id = tx.original.call_id_header().ok()?.value().to_string();
        let from_tag = tx
            .original
            .from_header()
            .ok()?
            .tag()
            .ok()??
            .value()
            .to_string();
        Some((call_id, from_tag))
    }

    /// Build the shared `Digest realm="...", nonce="...", algorithm=MD5`
    /// challenge string used by both `create_proxy_auth_challenge` and
    /// `create_www_auth_challenge`. Centralising the format prevents the two
    /// variants from drifting out of sync.
    fn build_digest_challenge(&self, realm: &str) -> String {
        // NOTE: a fresh nonce is generated on every call so callers must not
        // share the returned string between two distinct challenges.
        let nonce = rsipstack::transaction::random_text(16);
        format!(
            r#"Digest realm="{}", nonce="{}", algorithm=MD5"#,
            realm, nonce
        )
    }

    pub fn create_proxy_auth_challenge(&self, realm: &str) -> Result<ProxyAuthenticate> {
        Ok(ProxyAuthenticate::new(self.build_digest_challenge(realm)))
    }

    pub fn create_www_auth_challenge(&self, realm: &str) -> Result<WwwAuthenticate> {
        Ok(WwwAuthenticate::new(self.build_digest_challenge(realm)))
    }

    fn is_cluster_peer_source(&self, tx: &Transaction) -> bool {
        let Some(source) = self.get_source_addr(tx) else {
            return false;
        };
        let source_ip: IpAddr = source.addr.host.clone().try_into().ok().unwrap_or_else(|| {
            // Host isn't an IP (domain/invalid) — treat as non-cluster source.
            IpAddr::from([0, 0, 0, 0])
        });
        if source_ip == IpAddr::from([0, 0, 0, 0]) {
            return false;
        }

        self.server
            .cluster_peer_ips
            .iter()
            .any(|peer_ip| *peer_ip == source_ip)
    }
}

#[async_trait]
impl ProxyModule for AuthModule {
    fn name(&self) -> &str {
        "auth"
    }

    fn allow_methods(&self) -> Vec<rsipstack::sip::Method> {
        vec![
            rsipstack::sip::Method::Invite,
            rsipstack::sip::Method::Register,
            rsipstack::sip::Method::Bye,
            rsipstack::sip::Method::Options,
            rsipstack::sip::Method::Ack,
            rsipstack::sip::Method::Cancel,
            rsipstack::sip::Method::Update,
            rsipstack::sip::Method::Refer,
            rsipstack::sip::Method::Notify,
            rsipstack::sip::Method::Message,
            rsipstack::sip::Method::Info,
            rsipstack::sip::Method::Subscribe,
            rsipstack::sip::Method::Publish,
        ]
    }

    async fn on_start(&mut self) -> Result<()> {
        debug!("Auth module started");
        Ok(())
    }

    async fn on_stop(&self) -> Result<()> {
        debug!("Auth module stopped");
        Ok(())
    }

    async fn on_transaction_begin(
        &self,
        _token: CancellationToken,
        tx: &mut Transaction,
        cookie: TransactionCookie,
    ) -> Result<ProxyAction> {
        let tx_user = SipUser::try_from(&*tx)?;
        let source = tx_user
            .destination
            .as_ref()
            .map(|d| d.to_string())
            .unwrap_or_else(|| "unknown".to_string());

        if let Some(bans) = self.server.bans.as_ref()
            && let Some(ip) = self.source_ip(tx)
            && bans.enforce_ip(ip).await
        {
            bans.record_banned_abort();
            cookie.mark_as_spam(crate::call::cookie::SpamResult::Spam);
            warn!(
                %ip,
                %source,
                method = %tx.original.method,
                "request from banned source, aborting"
            );
            return Ok(ProxyAction::Abort);
        }

        // Check if this is an in-dialog request and if we can skip authentication
        if self.is_in_dialog_request(tx) {
            // First, try the dialog auth cache
            if let Some(ref cache) = self.dialog_auth_cache {
                if let (Some(cache_key), Some(source_addr)) =
                    (self.extract_auth_cache_key(tx), self.get_source_addr(tx))
                {
                    trace!(
                        call_id = %cache_key.0,
                        from_tag = %cache_key.1,
                        method = %tx.original.method,
                        %source,
                        "Checking in-dialog request against auth cache"
                    );

                    if cache.is_authenticated(&cache_key, &source_addr) {
                        debug!(
                            call_id = %cache_key.0,
                            from_tag = %cache_key.1,
                            method = %tx.original.method,
                            %source,
                            "In-dialog request authenticated via cache, skipping auth"
                        );
                        cookie.set_user(tx_user.clone());
                        return Ok(ProxyAction::Continue);
                    }
                }
            }

            // Cache miss or disabled: for re-INVITEs (in-dialog INVITE),
            // trust the call module's dialog layer to validate the dialog
            // actually exists. Other in-dialog methods (BYE, CANCEL, etc.)
            // already bypass auth at the method check below.
            if tx.original.method == rsipstack::sip::Method::Invite {
                debug!(
                    method = %tx.original.method,
                    "In-dialog INVITE (re-INVITE) detected, skipping auth"
                );
                cookie.set_user(tx_user.clone());
                return Ok(ProxyAction::Continue);
            }
        }

        // A versioned PUBLISH receipt can disclose account state. Authenticate
        // opt-in requests with the configured token backends. Unauthenticated
        // PUBLISH retains historical SIP behavior and receives no receipt.
        let presence_result = super::presence::requests_presence_result(&tx.original);
        if tx.original.method != rsipstack::sip::Method::Invite
            && tx.original.method != rsipstack::sip::Method::Register
            && !presence_result
            && !super::text_rooms::requires_authentication(&tx.original)
            && !super::message_webhook::requires_authentication(&self.server, &tx.original).await
        {
            return Ok(ProxyAction::Continue);
        }

        for backend in self.server.auth_backend.iter() {
            match backend.authenticate(&tx.original, &cookie).await {
                Ok(Some(mut user)) => {
                    user.merge_with(&tx_user);
                    cookie.set_user(user);
                    cookie.insert_extension(AuthenticatedSipUser);

                    if let Some(bans) = self.server.bans.as_ref()
                        && let (Some(ip), Some(call_id)) =
                            (self.source_ip(tx), self.extract_call_id(tx))
                    {
                        bans.cancel_challenge(&ip, &call_id);
                    }

                    // Cache the authenticated dialog for in-dialog requests
                    if let (Some(ref cache), Some(source_addr)) =
                        (self.dialog_auth_cache.as_ref(), self.get_source_addr(tx))
                    {
                        if let Some(cache_key) = self.extract_auth_cache_key(tx) {
                            cache.put(cache_key, source_addr);
                        }
                    }

                    return Ok(ProxyAction::Continue);
                }
                Err(e) => {
                    if matches!(e, AuthError::SpamDetected) {
                        cookie.mark_as_spam(SpamResult::Spam);
                    }
                    info!(error=%e, key = %tx.key, %source, "auth_backend authenticate failed");
                }
                _ => {}
            }
        }

        if cookie.is_spam() {
            return Ok(ProxyAction::Abort);
        }
        // An opted-in PUBLISH that no backend authenticated still publishes,
        // but the handler grants no receipt (identity stays unauthenticated).
        if presence_result {
            return Ok(ProxyAction::Continue);
        }

        let is_from_trunk = cookie.get_extension::<TrunkContext>().is_some();
        if is_from_trunk {
            cookie.set_user(tx_user.clone());
            return Ok(ProxyAction::Continue);
        }

        if self.is_cluster_peer_source(tx) {
            let request_host = tx.original.uri().host().to_string();
            if self.server.is_same_realm(&request_host).await {
                cookie.set_user(tx_user.clone());
                return Ok(ProxyAction::Continue);
            }
        }

        match self.authenticate_request_with_outcome(tx).await {
            Ok((authenticated, outcome, attempt_username)) => {
                let no_credentials = outcome.is_none();
                if let Some(user) = authenticated {
                    cookie.set_user(user);
                    cookie.insert_extension(AuthenticatedSipUser);

                    if let Some(bans) = self.server.bans.as_ref()
                        && let (Some(ip), Some(call_id)) =
                            (self.source_ip(tx), self.extract_call_id(tx))
                    {
                        bans.cancel_challenge(&ip, &call_id);
                    }

                    // Cache the authenticated dialog for in-dialog requests
                    if let (Some(ref cache), Some(source_addr)) =
                        (self.dialog_auth_cache.as_ref(), self.get_source_addr(tx))
                    {
                        if let Some(cache_key) = self.extract_auth_cache_key(tx) {
                            cache.put(cache_key, source_addr);
                        }
                    }

                    return Ok(ProxyAction::Continue);
                }
                if let (Some(bans), Some(outcome)) = (self.server.bans.as_ref(), outcome)
                    && outcome.is_failure()
                    && let Some(ip) = self.source_ip(tx)
                {
                    if let Some(call_id) = self.extract_call_id(tx) {
                        bans.cancel_challenge(&ip, &call_id);
                    }
                    bans.record_auth_failure(
                        ip,
                        &attempt_username,
                        &tx.original.method.to_string(),
                    )
                    .await;
                }

                let to_header = tx.original.to_header()?.uri()?;
                let callee_user = to_header.user().unwrap_or("");
                let callee_realm = to_header.host().to_string();

                if tx.original.method == rsipstack::sip::Method::Invite {
                    match self
                        .server
                        .user_backend
                        .get_user(callee_user, Some(&callee_realm), Some(&tx.original))
                        .await
                    {
                        Ok(Some(callee_profile)) if callee_profile.allow_guest_calls => {
                            info!(
                                caller = %tx_user.username,
                                extension = %callee_user,
                                %source,
                                "Allowing guest call without authentication"
                            );
                            cookie.set_user(tx_user.clone());
                            if let Some(display_name) = callee_profile.display_name {
                                cookie.insert_extension(CalleeDisplayName(display_name));
                            }
                            return Ok(ProxyAction::Continue);
                        }
                        Ok(_) => {}
                        Err(e) => {
                            info!(
                                extension = %callee_user,
                                error = %e,
                                %source,
                                "Failed to evaluate guest call permission"
                            );
                        }
                    }
                }

                let from_uri = tx.original.from_header()?.uri()?;
                let request_host = tx.original.uri().host().to_string();
                let proxy_config = self.server.proxy_config.load();
                let realm = proxy_config.select_realm(request_host.as_str());

                // Browser SIP stacks cannot answer INVITE challenges (see
                // `trust_registered_invite` in config.rs). When the From user
                // holds an ACTIVE registration sourced from this request's
                // source IP, the INVITE rides an authenticated registration —
                // trust it instead of challenging the call to death.
                if tx.original.method == rsipstack::sip::Method::Invite
                    && proxy_config.trust_registered_invite
                {
                    let src_ip = self
                        .get_source_addr(tx)
                        .and_then(|a| crate::security::ip_from_source(&a.to_string()));
                    let aor = rsipstack::sip::Uri::try_from(format!(
                        "sip:{}@{}",
                        from_uri.user().unwrap_or_default(),
                        from_uri.host()
                    ))
                    .ok();
                    if let (Some(src_ip), Some(aor)) = (src_ip, aor) {
                        match self.server.locator.lookup(&aor).await {
                            Ok(locations) => {
                                let registered_here = locations.iter().any(|loc| {
                                    loc.expires > 0
                                        && loc
                                            .destination
                                            .as_ref()
                                            .and_then(|d| {
                                                crate::security::ip_from_source(
                                                    &d.addr.to_string(),
                                                )
                                            })
                                            .is_some_and(|ip| ip == src_ip)
                                });
                                if registered_here {
                                    info!(
                                        caller = %tx_user.username,
                                        %source,
                                        "INVITE from an active registration at this source — trusting, skipping challenge"
                                    );
                                    cookie.set_user(tx_user.clone());
                                    cookie.insert_extension(AuthenticatedSipUser);
                                    return Ok(ProxyAction::Continue);
                                }
                                debug!(
                                    caller = %tx_user.username,
                                    %source,
                                    locations = locations.len(),
                                    "trust_registered_invite: no registration from this source"
                                );
                            }
                            Err(e) => {
                                debug!(
                                    error = %e,
                                    %source,
                                    "trust_registered_invite: locator lookup failed"
                                );
                            }
                        }
                    }
                }


                if proxy_config.ensure_user.unwrap_or_default() {
                    match self
                        .server
                        .user_backend
                        .get_user(
                            from_uri.user().unwrap_or(""),
                            Some(&realm),
                            Some(&tx.original),
                        )
                        .await
                    {
                        Ok(Some(_)) => {}
                        _ => {
                            let call_id = tx
                                .original
                                .call_id_header()
                                .map(|h| h.value().to_string())
                                .unwrap_or_default();
                            crate::call_errors::emit_call_error(
                                self.server.rwi_gateway.as_ref(),
                                &call_id,
                                "auth",
                                &crate::proxy::auth_error_catalog::GUEST_DENIED,
                                Some(serde_json::json!({
                                    "from": from_uri.to_string(),
                                    "realm": realm,
                                    "source": source,
                                })),
                            );
                            cookie.mark_as_spam(SpamResult::Spam);
                            return Ok(ProxyAction::Abort);
                        }
                    };
                }

                let (status_code, headers) =
                    if tx.original.method == rsipstack::sip::Method::Register {
                        let www_auth = self.create_www_auth_challenge(&realm)?;
                        (
                            rsipstack::sip::StatusCode::Unauthorized,
                            vec![Header::WwwAuthenticate(www_auth)],
                        )
                    } else {
                        let proxy_auth = self.create_proxy_auth_challenge(&realm)?;
                        (
                            rsipstack::sip::StatusCode::ProxyAuthenticationRequired,
                            vec![Header::ProxyAuthenticate(proxy_auth)],
                        )
                    };

                if no_credentials
                    && let Some(bans) = self.server.bans.as_ref()
                    && let (Some(ip), Some(call_id)) =
                        (self.source_ip(tx), self.extract_call_id(tx))
                {
                    bans.record_challenge(ip, &call_id);
                }
                info!(
                    from = from_uri.to_string(),
                    realm = realm,
                    status = %status_code,
                    %source,
                    "Authentication failed, sending challenge"
                );
                tx.reply_with(status_code, headers, None).await.ok();
                Ok(ProxyAction::Abort)
            }
            Err(e) => {
                info!(error=%e, key = %tx.key, %source, "Authentication error");
                if matches!(e, AuthError::SpamDetected) {
                    cookie.mark_as_spam(SpamResult::Spam);
                }
                Err(anyhow::anyhow!("Authentication error: {}", e))
            }
        }
    }
}
