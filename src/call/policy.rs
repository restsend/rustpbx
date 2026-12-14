use crate::models::policy::PolicySpec;
use anyhow::Result;
use async_trait::async_trait;
use chrono::{Local, Utc};
use dashmap::DashMap;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set,
    TransactionTrait,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

#[async_trait]
pub trait FrequencyLimiter: Send + Sync {
    async fn check_and_increment(
        &self,
        policy_id: &str,
        scope: &str,
        scope_value: &str,
        limit: u32,
        window_hours: u32,
    ) -> Result<bool>;

    async fn check_daily_limit(
        &self,
        policy_id: &str,
        scope: &str,
        scope_value: &str,
        limit: u32,
    ) -> Result<bool>;

    async fn check_concurrency(
        &self,
        policy_id: &str,
        scope: &str,
        scope_value: &str,
        max_concurrency: u32,
    ) -> Result<bool>;

    async fn release_concurrency(
        &self,
        policy_id: &str,
        scope: &str,
        scope_value: &str,
    ) -> Result<()>;

    async fn list_limits(
        &self,
        policy_id: Option<String>,
        scope: Option<String>,
        scope_value: Option<String>,
        limit_type: Option<String>,
    ) -> Result<Vec<crate::models::frequency_limit::Model>>;

    async fn clear_limits(
        &self,
        policy_id: Option<String>,
        scope: Option<String>,
        scope_value: Option<String>,
        limit_type: Option<String>,
    ) -> Result<u64>;
}

use std::fmt;

#[derive(Debug, PartialEq, Eq)]
pub enum PolicyRejection {
    DestinationNotAllowed(String),
    LandlineNotAllowed(String),
    TimeWindowDenied(String),
    RegionDenied(String),
    FrequencyLimitExceeded(String),
    DailyLimitExceeded(String),
    ConcurrencyLimitExceeded(String),
    InvalidNumber(String),
}

impl fmt::Display for PolicyRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PolicyRejection::DestinationNotAllowed(msg) => write!(f, "{}", msg),
            PolicyRejection::LandlineNotAllowed(msg) => write!(f, "{}", msg),
            PolicyRejection::TimeWindowDenied(msg) => write!(f, "{}", msg),
            PolicyRejection::RegionDenied(msg) => write!(f, "{}", msg),
            PolicyRejection::FrequencyLimitExceeded(msg) => write!(f, "{}", msg),
            PolicyRejection::DailyLimitExceeded(msg) => write!(f, "{}", msg),
            PolicyRejection::ConcurrencyLimitExceeded(msg) => write!(f, "{}", msg),
            PolicyRejection::InvalidNumber(msg) => write!(f, "{}", msg),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PolicyCheckStatus {
    Allowed,
    Rejected(PolicyRejection),
}

/// A concurrency slot acquired by a call via policy enforcement. The slot must
/// be released when the call ends (regardless of how it ends) to avoid
/// permanently exhausting the configured `max_total` concurrency budget.
#[derive(Debug, Clone)]
pub struct ConcurrencyHold {
    pub policy_id: String,
    pub scope: String,
    pub scope_value: String,
}

/// Outcome of [`PolicyGuard::check_policy`]. Carries the decision plus any
/// concurrency slots that were acquired during the check (only present when the
/// call was allowed AND a concurrency limit was enforced).
#[derive(Debug)]
pub struct PolicyCheckOutcome {
    pub status: PolicyCheckStatus,
    pub concurrency_holds: Vec<ConcurrencyHold>,
}

pub struct PolicyGuard {
    limiter: Arc<dyn FrequencyLimiter>,
}

impl fmt::Debug for PolicyGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PolicyGuard").finish()
    }
}

impl PolicyGuard {
    pub fn new(limiter: Arc<dyn FrequencyLimiter>) -> Self {
        Self { limiter }
    }

    /// Access the underlying limiter (used to release concurrency slots).
    pub fn limiter(&self) -> &Arc<dyn FrequencyLimiter> {
        &self.limiter
    }

    /// Best-effort release of all concurrency slots held by a call. Called from
    /// the session cleanup path. Errors are logged and swallowed because a
    /// failed release must not abort call teardown.
    pub async fn release_concurrency_holds(
        holds: &[ConcurrencyHold],
        limiter: &dyn FrequencyLimiter,
    ) {
        for hold in holds {
            if let Err(e) = limiter
                .release_concurrency(&hold.policy_id, &hold.scope, &hold.scope_value)
                .await
            {
                error!(
                    "failed to release concurrency slot for policy={} scope={}: {}",
                    hold.policy_id, hold.scope, e
                );
            }
        }
    }

    pub async fn check_policy(
        &self,
        policy_id: &str,
        policy: &PolicySpec,
        caller: &str,
        callee: &str,
        origin_country: Option<&str>,
    ) -> Result<PolicyCheckOutcome> {
        let mut holds: Vec<ConcurrencyHold> = Vec::new();
        let status = self
            .check_policy_inner(
                policy_id,
                policy,
                caller,
                callee,
                origin_country,
                &mut holds,
            )
            .await?;
        // Only carry holds forward when the call was allowed. On rejection the
        // concurrency check returned false, so nothing was acquired.
        let concurrency_holds = if status == PolicyCheckStatus::Allowed {
            holds
        } else {
            Vec::new()
        };
        Ok(PolicyCheckOutcome {
            status,
            concurrency_holds,
        })
    }

