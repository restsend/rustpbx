use crate::console::ConsoleState;
use crate::models::user::{
    ActiveModel as UserActiveModel, Column as UserColumn, Entity as UserEntity, Model as UserModel,
};
use anyhow::{Context, Result, bail};
use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng},
};
use axum::http::HeaderValue;
use base64::engine::{Engine, general_purpose::STANDARD_NO_PAD};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sea_orm::sea_query::Condition;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter,
    TransactionTrait,
};
use sha2::Sha256;
use std::time::Duration;
use tracing::warn;

pub(super) const SESSION_COOKIE_NAME: &str = "rustpbx_session";
pub(super) const MFA_SESSION_COOKIE_NAME: &str = "rustpbx_mfa";
const SESSION_TTL_HOURS: u64 = 12;
const RESET_TOKEN_VALID_MINUTES: u64 = 30;
const MFA_SESSION_TTL_SECS: u64 = 300; // 5 minutes for MFA verification

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegistrationPolicy {
    pub allowed: bool,
    pub first_user: bool,
}

/// `rustpbx_users.mfa_secret` column width (MySQL `char(64)`).
const MFA_SECRET_COLUMN_LEN: usize = 64;

/// Wire form of a stored raw MFA key: `raw:` + standard base64 of the key
/// bytes. The tag makes the dual-read unambiguous (Base32 text has no `:`).
fn encode_mfa_raw_wire(raw: &[u8]) -> String {
    use base64::Engine as _;
    format!("raw:{}", base64::engine::general_purpose::STANDARD.encode(raw))
}

/// Key bytes of a stored (already decrypted, if it was encrypted) MFA
/// secret: the `raw:<base64>` wire form, or legacy plaintext Base32.
fn mfa_secret_bytes(stored: &str) -> Option<Vec<u8>> {
    if let Some(b64) = stored.strip_prefix("raw:") {
        use base64::Engine as _;
        return base64::engine::general_purpose::STANDARD.decode(b64).ok();
    }
    totp_rs::Secret::Encoded(stored.to_string()).to_bytes().ok()
}

impl ConsoleState {
    fn sign(&self, payload: &str) -> Option<String> {
        let mut mac = HmacSha256::new_from_slice(self.session_key.as_slice()).ok()?;
        mac.update(payload.as_bytes());
        let signature = mac.finalize().into_bytes();
        Some(STANDARD_NO_PAD.encode(signature))
    }

    pub(super) fn session_user_id(&self, cookie_value: Option<&str>) -> Option<i64> {
        let value = cookie_value?;
        let mut segments = value.split(':');
        let user_id: i64 = segments.next()?.parse().ok()?;
        let expires: i64 = segments.next()?.parse().ok()?;
        let signature = segments.next()?;
        if segments.next().is_some() {
            return None;
        }
        if expires <= Utc::now().timestamp() {
            return None;
        }
        let payload = format!("{}:{}", user_id, expires);
        let expected = self.sign(&payload)?;
        if expected != signature {
            return None;
        }
        Some(user_id)
    }

    pub fn clear_session_cookie(&self, request_secure: bool) -> Option<HeaderValue> {
        let suffix = self.cookie_suffix(request_secure);
        let cookie = format!(
            "{}=; Path={}; HttpOnly; Max-Age=0{}",
            SESSION_COOKIE_NAME,
            self.cookie_path(),
            suffix
        );
        match HeaderValue::from_str(&cookie) {
            Ok(header) => Some(header),
            Err(err) => {
                warn!("failed to build clear-session cookie header: {}", err);
                None
            }
        }
    }

    pub fn generate_session_token(&self, user_id: i64) -> Option<String> {
        let expires_at = Utc::now() + Duration::from_secs(SESSION_TTL_HOURS * 3600);
        let payload = format!("{}:{}", user_id, expires_at.timestamp());
        let signature = match self.sign(&payload) {
            Some(sig) => sig,
            None => {
                warn!("failed to sign session payload");
                return None;
            }
        };
        Some(format!("{}:{}", payload, signature))
    }

    pub fn session_cookie_header(&self, user_id: i64, request_secure: bool) -> Option<HeaderValue> {
        let value = self.generate_session_token(user_id)?;
        let suffix = self.cookie_suffix(request_secure);
        let cookie = format!(
            "{}={}; Path={}; HttpOnly; Max-Age={}{}",
            SESSION_COOKIE_NAME,
            value,
            self.cookie_path(),
            SESSION_TTL_HOURS * 3600,
            suffix
        );
        match HeaderValue::from_str(&cookie) {
            Ok(header) => Some(header),
            Err(err) => {
                warn!("failed to build session cookie header: {}", err);
                None
            }
        }
    }

    fn cookie_path(&self) -> &str {
        // Always scope the session cookie to the site root so AMI requests outside the
        // console base path still receive it.
        "/"
    }

    /// Build the cookie attribute suffix: always `SameSite=Lax`, plus `Secure`
    /// when the request was over TLS (or `secure_cookie` is forced in config).
    fn cookie_suffix(&self, request_secure: bool) -> String {
        let is_secure = self.config.secure_cookie || request_secure;
        format!("; SameSite=Lax{}", if is_secure { "; Secure" } else { "" })
    }

    /// Generate a temporary MFA verification session token
    pub fn generate_mfa_session_token(&self, user_id: i64) -> Option<String> {
        let expires_at = Utc::now() + Duration::from_secs(MFA_SESSION_TTL_SECS);
        let payload = format!("{}:{}:mfa", user_id, expires_at.timestamp());
        let signature = match self.sign(&payload) {
            Some(sig) => sig,
            None => {
                warn!("failed to sign MFA session payload");
                return None;
            }
        };
        Some(format!("{}:{}", payload, signature))
    }

    /// Verify MFA session token and return user_id if valid
    pub fn verify_mfa_session_token(&self, cookie_value: Option<&str>) -> Option<i64> {
        let value = cookie_value?;
        let mut segments = value.split(':');
        let user_id: i64 = segments.next()?.parse().ok()?;
        let expires: i64 = segments.next()?.parse().ok()?;
        let _mfa_flag = segments.next()?;
        let signature = segments.next()?;
        if segments.next().is_some() {
            return None;
        }
        if expires <= Utc::now().timestamp() {
            return None;
        }
        let payload = format!("{}:{}:mfa", user_id, expires);
        let expected = self.sign(&payload)?;
        if expected != signature {
            return None;
        }
        Some(user_id)
    }

    /// Create MFA session cookie for temporary verification
    pub fn mfa_session_cookie_header(
        &self,
        user_id: i64,
        request_secure: bool,
    ) -> Option<HeaderValue> {
        let value = self.generate_mfa_session_token(user_id)?;
        let suffix = self.cookie_suffix(request_secure);
        let cookie = format!(
            "{}={}; Path={}; HttpOnly; Max-Age={}{}",
            MFA_SESSION_COOKIE_NAME,
            value,
            self.cookie_path(),
            MFA_SESSION_TTL_SECS,
            suffix
        );
        match HeaderValue::from_str(&cookie) {
            Ok(header) => Some(header),
            Err(err) => {
                warn!("failed to build MFA session cookie header: {}", err);
                None
            }
        }
    }

    /// Clear MFA session cookie
    pub fn clear_mfa_session_cookie(&self, request_secure: bool) -> Option<HeaderValue> {
        let suffix = self.cookie_suffix(request_secure);
        let cookie = format!(
            "{}={}; Path={}; HttpOnly; Max-Age=0{}",
            MFA_SESSION_COOKIE_NAME,
            "",
            self.cookie_path(),
            suffix
        );
        match HeaderValue::from_str(&cookie) {
            Ok(header) => Some(header),
            Err(err) => {
                warn!("failed to build clear-MFA-session cookie header: {}", err);
                None
            }
        }
    }

    pub async fn registration_policy(&self) -> Result<RegistrationPolicy> {
        let total_users = UserEntity::find()
            .count(&self.db)
            .await
            .context("failed to count existing console users")?;

        if total_users == 0 {
            Ok(RegistrationPolicy {
                allowed: true,
                first_user: true,
            })
        } else {
            Ok(RegistrationPolicy {
                allowed: self.config.allow_registration,
                first_user: false,
            })
        }
    }