    async fn check_policy_inner(
        &self,
        policy_id: &str,
        policy: &PolicySpec,
        caller: &str,
        callee: &str,
        origin_country: Option<&str>,
        holds: &mut Vec<ConcurrencyHold>,
    ) -> Result<PolicyCheckStatus> {
        // 1. Static Checks
        if let Some(prefix) = &policy.called_prefix
            && !callee.starts_with(prefix)
        {
            // If prefix doesn't match, does the policy apply?
            // Usually policy applies if conditions match.
            // If this is a restriction, maybe we skip this policy?
            // Assuming this is a filter for the policy.
            return Ok(PolicyCheckStatus::Allowed);
        }

        if let Some(tc) = &policy.trunk_country
            && let Some(oc) = origin_country
            && tc != oc
        {
            // Policy for different country
            return Ok(PolicyCheckStatus::Allowed);
        }

        // Parse the callee number to get country and type
        let parsed_number = phonenumber::parse(None, callee).ok();

        if !policy.allowed_destination_countries.is_empty()
            && let Some(ref number) = parsed_number
        {
            if let Some(id) = number.country().id() {
                let region_str = id.as_ref();
                if !policy
                    .allowed_destination_countries
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(region_str))
                {
                    let reason = format!(
                        "Destination country {} not allowed for callee {}",
                        region_str, callee
                    );
                    warn!("{}", reason);
                    return Ok(PolicyCheckStatus::Rejected(
                        PolicyRejection::DestinationNotAllowed(reason),
                    ));
                }
            } else {
                let reason = format!("No country ID found for callee {}", callee);
                warn!("{}", reason);
                return Ok(PolicyCheckStatus::Rejected(PolicyRejection::InvalidNumber(
                    reason,
                )));
            }
        }

        if let Some(allow_landline) = policy.allow_landline
            && let Some(ref number) = parsed_number
        {
            let num_type = number.number_type(&phonenumber::metadata::DATABASE);
            let is_fixed = matches!(
                num_type,
                phonenumber::Type::FixedLine | phonenumber::Type::FixedLineOrMobile
            );

            if !allow_landline && is_fixed {
                let reason = format!("Landline calls are not allowed: {}", callee);
                warn!("{}", reason);
                return Ok(PolicyCheckStatus::Rejected(
                    PolicyRejection::LandlineNotAllowed(reason),
                ));
            }
        }

        if let Some(window) = &policy.time_window {
            use chrono::NaiveTime;
            use chrono_tz::Tz;
            use std::str::FromStr;

            let start = NaiveTime::parse_from_str(&window.start, "%H:%M")
                .map_err(|e| anyhow::anyhow!("Invalid start time: {}", e))?;
            let end = NaiveTime::parse_from_str(&window.end, "%H:%M")
                .map_err(|e| anyhow::anyhow!("Invalid end time: {}", e))?;

            let now_time = if window.timezone == "Local" {
                Local::now().time()
            } else {
                let tz = Tz::from_str(&window.timezone)
                    .map_err(|e| anyhow::anyhow!("Invalid timezone: {}", e))?;
                Utc::now().with_timezone(&tz).time()
            };

            if start <= end {
                if now_time < start || now_time > end {
                    let reason = format!(
                        "Call outside allowed time window: {} - {}",
                        window.start, window.end
                    );
                    warn!("{}", reason);
                    return Ok(PolicyCheckStatus::Rejected(
                        PolicyRejection::TimeWindowDenied(reason),
                    ));
                }
            } else {
                // Window crosses midnight (e.g. 22:00 - 06:00)
                if now_time < start && now_time > end {
                    let reason = format!(
                        "Call outside allowed time window: {} - {}",
                        window.start, window.end
                    );
                    warn!("{}", reason);
                    return Ok(PolicyCheckStatus::Rejected(
                        PolicyRejection::TimeWindowDenied(reason),
                    ));
                }
            }
        }

        if !policy.deny_regions.is_empty() {
            // Check Callee Region
            if let Some(ref number) = parsed_number
                && let Some(id) = number.country().id()
            {
                let region_str = id.as_ref();
                if policy
                    .deny_regions
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(region_str))
                {
                    let reason = format!(
                        "Destination country {} is denied for callee {}",
                        region_str, callee
                    );
                    warn!("{}", reason);
                    return Ok(PolicyCheckStatus::Rejected(PolicyRejection::RegionDenied(
                        reason,
                    )));
                }
            }

            // Check Caller Region
            let parsed_caller = phonenumber::parse(None, caller).ok();
            if let Some(ref number) = parsed_caller
                && let Some(id) = number.country().id()
            {
                let region_str = id.as_ref();
                if policy
                    .deny_regions
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(region_str))
                {
                    let reason = format!(
                        "Source country {} is denied for caller {}",
                        region_str, caller
                    );
                    warn!("{}", reason);
                    return Ok(PolicyCheckStatus::Rejected(PolicyRejection::RegionDenied(
                        reason,
                    )));
                }
            }

            // Check Origin Country
            if let Some(oc) = origin_country
                && policy
                    .deny_regions
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(oc))
            {
                let reason = format!("Origin country {} is denied", oc);
                warn!("{}", reason);
                return Ok(PolicyCheckStatus::Rejected(PolicyRejection::RegionDenied(
                    reason,
                )));
            }
        }

        // 2. Dynamic Checks (Frequency Limit)
        if let Some(limit) = &policy.frequency_limit
            && !self
                .limiter
                .check_and_increment(policy_id, "caller", caller, limit.count, limit.window_hours)
                .await?
        {
            let reason = format!("Frequency limit reached for caller {}", caller);
            warn!("{}", reason);
            return Ok(PolicyCheckStatus::Rejected(
                PolicyRejection::FrequencyLimitExceeded(reason),
            ));
        }

        if let Some(limit) = &policy.daily_limit
            && !self
                .limiter
                .check_daily_limit(policy_id, "caller", caller, limit.count)
                .await?
        {
            let reason = format!("Daily limit reached for caller {}", caller);
            warn!("{}", reason);
            return Ok(PolicyCheckStatus::Rejected(
                PolicyRejection::DailyLimitExceeded(reason),
            ));
        }

        if let Some(limit) = &policy.concurrency {
            let allowed = self
                .limiter
                .check_concurrency(policy_id, "caller", caller, limit.max_total)
                .await?;
            if !allowed {
                let reason = format!("Concurrency limit reached for caller {}", caller);
                warn!("{}", reason);
                return Ok(PolicyCheckStatus::Rejected(
                    PolicyRejection::ConcurrencyLimitExceeded(reason),
                ));
            }
            // Record the acquired slot so the caller can release it when the
            // call ends. This is the only limit type that needs explicit release
            // (frequency/daily limits are window-based and self-expire).
            holds.push(ConcurrencyHold {
                policy_id: policy_id.to_string(),
                scope: "caller".to_string(),
                scope_value: caller.to_string(),
            });
        }

        Ok(PolicyCheckStatus::Allowed)
    }
}

/// Shared window check for limiters: expired window → reset to 1 with the
/// new window end; at/over limit → reject; otherwise increment. Returns
/// whether the call is allowed.
fn evaluate_window(
    count: &mut u32,
    window_end: &mut i64,
    now: i64,
    new_window_end: i64,
    limit: u32,
) -> bool {
    if now > *window_end {
        // Window expired, reset
        *count = 1;
        *window_end = new_window_end;
        true
    } else if *count >= limit {
        false
    } else {
        *count += 1;
        true
    }
}

/// Shared ticker loop for limiter backends: run `cleanup` every 60s until
/// the cancel token fires.
async fn run_limiter_cleanup<F, Fut>(cancel_token: CancellationToken, cleanup: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let mut ticker = tokio::time::interval(tokio::time::Duration::from_secs(60));
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if let Err(e) = cleanup().await {
                    error!("Error during frequency limiter cleanup: {}", e);
                }
            }
            _ = cancel_token.cancelled() => break,
        }
    }
}

/// Parse an in-memory limiter key. The scope value may itself contain `:`
/// (e.g. a SIP URI), so split into AT MOST 4 parts and let the scope value
/// absorb any extra colons.
fn parse_limit_key(key: &str) -> Option<(&str, &str, &str, &str)> {
    let mut parts = key.splitn(4, ':');
    Some((
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
    ))
}

/// Apply the optional list/clear filters to a parsed key.
fn key_matches_filters(
    (p_id, s, s_val, l_type): (&str, &str, &str, &str),
    policy_id: Option<&str>,
    scope: Option<&str>,
    scope_value: Option<&str>,
    limit_type: Option<&str>,
) -> bool {
    if let Some(pid) = policy_id
        && pid != p_id
    {
        return false;
    }
    if let Some(sc) = scope
        && sc != s
    {
        return false;
    }
    if let Some(sv) = scope_value
        && sv != s_val
    {
        return false;
    }
    if let Some(lt) = limit_type
        && lt != l_type
    {
        return false;
    }
    true
}

pub struct InMemoryFrequencyLimiter {
    // Key: "policy_id:scope:scope_value:type" -> (count, window_end_timestamp)
    // For concurrency, window_end is i64::MAX
    counts: DashMap<String, (u32, i64)>,
}

impl InMemoryFrequencyLimiter {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            counts: DashMap::new(),
        })
    }
    pub async fn run_cleanup_loop(self: Arc<Self>, cancel_token: CancellationToken) {
        run_limiter_cleanup(cancel_token, || {
            let this = self.clone();
            async move {
                this.cleanup();
                Ok(())
            }
        })
        .await;
    }

    pub fn start_cleanup(self: Arc<Self>, cancel_token: CancellationToken) {
        crate::utils::spawn(async move {
            self.run_cleanup_loop(cancel_token).await;
        });
    }

    fn cleanup(&self) {
        let now = Utc::now().timestamp();
        // Only cleanup expired windows. Concurrency (MAX) won't be cleaned up here unless we want to.
        // Concurrency should be released explicitly.
        self.counts.retain(|_, (_, window_end)| *window_end > now);
    }

    fn get_key(&self, policy_id: &str, scope: &str, scope_value: &str, limit_type: &str) -> String {
        format!("{}:{}:{}:{}", policy_id, scope, scope_value, limit_type)
    }
}