    pub async fn authenticate(
        &self,
        identifier: &str,
        password: &str,
    ) -> Result<Option<UserModel>> {
        // Commercial Addon Authentication (Enterprise Auth strategy)
        let auth_app_state = if let Ok(guard) = self.app_state.read() {
            guard.as_ref().and_then(|weak| weak.upgrade())
        } else {
            None
        };

        if let Some(app_state) = auth_app_state
            && let Ok(Some(user)) = app_state
                .addon_registry
                .authenticate_all(app_state.clone(), identifier, password)
                .await
        {
            tracing::info!(
                "User {} authenticated via Enterprise Auth addon",
                user.username
            );
            return Ok(Some(user));
        }

        let trimmed = identifier.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let email_candidate = trimmed.to_lowercase();
        let condition = Condition::any()
            .add(UserColumn::Email.eq(email_candidate.clone()))
            .add(UserColumn::Username.eq(trimmed));

        let user = UserEntity::find()
            .filter(condition)
            .one(&self.db)
            .await
            .context("failed to query user for authentication")?;

        if let Some(user) = user {
            if !user.is_active {
                return Ok(None);
            }
            let parsed = PasswordHash::new(&user.password_hash)
                .map_err(|e| anyhow::anyhow!("invalid stored password hash: {}", e))?;
            if Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
            {
                return Ok(Some(user));
            }
        }

        Ok(None)
    }

    pub async fn email_exists(&self, email: &str) -> Result<bool> {
        let user = UserEntity::find()
            .filter(UserColumn::Email.eq(email))
            .one(&self.db)
            .await
            .context("failed to check email uniqueness")?;
        Ok(user.is_some())
    }

    pub async fn find_user_by_email(&self, email: &str) -> Result<Option<UserModel>> {
        let user = UserEntity::find()
            .filter(UserColumn::Email.eq(email))
            .one(&self.db)
            .await
            .context("failed to lookup user by email")?;
        Ok(user)
    }

    pub async fn username_exists(&self, username: &str) -> Result<bool> {
        let user = UserEntity::find()
            .filter(UserColumn::Username.eq(username))
            .one(&self.db)
            .await
            .context("failed to check username uniqueness")?;
        Ok(user.is_some())
    }

    pub async fn create_user(
        &self,
        email: &str,
        username: &str,
        password: &str,
    ) -> Result<UserModel> {
        let tx = self
            .db
            .begin()
            .await
            .context("failed to start user creation transaction")?;

        let existing_users = UserEntity::find()
            .count(&tx)
            .await
            .context("failed to count existing console users")?;

        if existing_users > 0 && !self.registration_allowed_by_config() {
            tx.rollback().await.ok();
            bail!("self-service registration is disabled");
        }

        let salt = SaltString::generate(&mut OsRng);
        let hashed = Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map_err(|e| anyhow::anyhow!("failed to hash password: {}", e))?
            .to_string();

        let now = Utc::now();
        let is_first_user = existing_users == 0;
        let model = UserActiveModel {
            email: Set(email.to_string()),
            username: Set(username.to_string()),
            password_hash: Set(hashed),
            created_at: Set(now),
            updated_at: Set(now),
            is_active: Set(true),
            is_staff: Set(is_first_user),
            is_superuser: Set(is_first_user),
            reset_token: Set(None),
            reset_token_expires: Set(None),
            ..Default::default()
        };

        let created = model
            .insert(&tx)
            .await
            .context("failed to insert new user")?;

        tx.commit()
            .await
            .context("failed to commit user creation transaction")?;

        Ok(created)
    }

    pub async fn upsert_reset_token(&self, user: &UserModel) -> Result<(String, DateTime<Utc>)> {
        let token = uuid::Uuid::new_v4().to_string();
        let expires = Utc::now() + Duration::from_secs(RESET_TOKEN_VALID_MINUTES * 60);
        let mut model: UserActiveModel = user.clone().into();
        model.reset_token = Set(Some(token.clone()));
        model.reset_token_expires = Set(Some(expires));
        model.updated_at = Set(Utc::now());
        model
            .update(&self.db)
            .await
            .context("failed to persist reset token")?;
        Ok((token, expires))
    }

    pub async fn find_by_reset_token(&self, token: &str) -> Result<Option<UserModel>> {
        let user = UserEntity::find()
            .filter(UserColumn::ResetToken.eq(token))
            .one(&self.db)
            .await
            .context("failed to lookup reset token")?;
        Ok(user)
    }

    pub async fn update_password(&self, user: &UserModel, new_password: &str) -> Result<UserModel> {
        let salt = SaltString::generate(&mut OsRng);
        let hashed = Argon2::default()
            .hash_password(new_password.as_bytes(), &salt)
            .map_err(|e| anyhow::anyhow!("failed to hash password: {}", e))?
            .to_string();
        let now = Utc::now();
        let mut model: UserActiveModel = user.clone().into();
        model.password_hash = Set(hashed);
        model.reset_token = Set(None);
        model.reset_token_expires = Set(None);
        model.updated_at = Set(now);
        model
            .update(&self.db)
            .await
            .context("failed to update password")
    }

    pub async fn mark_login(&self, user: &UserModel, last_login_ip: String) -> Result<()> {
        let mut model: UserActiveModel = user.clone().into();
        let now = Utc::now();
        model.last_login_at = Set(Some(now));
        model.last_login_ip = Set(Some(last_login_ip));
        model.updated_at = Set(now);
        model
            .update(&self.db)
            .await
            .context("failed to update last_login_at")?;
        Ok(())
    }

    pub async fn current_user(&self, cookie_value: Option<&str>) -> Result<Option<UserModel>> {
        if let Some(user_id) = self.session_user_id(cookie_value) {
            let user = UserEntity::find_by_id(user_id)
                .one(&self.db)
                .await
                .context("failed to lookup current user")?;
            Ok(user.filter(|u| u.is_active))
        } else {
            Ok(None)
        }
    }

    /// Encrypt a Base32 TOTP secret for storage (credential scope,
    /// fail-closed). Zero-DDL: the service-side envelope for the raw 20-byte
    /// key must fit the char(64) column; legacy plaintext Base32 values are
    /// still read (dual-read at verification).
    pub async fn encipher_mfa_secret_for_storage(&self, secret: &str) -> Result<String> {
        let Some(app) = self.app_state() else {
            return Ok(secret.to_string());
        };
        let cipher = app.core.cipher.credential.as_ref();
        // Disabled posture: store the secret as-is (legacy Base32 form).
        if !cipher.is_enabled() {
            return Ok(secret.to_string());
        }
        // Store the RAW key, not its Base32 text: 20 bytes -> 28 base64
        // chars on the wire, so the service envelope fits the char(64)
        // column where the 32-char Base32 form could not (zero-DDL).
        let raw = totp_rs::Secret::Encoded(secret.to_string())
            .to_bytes()
            .map_err(|e| anyhow::anyhow!("invalid MFA secret: {e}"))?;
        let wire = encode_mfa_raw_wire(&raw);
        let enciphered = cipher.encode(&wire).await?;
        if cipher.is_encoded(&enciphered) {
            if enciphered.chars().count() > MFA_SECRET_COLUMN_LEN {
                anyhow::bail!(
                    "encrypted MFA secret is {} chars; the column holds {} \
                     (the cipher service must use a compact envelope for this field)",
                    enciphered.chars().count(),
                    MFA_SECRET_COLUMN_LEN
                );
            }
            Ok(enciphered)
        } else {
            Err(anyhow::anyhow!(
                "cipher service returned a value without the credential envelope"
            ))
        }
    }