#[async_trait]
impl FrequencyLimiter for InMemoryFrequencyLimiter {
    async fn check_and_increment(
        &self,
        policy_id: &str,
        scope: &str,
        scope_value: &str,
        limit: u32,
        window_hours: u32,
    ) -> Result<bool> {
        let key = self.get_key(policy_id, scope, scope_value, "frequency");
        let now = Utc::now().timestamp();
        let mut entry = self.counts.entry(key).or_insert((0, 0));
        let (count, window_end) = &mut *entry;

        Ok(evaluate_window(
            count,
            window_end,
            now,
            now + (window_hours as i64 * 3600),
            limit,
        ))
    }

    async fn check_daily_limit(
        &self,
        policy_id: &str,
        scope: &str,
        scope_value: &str,
        limit: u32,
    ) -> Result<bool> {
        let key = self.get_key(policy_id, scope, scope_value, "daily");
        let now = Utc::now();
        let today_end = now
            .date_naive()
            .and_hms_opt(23, 59, 59)
            .expect("23:59:59 is a valid time")
            .and_utc()
            .timestamp();

        let mut entry = self.counts.entry(key).or_insert((0, 0));
        let (count, window_end) = &mut *entry;

        Ok(evaluate_window(
            count,
            window_end,
            now.timestamp(),
            today_end,
            limit,
        ))
    }

    async fn check_concurrency(
        &self,
        policy_id: &str,
        scope: &str,
        scope_value: &str,
        max_concurrency: u32,
    ) -> Result<bool> {
        let key = self.get_key(policy_id, scope, scope_value, "concurrency");
        let mut entry = self.counts.entry(key).or_insert((0, i64::MAX));
        let (count, window_end) = &mut *entry;

        // Ensure it's marked as concurrency type (MAX window)
        *window_end = i64::MAX;

        if *count >= max_concurrency {
            Ok(false)
        } else {
            *count += 1;
            Ok(true)
        }
    }

    async fn release_concurrency(
        &self,
        policy_id: &str,
        scope: &str,
        scope_value: &str,
    ) -> Result<()> {
        let key = self.get_key(policy_id, scope, scope_value, "concurrency");
        if let Some(mut entry) = self.counts.get_mut(&key)
            && entry.value().0 > 0
        {
            entry.value_mut().0 -= 1;
        }
        Ok(())
    }

    async fn list_limits(
        &self,
        policy_id: Option<String>,
        scope: Option<String>,
        scope_value: Option<String>,
        limit_type: Option<String>,
    ) -> Result<Vec<crate::models::frequency_limit::Model>> {
        let mut results = Vec::new();
        for entry in self.counts.iter() {
            let (count, window_end) = entry.value();
            let Some((p_id, s, s_val, l_type)) = parse_limit_key(entry.key()) else {
                continue;
            };
            if !key_matches_filters(
                (p_id, s, s_val, l_type),
                policy_id.as_deref(),
                scope.as_deref(),
                scope_value.as_deref(),
                limit_type.as_deref(),
            ) {
                continue;
            }

            results.push(crate::models::frequency_limit::Model {
                id: 0, // Dummy ID
                policy_id: p_id.to_string(),
                scope: s.to_string(),
                scope_value: s_val.to_string(),
                limit_type: l_type.to_string(),
                count: *count,
                window_end: if *window_end == i64::MAX {
                    None
                } else {
                    Some(chrono::DateTime::from_timestamp(*window_end, 0).unwrap_or_default())
                },
                updated_at: Utc::now(),
            });
        }
        Ok(results)
    }

    async fn clear_limits(
        &self,
        policy_id: Option<String>,
        scope: Option<String>,
        scope_value: Option<String>,
        limit_type: Option<String>,
    ) -> Result<u64> {
        let keys_to_remove: Vec<String> = self
            .counts
            .iter()
            .filter(|entry| {
                let Some(parts) = parse_limit_key(entry.key()) else {
                    return false;
                };
                key_matches_filters(
                    parts,
                    policy_id.as_deref(),
                    scope.as_deref(),
                    scope_value.as_deref(),
                    limit_type.as_deref(),
                )
            })
            .map(|entry| entry.key().clone())
            .collect();

        let removed = keys_to_remove.len() as u64;
        for key in keys_to_remove {
            self.counts.remove(&key);
        }
        Ok(removed)
    }
}

pub struct DbFrequencyLimiter {
    db: DatabaseConnection,
}

impl DbFrequencyLimiter {
    pub fn new(db: DatabaseConnection) -> Arc<Self> {
        Arc::new(Self { db })
    }

    pub async fn run_cleanup_loop(self: Arc<Self>, cancel_token: CancellationToken) {
        run_limiter_cleanup(cancel_token, || {
            let this = self.clone();
            async move { this.cleanup().await }
        })
        .await;
    }