    /// Enable MFA for a user with the provided secret and verify the first code
    pub async fn enable_mfa(&self, user: &UserModel, secret: &str, code: &str) -> Result<bool> {
        use totp_rs::{Algorithm, Secret, TOTP};

        let secret_bytes = match Secret::Encoded(secret.to_string()).to_bytes() {
            Ok(s) => s,
            Err(_) => return Ok(false),
        };

        let totp = match TOTP::new(
            Algorithm::SHA1,
            6,
            1,
            30,
            secret_bytes,
            Some(crate::config::BRAND_NAME.to_string()),
            user.email.clone(),
        ) {
            Ok(t) => t,
            Err(_) => return Ok(false),
        };

        if !totp.check_current(code).unwrap_or(false) {
            return Ok(false);
        }

        // Save the secret and enable MFA (credential scope, fail-closed)
        let stored = self.encipher_mfa_secret_for_storage(secret).await?;
        let mut model: UserActiveModel = user.clone().into();
        model.mfa_enabled = Set(true);
        model.mfa_secret = Set(Some(stored));
        model.updated_at = Set(Utc::now());
        model.update(&self.db).await?;

        Ok(true)
    }

    /// Disable MFA for a user
    pub async fn disable_mfa(&self, user: &UserModel) -> Result<UserModel> {
        let mut model: UserActiveModel = user.clone().into();
        model.mfa_enabled = Set(false);
        model.mfa_secret = Set(None);
        model.updated_at = Set(Utc::now());
        model
            .update(&self.db)
            .await
            .context("failed to disable MFA")
    }

    /// Verify an MFA code for a user
    pub fn verify_mfa_code(user: &UserModel, code: &str) -> bool {
        use totp_rs::{Algorithm, TOTP};

        let secret = match &user.mfa_secret {
            Some(s) => s,
            None => return false,
        };

        let secret_bytes = match mfa_secret_bytes(secret) {
            Some(bytes) => bytes,
            None => return false,
        };

        let totp = match TOTP::new(
            Algorithm::SHA1,
            6,
            1,
            30,
            secret_bytes,
            Some(crate::config::BRAND_NAME.to_string()),
            user.email.clone(),
        ) {
            Ok(t) => t,
            Err(_) => return false,
        };

        totp.check_current(code).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::ConsoleConfig, models::migration::Migrator};
    use sea_orm::Database;
    use sea_orm_migration::MigratorTrait;
    use std::sync::Arc;