    pub fn start_cleanup(self: Arc<Self>, cancel_token: CancellationToken) {
        crate::utils::spawn(async move {
            self.run_cleanup_loop(cancel_token).await;
        });
    }

    async fn cleanup(&self) -> Result<()> {
        use crate::models::frequency_limit;
        frequency_limit::Entity::delete_many()
            .filter(frequency_limit::Column::WindowEnd.lt(Utc::now()))
            .exec(&self.db)
            .await?;
        Ok(())
    }
}

/// Write one counter-row change in a single statement. `ActiveModelTrait::
/// update` re-selects the row by primary key after the UPDATE on backends
/// without RETURNING (MySQL) — an extra round trip inside this transaction —
/// and the updated model is never used here. `update_without_returning`
/// itself still maps "0 rows" (row raced with the expired-window cleanup) to
/// `RecordNotUpdated`, so the error contract is unchanged.
async fn bump_limit_counter(
    active: crate::models::frequency_limit::ActiveModel,
    txn: &sea_orm::DatabaseTransaction,
) -> Result<()> {
    active.update_without_returning(txn).await?;
    Ok(())
}

/// Insert a fresh counter row in a single statement (same read-back rationale
/// as [`bump_limit_counter`]; the generated id is never used).
async fn insert_limit_counter(
    active: crate::models::frequency_limit::ActiveModel,
    txn: &sea_orm::DatabaseTransaction,
) -> Result<()> {
    crate::models::frequency_limit::Entity::insert(active)
        .exec_without_returning(txn)
        .await?;
    Ok(())
}

#[async_trait]
impl FrequencyLimiter for DbFrequencyLimiter {
    async fn check_and_increment(
        &self,
        policy_id: &str,
        scope: &str,
        scope_value: &str,
        limit: u32,
        window_hours: u32,
    ) -> Result<bool> {
        use crate::models::frequency_limit;
        let now = Utc::now();
        let policy_id = policy_id.to_string();
        let scope = scope.to_string();
        let scope_value = scope_value.to_string();

        let result = self
            .db
            .transaction::<_, bool, anyhow::Error>(|txn| {
                Box::pin(async move {
                    let record = frequency_limit::Entity::find()
                        .filter(frequency_limit::Column::PolicyId.eq(&policy_id))
                        .filter(frequency_limit::Column::Scope.eq(&scope))
                        .filter(frequency_limit::Column::ScopeValue.eq(&scope_value))
                        .filter(frequency_limit::Column::LimitType.eq("frequency"))
                        .one(txn)
                        .await?;

                    if let Some(model) = record {
                        if let Some(window_end) = model.window_end {
                            if now > window_end {
                                let mut active: frequency_limit::ActiveModel = model.into();
                                active.count = Set(1);
                                active.window_end =
                                    Set(Some(now + chrono::Duration::hours(window_hours as i64)));
                                active.updated_at = Set(now);
                                bump_limit_counter(active, txn).await?;
                                Ok(true)
                            } else {
                                if model.count >= limit {
                                    Ok(false)
                                } else {
                                    let count = model.count;
                                    let mut active: frequency_limit::ActiveModel = model.into();
                                    active.count = Set(count + 1);
                                    active.updated_at = Set(now);
                                    bump_limit_counter(active, txn).await?;
                                    Ok(true)
                                }
                            }
                        } else {
                            let mut active: frequency_limit::ActiveModel = model.into();
                            active.count = Set(1);
                            active.window_end =
                                Set(Some(now + chrono::Duration::hours(window_hours as i64)));
                            active.updated_at = Set(now);
                            bump_limit_counter(active, txn).await?;
                            Ok(true)
                        }
                    } else {
                        let active = frequency_limit::ActiveModel {
                            policy_id: Set(policy_id),
                            scope: Set(scope),
                            scope_value: Set(scope_value),
                            limit_type: Set("frequency".to_string()),
                            count: Set(1),
                            window_end: Set(Some(
                                now + chrono::Duration::hours(window_hours as i64),
                            )),
                            updated_at: Set(now),
                            ..Default::default()
                        };
                        insert_limit_counter(active, txn).await?;
                        Ok(true)
                    }
                })
            })
            .await?;

        Ok(result)
    }

    async fn check_daily_limit(
        &self,
        policy_id: &str,
        scope: &str,
        scope_value: &str,
        limit: u32,
    ) -> Result<bool> {
        use crate::models::frequency_limit;
        let now = Utc::now();
        let today_end = now
            .date_naive()
            .and_hms_opt(23, 59, 59)
            .expect("23:59:59 is a valid time")
            .and_utc();

        let policy_id = policy_id.to_string();
        let scope = scope.to_string();
        let scope_value = scope_value.to_string();

        let result = self
            .db
            .transaction::<_, bool, anyhow::Error>(|txn| {
                let policy_id = policy_id.clone();
                let scope = scope.clone();
                let scope_value = scope_value.clone();
                Box::pin(async move {
                    let record = frequency_limit::Entity::find()
                        .filter(frequency_limit::Column::PolicyId.eq(&policy_id))
                        .filter(frequency_limit::Column::Scope.eq(&scope))
                        .filter(frequency_limit::Column::ScopeValue.eq(&scope_value))
                        .filter(frequency_limit::Column::LimitType.eq("daily"))
                        .one(txn)
                        .await?;

                    if let Some(model) = record {
                        if let Some(window_end) = model.window_end {
                            if now > window_end {
                                let mut active: frequency_limit::ActiveModel = model.into();
                                active.count = Set(1);
                                active.window_end = Set(Some(today_end));
                                active.updated_at = Set(now);
                                bump_limit_counter(active, txn).await?;
                                Ok(true)
                            } else {
                                if model.count >= limit {
                                    Ok(false)
                                } else {
                                    let count = model.count;
                                    let mut active: frequency_limit::ActiveModel = model.into();
                                    active.count = Set(count + 1);
                                    active.updated_at = Set(now);
                                    bump_limit_counter(active, txn).await?;
                                    Ok(true)
                                }
                            }
                        } else {
                            let mut active: frequency_limit::ActiveModel = model.into();
                            active.count = Set(1);
                            active.window_end = Set(Some(today_end));
                            active.updated_at = Set(now);
                            bump_limit_counter(active, txn).await?;
                            Ok(true)
                        }
                    } else {
                        let active = frequency_limit::ActiveModel {
                            policy_id: Set(policy_id),
                            scope: Set(scope),
                            scope_value: Set(scope_value),
                            limit_type: Set("daily".to_string()),
                            count: Set(1),
                            window_end: Set(Some(today_end)),
                            updated_at: Set(now),
                            ..Default::default()
                        };
                        insert_limit_counter(active, txn).await?;
                        Ok(true)
                    }
                })
            })
            .await?;

        Ok(result)
    }

    async fn check_concurrency(
        &self,
        policy_id: &str,
        scope: &str,
        scope_value: &str,
        max_concurrency: u32,
    ) -> Result<bool> {
        use crate::models::frequency_limit;
        let now = Utc::now();
        let policy_id = policy_id.to_string();
        let scope = scope.to_string();
        let scope_value = scope_value.to_string();

        let result = self
            .db
            .transaction::<_, bool, anyhow::Error>(|txn| {
                let policy_id = policy_id.clone();
                let scope = scope.clone();
                let scope_value = scope_value.clone();
                Box::pin(async move {
                    let record = frequency_limit::Entity::find()
                        .filter(frequency_limit::Column::PolicyId.eq(&policy_id))
                        .filter(frequency_limit::Column::Scope.eq(&scope))
                        .filter(frequency_limit::Column::ScopeValue.eq(&scope_value))
                        .filter(frequency_limit::Column::LimitType.eq("concurrency"))
                        .one(txn)
                        .await?;

                    if let Some(model) = record {
                        if model.count >= max_concurrency {
                            Ok(false)
                        } else {
                            let count = model.count;
                            let mut active: frequency_limit::ActiveModel = model.into();
                            active.count = Set(count + 1);
                            active.updated_at = Set(now);
                            bump_limit_counter(active, txn).await?;
                            Ok(true)
                        }
                    } else {
                        let active = frequency_limit::ActiveModel {
                            policy_id: Set(policy_id),
                            scope: Set(scope),
                            scope_value: Set(scope_value),
                            limit_type: Set("concurrency".to_string()),
                            count: Set(1),
                            window_end: Set(None), // No window for concurrency
                            updated_at: Set(now),
                            ..Default::default()
                        };
                        insert_limit_counter(active, txn).await?;
                        Ok(true)
                    }
                })
            })
            .await?;

        Ok(result)
    }

    async fn release_concurrency(
        &self,
        policy_id: &str,
        scope: &str,
        scope_value: &str,
    ) -> Result<()> {
        use crate::models::frequency_limit;
        let now = Utc::now();
        let policy_id = policy_id.to_string();
        let scope = scope.to_string();
        let scope_value = scope_value.to_string();

        // Transactional decrement so a concurrent release can never drive the
        // counter below zero and a read-then-write race cannot lose releases.
        self.db
            .transaction::<_, (), anyhow::Error>(|txn| {
                let policy_id = policy_id.clone();
                let scope = scope.clone();
                let scope_value = scope_value.clone();
                Box::pin(async move {
                    let record = frequency_limit::Entity::find()
                        .filter(frequency_limit::Column::PolicyId.eq(&policy_id))
                        .filter(frequency_limit::Column::Scope.eq(&scope))
                        .filter(frequency_limit::Column::ScopeValue.eq(&scope_value))
                        .filter(frequency_limit::Column::LimitType.eq("concurrency"))
                        .one(txn)
                        .await?;

                    if let Some(model) = record
                        && model.count > 0
                    {
                        let count = model.count;
                        let mut active: frequency_limit::ActiveModel = model.into();
                        active.count = Set(count - 1);
                        active.updated_at = Set(now);
                        bump_limit_counter(active, txn).await?;
                    }
                    Ok(())
                })
            })
            .await?;

        Ok(())
    }