    async fn setup_state(allow_registration: bool) -> Arc<ConsoleState> {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        Migrator::up(&db, None).await.expect("apply migrations");
        ConsoleState::initialize(
            db,
            ConsoleConfig {
                session_secret: "secret".into(),
                base_path: "/console".into(),
                allow_registration,
                secure_cookie: false,
                alpine_js: None,
                tailwind_js: None,
                chart_js: None,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("init console state")
    }

    #[tokio::test]
    async fn registration_policy_allows_initial_user() {
        let state = setup_state(false).await;
        let policy = state.registration_policy().await.expect("policy");
        assert!(policy.allowed);
        assert!(policy.first_user);
    }

    #[tokio::test]
    async fn first_user_becomes_superuser_and_blocks_when_disabled() {
        let state = setup_state(false).await;
        let first = state
            .create_user("owner@rustpbx.com", "owner", "password123")
            .await
            .expect("create first user");
        assert!(first.is_superuser);
        assert!(first.is_staff);

        let policy_after = state.registration_policy().await.expect("policy");
        assert!(!policy_after.allowed);
        assert!(!policy_after.first_user);

        let err = state
            .create_user("second@rustpbx.com", "second", "password123")
            .await
            .expect_err("second user should be blocked");
        assert!(
            err.to_string()
                .contains("self-service registration is disabled")
        );
    }

    #[tokio::test]
    async fn additional_users_allowed_when_enabled() {
        let state = setup_state(true).await;
        let first = state
            .create_user("root@rustpbx.com", "root", "password123")
            .await
            .expect("create first user");
        assert!(first.is_superuser);

        let policy_after = state.registration_policy().await.expect("policy");
        assert!(policy_after.allowed);
        assert!(!policy_after.first_user);

        let second = state
            .create_user("member@rustpbx.com", "member", "password123")
            .await
            .expect("create second user");
        assert!(!second.is_superuser);
        assert!(!second.is_staff);
    }
    // ── MFA secret at rest (review BUG-1 / BUG-2) ──────────────────────────

    use crate::console::handlers::call_record::tests::{cipher_app, credential_handles};

    /// A fresh TOTP key: its Base32 text (what enrollment receives) and the
    /// raw key bytes.
    fn new_base32_secret() -> (String, Vec<u8>) {
        let secret = totp_rs::Secret::generate_secret();
        let raw = secret.to_bytes().unwrap();
        let base32 = match secret.to_encoded() {
            totp_rs::Secret::Encoded(text) => text,
            _ => unreachable!("to_encoded yields the Encoded form"),
        };
        (base32, raw)
    }

    async fn state_with(
        handles: rustpbx_crypto::CipherHandles,
    ) -> (Arc<ConsoleState>, tempfile::TempDir) {
        let (app, dir) = cipher_app(handles).await;
        let state = ConsoleState::initialize(
            app.db().clone(),
            crate::config::ConsoleConfig::default(),
            None,
        )
        .await
        .unwrap();
        state.set_app_state(Some(Arc::downgrade(&app)));
        (state, dir)
    }

    /// Review BUG-1: enabling MFA with encryption DISABLED but a real
    /// AppState attached must keep the Base32 secret unchanged.
    #[tokio::test]
    async fn identity_cipher_keeps_the_base32_mfa_secret() {
        let (state, _dir) = state_with(rustpbx_crypto::CipherHandles::identity()).await;
        let (base32, raw) = new_base32_secret();
        let stored = state
            .encipher_mfa_secret_for_storage(&base32)
            .await
            .expect("disabled posture must keep the secret");
        assert_eq!(stored, base32);
        assert_eq!(mfa_secret_bytes(&stored).as_deref(), Some(raw.as_slice()));
    }

    /// Review BUG-2: the encrypted form stores the RAW key (not the 32-char
    /// Base32 text), round-trips to the same key bytes, is checked against
    /// the column width, and legacy plaintext Base32 still verifies.
    #[tokio::test]
    async fn encrypted_mfa_secret_round_trips_the_raw_key_and_reads_legacy() {
        use crate::console::handlers::call_record::tests::FakeCipher;

        let cipher = FakeCipher::new("e1.cred.");
        let (state, _dir) = state_with(credential_handles(cipher)).await;
        let (base32, raw) = new_base32_secret();

        let stored = state
            .encipher_mfa_secret_for_storage(&base32)
            .await
            .expect("encrypted storage");
        assert!(stored.starts_with("e1.cred.raw:"), "raw-key wire form: {stored}");
        assert!(stored.chars().count() <= MFA_SECRET_COLUMN_LEN);

        // Column value -> decrypt -> key bytes identical to the Base32 secret.
        let wire = stored.strip_prefix("e1.cred.").unwrap();
        assert_eq!(mfa_secret_bytes(wire).as_deref(), Some(raw.as_slice()));
        // Legacy plaintext Base32 dual-read.
        assert_eq!(mfa_secret_bytes(&base32).as_deref(), Some(raw.as_slice()));
        // And the stored wire form is NOT the Base32 text (32 chars): the
        // raw-key form leaves room for the cipher's envelope overhead.
        assert!(!wire.contains(&base32));
    }

    /// An envelope wider than the column is refused at enrollment with a
    /// clear error instead of failing on the DB write (or overflowing).
    #[tokio::test]
    async fn oversized_mfa_envelope_is_refused_at_enrollment() {
        use crate::console::handlers::call_record::tests::FakeCipher;

        let prefix: &'static str =
            Box::leak(format!("e1.cred.{}", "x".repeat(80)).into_boxed_str());
        let cipher = FakeCipher::new(prefix);
        let (state, _dir) = state_with(credential_handles(cipher)).await;
        let (base32, _raw) = new_base32_secret();
        let error = state
            .encipher_mfa_secret_for_storage(&base32)
            .await
            .expect_err("must refuse an envelope that cannot fit the column");
        assert!(error.to_string().contains("column"), "{error}");
    }

}