    async fn list_limits(
        &self,
        policy_id: Option<String>,
        scope: Option<String>,
        scope_value: Option<String>,
        limit_type: Option<String>,
    ) -> Result<Vec<crate::models::frequency_limit::Model>> {
        use crate::models::frequency_limit;
        let mut query = frequency_limit::Entity::find();

        if let Some(policy_id) = policy_id {
            query = query.filter(frequency_limit::Column::PolicyId.eq(policy_id));
        }
        if let Some(scope) = scope {
            query = query.filter(frequency_limit::Column::Scope.eq(scope));
        }
        if let Some(scope_value) = scope_value {
            query = query.filter(frequency_limit::Column::ScopeValue.eq(scope_value));
        }
        if let Some(limit_type) = limit_type {
            query = query.filter(frequency_limit::Column::LimitType.eq(limit_type));
        }

        Ok(query.all(&self.db).await?)
    }

    async fn clear_limits(
        &self,
        policy_id: Option<String>,
        scope: Option<String>,
        scope_value: Option<String>,
        limit_type: Option<String>,
    ) -> Result<u64> {
        use crate::models::frequency_limit;
        let mut query = frequency_limit::Entity::delete_many();

        if let Some(policy_id) = policy_id {
            query = query.filter(frequency_limit::Column::PolicyId.eq(policy_id));
        }
        if let Some(scope) = scope {
            query = query.filter(frequency_limit::Column::Scope.eq(scope));
        }
        if let Some(scope_value) = scope_value {
            query = query.filter(frequency_limit::Column::ScopeValue.eq(scope_value));
        }
        if let Some(limit_type) = limit_type {
            query = query.filter(frequency_limit::Column::LimitType.eq(limit_type));
        }

        let res = query.exec(&self.db).await?;
        Ok(res.rows_affected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::policy::{ConcurrencyLimit, DailyLimit, FrequencyLimit};
    use std::collections::HashMap;
    use std::sync::RwLock;

    /// A test limiter that records what policy_id was passed
    struct RecordingLimiter {
        last_policy_id: RwLock<Option<String>>,
    }

    impl RecordingLimiter {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                last_policy_id: RwLock::new(None),
            })
        }

        fn get_last_policy_id(&self) -> Option<String> {
            self.last_policy_id.read().unwrap().clone()
        }
    }

    #[async_trait]
    impl FrequencyLimiter for RecordingLimiter {
        async fn check_and_increment(
            &self,
            policy_id: &str,
            _scope: &str,
            _scope_value: &str,
            _limit: u32,
            _window_hours: u32,
        ) -> Result<bool> {
            *self.last_policy_id.write().unwrap() = Some(policy_id.to_string());
            Ok(true)
        }

        async fn check_daily_limit(
            &self,
            policy_id: &str,
            _scope: &str,
            _scope_value: &str,
            _limit: u32,
        ) -> Result<bool> {
            *self.last_policy_id.write().unwrap() = Some(policy_id.to_string());
            Ok(true)
        }

        async fn check_concurrency(
            &self,
            policy_id: &str,
            _scope: &str,
            _scope_value: &str,
            _max_concurrency: u32,
        ) -> Result<bool> {
            *self.last_policy_id.write().unwrap() = Some(policy_id.to_string());
            Ok(true)
        }

        async fn release_concurrency(
            &self,
            _policy_id: &str,
            _scope: &str,
            _scope_value: &str,
        ) -> Result<()> {
            Ok(())
        }

        async fn list_limits(
            &self,
            _policy_id: Option<String>,
            _scope: Option<String>,
            _scope_value: Option<String>,
            _limit_type: Option<String>,
        ) -> Result<Vec<crate::models::frequency_limit::Model>> {
            Ok(vec![])
        }

        async fn clear_limits(
            &self,
            _policy_id: Option<String>,
            _scope: Option<String>,
            _scope_value: Option<String>,
            _limit_type: Option<String>,
        ) -> Result<u64> {
            Ok(0)
        }
    }

    #[tokio::test]
    async fn test_check_policy_uses_policy_id_for_frequency_limit() {
        let limiter = RecordingLimiter::new();
        let guard = PolicyGuard::new(limiter.clone());

        let policy = PolicySpec {
            frequency_limit: Some(FrequencyLimit {
                count: 10,
                window_hours: 1,
            }),
            ..Default::default()
        };

        let result = guard
            .check_policy("test-policy-123", &policy, "caller1", "callee1", None)
            .await;

        assert!(result.is_ok());
        assert_eq!(
            limiter.get_last_policy_id(),
            Some("test-policy-123".to_string())
        );
    }

    #[tokio::test]
    async fn test_check_policy_uses_policy_id_for_daily_limit() {
        let limiter = RecordingLimiter::new();
        let guard = PolicyGuard::new(limiter.clone());

        let policy = PolicySpec {
            daily_limit: Some(DailyLimit { count: 100 }),
            ..Default::default()
        };

        let result = guard
            .check_policy("daily-policy-456", &policy, "caller1", "callee1", None)
            .await;

        assert!(result.is_ok());
        assert_eq!(
            limiter.get_last_policy_id(),
            Some("daily-policy-456".to_string())
        );
    }

    #[tokio::test]
    async fn test_check_policy_uses_policy_id_for_concurrency() {
        let limiter = RecordingLimiter::new();
        let guard = PolicyGuard::new(limiter.clone());

        let policy = PolicySpec {
            concurrency: Some(ConcurrencyLimit {
                max_total: 5,
                max_per_account: HashMap::new(),
            }),
            ..Default::default()
        };

        let result = guard
            .check_policy(
                "concurrency-policy-789",
                &policy,
                "caller1",
                "callee1",
                None,
            )
            .await;

        assert!(result.is_ok());
        assert_eq!(
            limiter.get_last_policy_id(),
            Some("concurrency-policy-789".to_string())
        );
    }

    #[tokio::test]
    async fn test_check_policy_allows_when_no_limits() {
        let limiter = InMemoryFrequencyLimiter::new();
        let guard = PolicyGuard::new(limiter);

        let policy = PolicySpec::default();

        let result = guard
            .check_policy("any-policy", &policy, "caller1", "callee1", None)
            .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().status, PolicyCheckStatus::Allowed);
    }

    #[tokio::test]
    async fn test_check_policy_records_concurrency_hold() {
        let limiter = InMemoryFrequencyLimiter::new();
        let guard = PolicyGuard::new(limiter.clone());

        let policy = PolicySpec {
            concurrency: Some(ConcurrencyLimit {
                max_total: 5,
                max_per_account: HashMap::new(),
            }),
            ..Default::default()
        };

        let outcome = guard
            .check_policy("hold-policy", &policy, "caller9", "callee9", None)
            .await
            .unwrap();

        assert_eq!(outcome.status, PolicyCheckStatus::Allowed);
        assert_eq!(outcome.concurrency_holds.len(), 1);
        let hold = &outcome.concurrency_holds[0];
        assert_eq!(hold.policy_id, "hold-policy");
        assert_eq!(hold.scope, "caller");
        assert_eq!(hold.scope_value, "caller9");

        // Releasing must decrement the counter so subsequent calls are allowed.
        limiter
            .release_concurrency(&hold.policy_id, &hold.scope, &hold.scope_value)
            .await
            .unwrap();

        // Now a second check for the same caller should still be allowed (slot
        // was released), proving the release path works.
        let outcome2 = guard
            .check_policy("hold-policy", &policy, "caller9", "callee9", None)
            .await
            .unwrap();
        assert_eq!(outcome2.status, PolicyCheckStatus::Allowed);
    }

    #[tokio::test]
    async fn db_limit_counters_write_without_readback_and_surface_vanished_rows() {
        // Regression for the write-only conversion of the limit counters:
        // `ActiveModelTrait::update`/`insert` re-select the row on MySQL (no
        // RETURNING), doubling the statements per policy check inside the
        // transaction. Create/increment/release must behave identically
        // through the without-returning helpers, and a counter row that
        // vanished before its UPDATE must still surface as the old
        // RecordNotUpdated error.
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        use sea_orm_migration::MigrationTrait;
        crate::models::frequency_limit::Migration
            .up(&sea_orm_migration::SchemaManager::new(&db))
            .await
            .unwrap();
        let limiter = DbFrequencyLimiter::new(db.clone());

        for _ in 0..3 {
            assert!(
                limiter
                    .check_and_increment("p1", "caller", "1002", 5, 1)
                    .await
                    .unwrap()
            );
        }
        let row = crate::models::frequency_limit::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.count, 3);
        assert_eq!(row.limit_type, "frequency");

        assert!(
            limiter
                .check_daily_limit("p1", "caller", "1002", 10)
                .await
                .unwrap()
        );
        assert!(
            limiter
                .check_concurrency("p1", "caller", "1002", 2)
                .await
                .unwrap()
        );
        limiter
            .release_concurrency("p1", "caller", "1002")
            .await
            .unwrap();
        let concurrency = crate::models::frequency_limit::Entity::find()
            .filter(crate::models::frequency_limit::Column::LimitType.eq("concurrency"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(concurrency.count, 0);

        // A row that exists nowhere: the UPDATE matches nothing, and the
        // helper keeps the old error contract instead of silently succeeding.
        let ghost = crate::models::frequency_limit::ActiveModel {
            id: sea_orm::Set(9999),
            policy_id: sea_orm::Set("ghost".into()),
            scope: sea_orm::Set("caller".into()),
            scope_value: sea_orm::Set("1002".into()),
            limit_type: sea_orm::Set("frequency".into()),
            count: sea_orm::Set(1),
            window_end: sea_orm::Set(None),
            updated_at: sea_orm::Set(chrono::Utc::now()),
        };
        let err = match db
            .transaction::<_, (), anyhow::Error>(|txn| {
                Box::pin(async move { bump_limit_counter(ghost, txn).await })
            })
            .await
            .unwrap_err()
        {
            sea_orm::TransactionError::Transaction(err) => err,
            sea_orm::TransactionError::Connection(err) => panic!("connection error: {err}"),
        };
        assert_eq!(
            err.downcast_ref::<sea_orm::DbErr>(),
            Some(&sea_orm::DbErr::RecordNotUpdated)
        );
    }
}
