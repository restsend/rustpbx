use arc_swap::ArcSwap;
use chrono::Utc;
use crate::config::{BanConfig, SecurityConfig};
use rustpbx_models::security_ban::{self, Entity as Bans, Model as BanRecord};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::warn;

pub type NowFn = Arc<dyn Fn() -> Instant + Send + Sync>;

const EVENT_RING_CAP: usize = 200;
const PENDING_CHALLENGES_PER_IP: usize = 64;
const PENDING_MAP_SOFT_CAP: usize = 4096;
const CHALLENGE_RATE_WINDOW_SECS: u64 = 60;

#[derive(Debug, Clone)]
pub struct AlertsConfig {
    pub webhook_url: Option<String>,
}

/// Observation of a security state change (local or replicated from a peer).
/// Streamed to the console over SSE and kept in a small in-memory ring buffer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityEvent {
    /// "ban" | "release" | "release_all"
    pub action: String,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub last_username: Option<String>,
    #[serde(default)]
    pub last_method: Option<String>,
    #[serde(default)]
    pub offense_count: Option<i32>,
    #[serde(default)]
    pub banned_until: Option<i64>,
    #[serde(default)]
    pub actor: Option<String>,
    #[serde(default)]
    pub at: i64,
    #[serde(default)]
    pub node: Option<String>,
}

#[derive(Debug, Clone)]
struct PendingChallenge {
    call_id: String,
    issued_at: Instant,
}

#[derive(Default)]
struct Counters {
    auth_failures: AtomicU64,
    challenges_issued: AtomicU64,
    challenge_failures: AtomicU64,
    banned_requests_aborted: AtomicU64,
    bans_applied: AtomicU64,
    bans_released: AtomicU64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct SecurityCountersSnapshot {
    pub auth_failures_total: u64,
    pub challenges_issued_total: u64,
    pub challenge_failures_total: u64,
    pub banned_requests_aborted_total: u64,
    pub bans_applied_total: u64,
    pub bans_released_total: u64,
    pub pending_challenges: usize,
    pub challenge_rate_per_min: usize,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct LadderBucket {
    pub label: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SecuritySummary {
    pub enabled: bool,
    pub max_failures: u32,
    pub window_secs: u64,
    pub ban_durations_secs: Vec<u64>,
    pub challenge_settle_secs: u64,
    pub reconcile_interval_secs: u64,
    pub protected_cidrs: Vec<String>,
    pub webhook_configured: bool,
    pub node_id: String,
    pub stats: SecurityCountersSnapshot,
    pub active_bans: usize,
    pub total_bans: u64,
    pub released_bans: u64,
    pub top_offenders: Vec<BanRecord>,
    pub ladder: Vec<LadderBucket>,
}

pub struct BanStore {
    db: DatabaseConnection,
    config: ArcSwap<BanConfig>,
    webhook_url: ArcSwap<Option<String>>,
    mail: parking_lot::RwLock<Option<(Arc<dyn crate::mail::MailTransport>, Vec<String>)>>,
    branding: parking_lot::RwLock<Option<Arc<dyn crate::branding::BrandingProvider>>>,
    http: reqwest::Client,
    banned: ArcSwap<HashMap<IpAddr, Instant>>,
    failures: DashMap<IpAddr, VecDeque<Instant>>,
    pending_challenges: DashMap<IpAddr, VecDeque<PendingChallenge>>,
    now: NowFn,
    cluster_sync: parking_lot::RwLock<Option<crate::proxy::cluster_sync::ClusterSync>>,
    events: parking_lot::Mutex<VecDeque<SecurityEvent>>,
    event_tx: broadcast::Sender<SecurityEvent>,
    challenge_times: parking_lot::Mutex<VecDeque<Instant>>,
    counters: Counters,
    node_id: String,
}

impl BanStore {
    fn new(
        db: DatabaseConnection,
        config: BanConfig,
        webhook_url: Option<String>,
        mail: Option<(Arc<dyn crate::mail::MailTransport>, Vec<String>)>,
        now: NowFn,
    ) -> Self {
        let (event_tx, _) = broadcast::channel(256);
        Self {
            db,
            config: ArcSwap::from_pointee(config),
            webhook_url: ArcSwap::from_pointee(webhook_url),
            mail: parking_lot::RwLock::new(mail),
            branding: parking_lot::RwLock::new(None),
            http: reqwest::Client::new(),
            banned: ArcSwap::from_pointee(HashMap::new()),
            failures: DashMap::new(),
            pending_challenges: DashMap::new(),
            now,
            cluster_sync: parking_lot::RwLock::new(None),
            events: parking_lot::Mutex::new(VecDeque::new()),
            event_tx,
            challenge_times: parking_lot::Mutex::new(VecDeque::new()),
            counters: Counters::default(),
            node_id: crate::utils::instance_id(),
        }
    }

    pub async fn load(
        db: DatabaseConnection,
        config: BanConfig,
        webhook_url: Option<String>,
        mail: Option<(Arc<dyn crate::mail::MailTransport>, Vec<String>)>,
    ) -> anyhow::Result<Arc<Self>> {
        let store = Self::new(
            db,
            config,
            webhook_url,
            mail,
            Arc::new(Instant::now),
        );
        store.reload_from_db().await?;
        Ok(Arc::new(store))
    }

    pub fn with_clock(
        db: DatabaseConnection,
        config: BanConfig,
        webhook_url: Option<String>,
        now: NowFn,
    ) -> Self {
        Self::new(db, config, webhook_url, None, now)
    }

    pub fn with_branding(
        self: Arc<Self>,
        provider: Option<Arc<dyn crate::branding::BrandingProvider>>,
    ) -> Arc<Self> {
        *self.branding.write() = provider;
        self
    }

    pub fn with_mail(
        mut self,
        transport: Arc<dyn crate::mail::MailTransport>,
        recipients: Vec<String>,
    ) -> Self {
        *self.mail.get_mut() = Some((transport, recipients));
        self
    }

    pub fn set_cluster_sync(&self, sync: crate::proxy::cluster_sync::ClusterSync) {
        *self.cluster_sync.write() = Some(sync);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SecurityEvent> {
        self.event_tx.subscribe()
    }

    pub fn recent_events(&self, limit: usize) -> Vec<SecurityEvent> {
        let ring = self.events.lock();
        let skip = ring.len().saturating_sub(limit);
        ring.iter().skip(skip).cloned().collect()
    }

    fn emit_event(&self, event: SecurityEvent) {
        {
            let mut ring = self.events.lock();
            if ring.len() >= EVENT_RING_CAP {
                ring.pop_front();
            }
            ring.push_back(event.clone());
        }
        let _ = self.event_tx.send(event);
    }

    fn broadcast_cluster_event(&self, event: &SecurityEvent) {
        let sync = self.cluster_sync.read().clone();
        if let Some(sync) = sync {
            let subject = event.ip.clone().unwrap_or_else(|| "all".to_string());
            sync.broadcast(
                crate::proxy::cluster_event::event_etags::SECURITY_BAN,
                &subject,
                event,
            );
        }
    }

    pub async fn reload(&self) -> anyhow::Result<()> {
        self.reload_from_db().await
    }

    fn active_map(
        &self,
        cfg: &BanConfig,
        active: Vec<BanRecord>,
    ) -> HashMap<IpAddr, Instant> {
        let mut map = HashMap::new();
        for record in active {
            if let Ok(ip) = record.ip.parse::<IpAddr>() {
                if self.is_protected_with(cfg, &ip) {
                    continue;
                }
                let until_instant = self.instant_from_unix(record.banned_until);
                map.insert(ip, until_instant);
            }
        }
        map
    }

    async fn load_active_rows(&self) -> anyhow::Result<Vec<BanRecord>> {
        let now_ts = Utc::now().timestamp();
        Bans::find()
            .filter(security_ban::Column::BannedUntil.gt(now_ts))
            .filter(security_ban::Column::ReleasedAt.is_null())
            .all(&self.db)
            .await
            .map_err(Into::into)
    }

    async fn reload_from_db(&self) -> anyhow::Result<()> {
        let cfg = self.config.load();
        let active = self.load_active_rows().await?;
        let map = self.active_map(&cfg, active);
        self.banned.store(Arc::new(map));
        self.retain_unprotected_state(&cfg);
        Ok(())
    }

    fn retain_unprotected_state(&self, cfg: &BanConfig) {
        if cfg.protected_cidrs.is_empty() {
            return;
        }
        self.failures.retain(|ip, _| !self.is_protected_with(cfg, ip));
        self.pending_challenges
            .retain(|ip, _| !self.is_protected_with(cfg, ip));
    }

    fn instant_from_unix(&self, ts: i64) -> Instant {
        let now_unix = Utc::now().timestamp();
        let delta = (ts - now_unix).max(0) as u64;
        (self.now)() + Duration::from_secs(delta)
    }

    pub fn is_banned(&self, ip: &IpAddr) -> bool {
        let cfg = self.config.load();
        if !cfg.enabled || self.is_protected_with(&cfg, ip) {
            return false;
        }
        let map = self.banned.load();
        match map.get(ip) {
            Some(until) => (self.now)() < *until,
            None => false,
        }
    }

    fn is_protected_with(&self, cfg: &BanConfig, ip: &IpAddr) -> bool {
        cfg.protected_cidrs
            .iter()
            .any(|cidr| cidr_contains(cidr, ip))
    }

    pub fn validate_security_config(security: &SecurityConfig) -> anyhow::Result<()> {
        let bans = &security.bans;
        if bans.max_failures == 0 {
            anyhow::bail!("security.bans.max_failures must be >= 1");
        }
        if bans.window_secs == 0 {
            anyhow::bail!("security.bans.window_secs must be >= 1");
        }
        for duration in &bans.ban_durations_secs {
            if *duration == 0 {
                anyhow::bail!("security.bans.ban_durations_secs entries must be >= 1");
            }
        }
        for cidr in &bans.protected_cidrs {
            parse_cidr(cidr)
                .ok_or_else(|| anyhow::anyhow!("invalid protected CIDR: {cidr}"))?;
        }
        if let Some(url) = security
            .alerts
            .webhook_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            let parsed = reqwest::Url::parse(url)
                .map_err(|e| anyhow::anyhow!("invalid security.alerts.webhook_url: {e}"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                anyhow::bail!("security.alerts.webhook_url must use http or https");
            }
        }
        Ok(())
    }

    /// Hot-apply a new `[security]` (+ `[mail]` alert transport) configuration.
    /// Validates first and reads the active ban rows before mutating live state
    /// so an invalid config or failed read leaves everything untouched.
    pub async fn apply_config(
        &self,
        security: &SecurityConfig,
        mail: Option<(Arc<dyn crate::mail::MailTransport>, Vec<String>)>,
    ) -> anyhow::Result<()> {
        Self::validate_security_config(security)?;
        let active = self.load_active_rows().await?;
        let new_map = self.active_map(&security.bans, active);
        let webhook = security
            .alerts
            .webhook_url
            .clone()
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty());
        self.config.store(Arc::new(security.bans.clone()));
        self.webhook_url.store(Arc::new(webhook));
        *self.mail.write() = mail;
        self.banned.store(Arc::new(new_map));
        self.retain_unprotected_state(&security.bans);
        if security.bans.challenge_settle_secs == 0 {
            self.pending_challenges.clear();
        }
        Ok(())
    }

    fn clear_ip_transient(&self, ip: &IpAddr) {
        self.failures.remove(ip);
        self.pending_challenges.remove(ip);
    }

    fn clear_all_transient(&self) {
        self.failures.clear();
        self.pending_challenges.clear();
    }

    pub async fn record_auth_failure(&self, ip: IpAddr, username: &str, method: &str) {
        let cfg = self.config.load();
        if !cfg.enabled || self.is_protected_with(&cfg, &ip) {
            return;
        }
        self.counters.auth_failures.fetch_add(1, Ordering::Relaxed);
        metrics::counter!("rustpbx_security_auth_failures_total").increment(1);
        let now = (self.now)();
        let window = Duration::from_secs(cfg.window_secs);
        let (count, reached) = match self.failures.entry(ip) {
            dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                let queue = entry.get_mut();
                while let Some(front) = queue.front() {
                    if now.duration_since(*front) > window {
                        queue.pop_front();
                    } else {
                        break;
                    }
                }
                queue.push_back(now);
                let count = queue.len() as u32;
                let reached = count >= cfg.max_failures;
                if reached {
                    // Atomic with the threshold check: a concurrent caller
                    // cannot append into the same bucket before the entry is
                    // consumed.
                    entry.remove();
                }
                (count, reached)
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                let queue = entry.insert(VecDeque::from([now]));
                let count = queue.len() as u32;
                let reached = count >= cfg.max_failures;
                if reached {
                    drop(queue);
                    self.failures.remove(&ip);
                }
                (count, reached)
            }
        };
        if reached {
            if let Err(e) = self.apply_ban(ip, username, method).await {
                tracing::error!(%ip, error = %e, "failed to persist ban");
            }
        } else {
            tracing::warn!(
                %ip,
                count,
                threshold = cfg.max_failures,
                username,
                "auth failure recorded"
            );
        }
    }

    /// Record an unauthenticated 401/407 challenge keyed by source IP + Call-ID.
    /// The pending entry is cancelled when the same Call-ID later authenticates
    /// successfully; otherwise `enforce_ip` promotes it to an auth failure after
    /// `challenge_settle_secs`.
    pub fn record_challenge(&self, ip: IpAddr, call_id: &str) {
        let cfg = self.config.load();
        if !cfg.enabled || self.is_protected_with(&cfg, &ip) || self.is_banned(&ip) {
            return;
        }
        self.counters
            .challenges_issued
            .fetch_add(1, Ordering::Relaxed);
        metrics::counter!("rustpbx_security_challenge_issued_total").increment(1);

        let now = (self.now)();
        {
            let mut times = self.challenge_times.lock();
            while let Some(front) = times.front() {
                if now.duration_since(*front) > Duration::from_secs(CHALLENGE_RATE_WINDOW_SECS) {
                    times.pop_front();
                } else {
                    break;
                }
            }
            times.push_back(now);
            if times.len() > 10000 {
                times.pop_front();
            }
        }

        if cfg.challenge_settle_secs == 0 {
            return;
        }

        if self.pending_challenges.len() > PENDING_MAP_SOFT_CAP {
            self.prune_stale_pending_map(&cfg, now);
        }

        let mut entry = self.pending_challenges.entry(ip).or_insert_with(VecDeque::new);
        if entry.iter().any(|p| p.call_id == call_id) {
            return;
        }
        while entry.len() >= PENDING_CHALLENGES_PER_IP {
            entry.pop_front();
        }
        entry.push_back(PendingChallenge {
            call_id: call_id.to_string(),
            issued_at: now,
        });
    }

    fn prune_stale_pending_map(&self, cfg: &BanConfig, now: Instant) {
        let settle = Duration::from_secs(cfg.challenge_settle_secs);
        if settle.is_zero() {
            return;
        }
        self.pending_challenges.retain(|_, queue| {
            while let Some(front) = queue.front() {
                if now.duration_since(front.issued_at) > settle {
                    queue.pop_front();
                } else {
                    break;
                }
            }
            !queue.is_empty()
        });
    }

    pub fn cancel_challenge(&self, ip: &IpAddr, call_id: &str) {
        if self.pending_challenges.is_empty() {
            return;
        }
        if let Some(mut entry) = self.pending_challenges.get_mut(ip) {
            entry.retain(|p| p.call_id != call_id);
            let empty = entry.is_empty();
            drop(entry);
            if empty {
                self.pending_challenges.remove(ip);
            }
        }
    }

    async fn promote_expired_challenges(&self, ip: IpAddr, cfg: &BanConfig) {
        let settle_secs = cfg.challenge_settle_secs;
        if settle_secs == 0 {
            return;
        }
        let now = (self.now)();
        let settle = Duration::from_secs(settle_secs);
        let expired: Vec<String> = match self.pending_challenges.get_mut(&ip) {
            Some(mut entry) => {
                let mut expired = Vec::new();
                entry.retain(|p| {
                    if now.duration_since(p.issued_at) >= settle {
                        expired.push(p.call_id.clone());
                        false
                    } else {
                        true
                    }
                });
                let empty = entry.is_empty();
                drop(entry);
                if empty {
                    self.pending_challenges.remove(&ip);
                }
                expired
            }
            None => return,
        };
        for _ in expired {
            self.counters
                .challenge_failures
                .fetch_add(1, Ordering::Relaxed);
            metrics::counter!("rustpbx_security_challenge_unmatched_total").increment(1);
            self.record_auth_failure(ip, "unanswered_challenge", "CHALLENGE")
                .await;
            if self.is_banned(&ip) {
                break;
            }
        }
    }

    /// Promote expired unauthenticated challenges for `ip` and return whether
    /// the source is currently banned. Called at the top of AuthModule before
    /// any authentication work.
    pub async fn enforce_ip(&self, ip: IpAddr) -> bool {
        let cfg = self.config.load();
        if !cfg.enabled || self.is_protected_with(&cfg, &ip) {
            return false;
        }
        self.promote_expired_challenges(ip, &cfg).await;
        self.is_banned(&ip)
    }

    pub fn record_banned_abort(&self) {
        self.counters
            .banned_requests_aborted
            .fetch_add(1, Ordering::Relaxed);
        metrics::counter!("rustpbx_security_banned_requests_aborted_total").increment(1);
    }

    async fn apply_ban(
        &self,
        ip: IpAddr,
        username: &str,
        method: &str,
    ) -> anyhow::Result<()> {
        let cfg = self.config.load();
        let now_ts = Utc::now().timestamp();
        let prior = Bans::find_by_id(ip.to_string()).one(&self.db).await?;
        let (offense_count, created_at) = match &prior {
            Some(existing) => (existing.offense_count + 1, existing.created_at),
            None => (1, now_ts),
        };
        let durations = if cfg.ban_durations_secs.is_empty() {
            vec![3600u64, 86400, 604800]
        } else {
            cfg.ban_durations_secs.clone()
        };
        let index = ((offense_count - 1) as usize).min(durations.len() - 1);
        let duration = durations[index];
        let until_ts = now_ts + duration as i64;

        let active_model = security_ban::ActiveModel {
            ip: Set(ip.to_string()),
            reason: Set("auth_failures".to_string()),
            last_username: Set(Some(username.to_string())),
            last_method: Set(Some(method.to_string())),
            offense_count: Set(offense_count),
            banned_until: Set(until_ts),
            created_at: Set(created_at),
            released_at: Set(None),
            released_by: Set(None),
        };
        Bans::insert(active_model)
            .on_conflict(
                sea_orm::sea_query::OnConflict::column(security_ban::Column::Ip)
                    .update_columns([
                        security_ban::Column::Reason,
                        security_ban::Column::LastUsername,
                        security_ban::Column::LastMethod,
                        security_ban::Column::OffenseCount,
                        security_ban::Column::BannedUntil,
                        security_ban::Column::ReleasedAt,
                        security_ban::Column::ReleasedBy,
                    ])
                    .to_owned(),
            )
            .exec(&self.db)
            .await?;

        let until_instant = self.instant_from_unix(until_ts);
        self.banned.rcu(|current| {
            let mut map = HashMap::clone(current);
            map.insert(ip, until_instant);
            map
        });
        self.clear_ip_transient(&ip);
        self.counters.bans_applied.fetch_add(1, Ordering::Relaxed);
        metrics::counter!("rustpbx_security_bans_applied_total").increment(1);
        metrics::gauge!("rustpbx_security_active_bans").set(self.banned.load().len() as f64);

        tracing::warn!(
            %ip,
            offense_count,
            ban_hours = duration / 3600,
            username,
            "source banned after repeated auth failures"
        );
        let event = SecurityEvent {
            action: "ban".to_string(),
            ip: Some(ip.to_string()),
            reason: Some("auth_failures".to_string()),
            last_username: Some(username.to_string()),
            last_method: Some(method.to_string()),
            offense_count: Some(offense_count),
            banned_until: Some(until_ts),
            actor: None,
            at: now_ts,
            node: Some(self.node_id.clone()),
        };
        self.emit_event(event.clone());
        self.broadcast_cluster_event(&event);
        self.emit_alert(serde_json::json!({
            "type": "auth_ban",
            "ip": ip.to_string(),
            "username": username,
            "method": method,
            "offense_count": offense_count,
            "banned_until": until_ts,
        }));
        Ok(())
    }

    pub async fn apply_cluster_event(&self, event: SecurityEvent) {
        match event.action.as_str() {
            "release" => {
                if let Some(ip) = event
                    .ip
                    .as_deref()
                    .and_then(|s| s.parse::<IpAddr>().ok())
                {
                    self.clear_ip_transient(&ip);
                }
            }
            "release_all" => self.clear_all_transient(),
            _ => {}
        }
        if let Err(e) = self.reload_from_db().await {
            warn!(error = %e, action = %event.action, "cluster security ban reload failed");
        }
        // Apply the event payload on top of the DB reload so clusters without a
        // shared security_ban table stay consistent too.
        match event.action.as_str() {
            "ban" => {
                if let (Some(ip), Some(until_ts)) = (
                    event.ip.as_deref().and_then(|s| s.parse::<IpAddr>().ok()),
                    event.banned_until,
                ) {
                    let cfg = self.config.load();
                    if cfg.enabled && !self.is_protected_with(&cfg, &ip) {
                        let until = self.instant_from_unix(until_ts);
                        self.banned.rcu(|current| {
                            let mut map = HashMap::clone(current);
                            map.insert(ip, until);
                            map
                        });
                    }
                }
            }
            "release" => {
                if let Some(ip) = event
                    .ip
                    .as_deref()
                    .and_then(|s| s.parse::<IpAddr>().ok())
                {
                    self.banned.rcu(|current| {
                        let mut map = HashMap::clone(current);
                        map.remove(&ip);
                        map
                    });
                }
            }
            "release_all" => self.banned.store(Arc::new(HashMap::new())),
            _ => {}
        }
        self.emit_event(event);
    }

    fn emit_alert(&self, payload: serde_json::Value) {
        self.emit_webhook_alert(&payload);
        self.emit_mail_alert(&payload);
    }

    fn emit_mail_alert(&self, payload: &serde_json::Value) {
        let Some((transport, recipients)) = self.mail.read().clone() else {
            return;
        };
        let alert_type = payload
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("alert");
        let ip = payload
            .get("ip")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let default_subject = format!("rustpbx {}: {}", alert_type, ip);
        let default_body = serde_json::to_string_pretty(payload).unwrap_or_default();
        let branding = self.branding.read().clone();
        let (subject, body) = match branding.as_ref().and_then(|p| p.email_template()) {
            Some(template) => {
                let vars = [
                    ("alert_type", alert_type),
                    ("ip", ip),
                    ("payload", default_body.as_str()),
                ];
                let rendered_subject = crate::mail::render_template(&template.subject, &vars);
                let rendered_body = crate::mail::render_template(&template.body, &vars);
                let subject = if rendered_subject.is_empty() {
                    default_subject.clone()
                } else {
                    rendered_subject
                };
                let body = if rendered_body.is_empty() {
                    default_body.clone()
                } else {
                    rendered_body
                };
                (subject, body)
            }
            None => (default_subject.clone(), default_body.clone()),
        };
        crate::utils::spawn(async move {
            for delay_secs in [1u64, 5u64, 15u64] {
                let mut mail = crate::mail::OutboundMail {
                    to: recipients.clone(),
                    subject: subject.clone(),
                    body: body.clone(),
                    from_name: None,
                    footer: None,
                    attachments: Vec::new(),
                };
                crate::mail::apply_brand(&mut mail, branding.as_ref());
                match transport.send(&mail).await {
                    Ok(()) => return,
                    Err(e) => {
                        tracing::warn!(error = %e, "alert mail send failed");
                    }
                }
                tokio::time::sleep(Duration::from_secs(delay_secs)).await;
            }
            tracing::error!("alert mail delivery abandoned after retries");
        });
    }

    fn emit_webhook_alert(&self, payload: &serde_json::Value) {
        let url = self.webhook_url.load();
        let Some(url) = url.as_ref().clone() else {
            return;
        };
        let http = self.http.clone();
        let payload = payload.clone();
        crate::utils::spawn(async move {
            for delay_secs in [1u64, 5u64, 15u64] {
                match http.post(&url).json(&payload).send().await {
                    Ok(resp) if resp.status().is_success() => return,
                    Ok(resp) => {
                        tracing::warn!(status = %resp.status(), %url, "alert webhook non-success");
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, %url, "alert webhook post failed");
                    }
                }
                tokio::time::sleep(Duration::from_secs(delay_secs)).await;
            }
            tracing::error!(%url, "alert webhook delivery abandoned after retries");
        });
    }

    pub async fn list_active(&self) -> anyhow::Result<Vec<BanRecord>> {
        self.load_active_rows().await
    }

    pub async fn release(&self, ip: &str, released_by: &str) -> anyhow::Result<bool> {
        let now_ts = Utc::now().timestamp();
        let existing = Bans::find_by_id(ip.to_string()).one(&self.db).await?;
        let Some(existing) = existing else {
            return Ok(false);
        };
        if existing.released_at.is_some() || existing.banned_until <= now_ts {
            return Ok(false);
        }
        let mut active: security_ban::ActiveModel = existing.into();
        active.released_at = Set(Some(now_ts));
        active.released_by = Set(Some(released_by.to_string()));
        active.update(&self.db).await?;
        if let Ok(parsed) = ip.parse::<IpAddr>() {
            self.banned.rcu(|current| {
                let mut map = HashMap::clone(current);
                map.remove(&parsed);
                map
            });
            self.clear_ip_transient(&parsed);
        }
        self.counters.bans_released.fetch_add(1, Ordering::Relaxed);
        metrics::counter!("rustpbx_security_bans_released_total").increment(1);
        metrics::gauge!("rustpbx_security_active_bans").set(self.banned.load().len() as f64);
        tracing::info!(ip, released_by, "ban released");
        let event = SecurityEvent {
            action: "release".to_string(),
            ip: Some(ip.to_string()),
            actor: Some(released_by.to_string()),
            at: now_ts,
            node: Some(self.node_id.clone()),
            ..Default::default()
        };
        self.emit_event(event.clone());
        self.broadcast_cluster_event(&event);
        Ok(true)
    }

    pub async fn release_all(&self, released_by: &str) -> anyhow::Result<u64> {
        let now_ts = Utc::now().timestamp();
        let active = self.list_active().await?;
        let mut released = 0u64;
        for record in active {
            let ip = record.ip.clone();
            let mut active_model: security_ban::ActiveModel = record.into();
            active_model.released_at = Set(Some(now_ts));
            active_model.released_by = Set(Some(released_by.to_string()));
            active_model.update(&self.db).await?;
            released += 1;
            tracing::info!(%ip, released_by, "ban released (release-all)");
        }
        self.banned.store(Arc::new(HashMap::new()));
        self.clear_all_transient();
        self.counters
            .bans_released
            .fetch_add(released, Ordering::Relaxed);
        metrics::counter!("rustpbx_security_bans_released_total").increment(released);
        metrics::gauge!("rustpbx_security_active_bans").set(0.0);
        let event = SecurityEvent {
            action: "release_all".to_string(),
            actor: Some(released_by.to_string()),
            at: now_ts,
            node: Some(self.node_id.clone()),
            ..Default::default()
        };
        self.emit_event(event.clone());
        self.broadcast_cluster_event(&event);
        Ok(released)
    }

    pub fn is_enabled(&self) -> bool {
        self.config.load().enabled
    }

    pub fn config_snapshot(&self) -> BanConfig {
        self.config.load().as_ref().clone()
    }

    pub fn webhook_url_snapshot(&self) -> Option<String> {
        self.webhook_url.load().as_ref().clone()
    }

    pub fn counters_snapshot(&self) -> SecurityCountersSnapshot {
        let now = (self.now)();
        let mut times = self.challenge_times.lock();
        while let Some(front) = times.front() {
            if now.duration_since(*front) > Duration::from_secs(CHALLENGE_RATE_WINDOW_SECS) {
                times.pop_front();
            } else {
                break;
            }
        }
        let pending = self.pending_challenges.iter().map(|e| e.value().len()).sum();
        SecurityCountersSnapshot {
            auth_failures_total: self.counters.auth_failures.load(Ordering::Relaxed),
            challenges_issued_total: self.counters.challenges_issued.load(Ordering::Relaxed),
            challenge_failures_total: self
                .counters
                .challenge_failures
                .load(Ordering::Relaxed),
            banned_requests_aborted_total: self
                .counters
                .banned_requests_aborted
                .load(Ordering::Relaxed),
            bans_applied_total: self.counters.bans_applied.load(Ordering::Relaxed),
            bans_released_total: self.counters.bans_released.load(Ordering::Relaxed),
            pending_challenges: pending,
            challenge_rate_per_min: times.len(),
        }
    }

    pub async fn summary(&self) -> SecuritySummary {
        let cfg = self.config.load();
        let active = self.list_active().await.unwrap_or_default();
        let all_rows = Bans::find().all(&self.db).await.unwrap_or_default();
        let total_bans = all_rows.len() as u64;
        let released_bans = all_rows
            .iter()
            .filter(|r| r.released_at.is_some())
            .count() as u64;
        let mut top_offenders = active.clone();
        top_offenders.sort_by(|a, b| b.offense_count.cmp(&a.offense_count));
        top_offenders.truncate(5);
        let one = active.iter().filter(|r| r.offense_count <= 1).count();
        let two = active.iter().filter(|r| r.offense_count == 2).count();
        let three_plus = active.iter().filter(|r| r.offense_count >= 3).count();
        let ladder = vec![
            LadderBucket {
                label: "1".to_string(),
                count: one,
            },
            LadderBucket {
                label: "2".to_string(),
                count: two,
            },
            LadderBucket {
                label: "3+".to_string(),
                count: three_plus,
            },
        ];
        SecuritySummary {
            enabled: cfg.enabled,
            max_failures: cfg.max_failures,
            window_secs: cfg.window_secs,
            ban_durations_secs: cfg.ban_durations_secs.clone(),
            challenge_settle_secs: cfg.challenge_settle_secs,
            reconcile_interval_secs: cfg.reconcile_interval_secs,
            protected_cidrs: cfg.protected_cidrs.clone(),
            webhook_configured: self.webhook_url.load().is_some(),
            node_id: self.node_id.clone(),
            stats: self.counters_snapshot(),
            active_bans: active.len(),
            total_bans,
            released_bans,
            top_offenders,
            ladder,
        }
    }

    /// Background DB reconcile: picks up bans/releases missed by cluster
    /// broadcast or applied while this node was offline.
    pub fn start_reconcile_task(self: Arc<Self>, token: CancellationToken) {
        crate::utils::spawn(async move {
            loop {
                let interval = self.config.load().reconcile_interval_secs;
                let sleep_secs = if interval == 0 { 30 } else { interval };
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(sleep_secs)) => {}
                }
                if token.is_cancelled() {
                    break;
                }
                if self.config.load().reconcile_interval_secs == 0 {
                    continue;
                }
                if let Err(e) = self.reload_from_db().await {
                    warn!(error = %e, "security ban reconcile reload failed");
                } else {
                    metrics::gauge!("rustpbx_security_active_bans")
                        .set(self.banned.load().len() as f64);
                }
            }
        });
    }
}

impl Default for SecurityEvent {
    fn default() -> Self {
        Self {
            action: String::new(),
            ip: None,
            reason: None,
            last_username: None,
            last_method: None,
            offense_count: None,
            banned_until: None,
            actor: None,
            at: 0,
            node: None,
        }
    }
}

fn parse_cidr(cidr: &str) -> Option<ipnet::IpNet> {
    let trimmed = cidr.trim();
    trimmed
        .parse::<ipnet::IpNet>()
        .ok()
        .or_else(|| trimmed.parse::<IpAddr>().ok().map(ipnet::IpNet::from))
}

fn cidr_contains(cidr: &str, ip: &IpAddr) -> bool {
    parse_cidr(cidr).is_some_and(|net| net.contains(ip))
}

pub fn ip_from_source(source: &str) -> Option<IpAddr> {
    let trimmed = source.trim();
    let host_port = trimmed.rsplit_once(':').map(|(h, _)| h).unwrap_or(trimmed);
    let host = match host_port.rsplit_once(' ') {
        Some((_, host)) => host,
        None => host_port,
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.parse::<IpAddr>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpbx_models::migration::Migrator as ModelsMigrator;
    use sea_orm_migration::MigratorTrait;

    #[test]
    fn source_address_parsing_handles_transport_prefixes() {
        assert_eq!(ip_from_source("127.0.0.1:5060"), Some(ip("127.0.0.1")));
        assert_eq!(ip_from_source("UDP 127.0.0.1:18516"), Some(ip("127.0.0.1")));
        assert_eq!(ip_from_source("TCP 10.1.2.3:5060"), Some(ip("10.1.2.3")));
        assert_eq!(ip_from_source("[::1]:5060"), Some(ip("::1")));
        assert_eq!(ip_from_source("TLS [2001:db8::1]:5061"), Some(ip("2001:db8::1")));
        assert_eq!(ip_from_source("unknown"), None);
    }
    use std::sync::atomic::{AtomicU64, Ordering};

    async fn migrated_db() -> sea_orm::DatabaseConnection {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        ModelsMigrator::up(&db, None).await.unwrap();
        db
    }

    fn cfg(max_failures: u32, durations: Vec<u64>, protected_cidrs: Vec<String>) -> BanConfig {
        BanConfig {
            enabled: true,
            max_failures,
            window_secs: 600,
            ban_durations_secs: durations,
            protected_cidrs,
            ..Default::default()
        }
    }

    struct FakeClock {
        secs: Arc<AtomicU64>,
    }

    impl FakeClock {
        fn new() -> (Self, NowFn) {
            let base = Instant::now();
            let secs = Arc::new(AtomicU64::new(0));
            let secs_move = secs.clone();
            let now: NowFn = Arc::new(move || base + Duration::from_secs(secs_move.load(Ordering::Relaxed)));
            (Self { secs }, now)
        }

        fn advance(&self, secs: u64) {
            self.secs.fetch_add(secs, Ordering::Relaxed);
        }
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[tokio::test]
    async fn bans_after_threshold_and_expires() {
        let db = migrated_db().await;
        let (clock, now) = FakeClock::new();
        let store = BanStore::with_clock(db, cfg(3, vec![60], vec![]), None, now);
        let target = ip("9.9.9.9");

        store.record_auth_failure(target, "u1", "REGISTER").await;
        store.record_auth_failure(target, "u1", "REGISTER").await;
        assert!(!store.is_banned(&target));

        store.record_auth_failure(target, "u1", "REGISTER").await;
        assert!(store.is_banned(&target));

        clock.advance(61);
        assert!(!store.is_banned(&target));
    }

    #[tokio::test]
    async fn escalation_persists_across_store_instances() {
        let dir = std::env::temp_dir().join(format!("rustpbx_ban_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("{}?mode=rwc", rustpbx_models::sqlite_url(&dir.join("bans.db")));

        let db1 = sea_orm::Database::connect(&url).await.unwrap();
        rustpbx_models::migration::Migrator::up(&db1, None).await.unwrap();
        let (_clock1, now1) = FakeClock::new();
        let store1 = BanStore::with_clock(db1, cfg(2, vec![60, 120], vec![]), None, now1);
        let target = ip("8.8.8.8");
        store1.record_auth_failure(target, "u", "REGISTER").await;
        store1.record_auth_failure(target, "u", "REGISTER").await;
        assert!(store1.is_banned(&target));
        store1.db.close().await.unwrap();

        let db2 = sea_orm::Database::connect(&url).await.unwrap();
        let (_clock2, now2) = FakeClock::new();
        let store2 = BanStore::with_clock(db2.clone(), cfg(2, vec![60, 120], vec![]), None, now2);
        store2.reload().await.unwrap();
        assert!(store2.is_banned(&target), "ban must survive restart");

        store2.record_auth_failure(target, "u", "INVITE").await;
        store2.record_auth_failure(target, "u", "INVITE").await;
        assert!(store2.is_banned(&target));

        let rows = store2.list_active().await.unwrap();
        let row = rows.iter().find(|r| r.ip == "8.8.8.8").unwrap();
        assert_eq!(row.offense_count, 2, "second offense must escalate");

        assert!(store2.release("8.8.8.8", "test").await.unwrap());
        assert!(!store2.is_banned(&target));
        db2.close().await.unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parse_cidr_treats_bare_ipv6_as_host_prefix_128() {
        let host: IpAddr = "2001:db8::1".parse().unwrap();
        let sibling: IpAddr = "2001:db8::2".parse().unwrap();
        assert_eq!(parse_cidr("2001:db8::1").unwrap().prefix_len(), 128);
        assert!(cidr_contains("2001:db8::1", &host));
        assert!(
            !cidr_contains("2001:db8::1", &sibling),
            "bare IPv6 must not widen to /32 and match siblings"
        );
        assert!(cidr_contains("2001:db8::/32", &sibling));
        assert_eq!(parse_cidr("10.0.0.1").unwrap().prefix_len(), 32);
        assert!(parse_cidr("2001:db8::/129").is_none());
        assert!(parse_cidr("10.0.0.1/33").is_none());
    }

    #[tokio::test]
    async fn protected_cidrs_are_never_banned() {
        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let store = BanStore::with_clock(
            db,
            cfg(2, vec![60], vec!["10.0.0.0/8".to_string()]),
            None,
            now,
        );
        let internal = ip("10.1.2.3");
        for _ in 0..5 {
            store.record_auth_failure(internal, "u", "REGISTER").await;
        }
        assert!(!store.is_banned(&internal));

        let external = ip("203.0.113.7");
        store.record_auth_failure(external, "u", "REGISTER").await;
        store.record_auth_failure(external, "u", "REGISTER").await;
        assert!(store.is_banned(&external));
    }

    #[derive(Default)]
    struct CapturingMail {
        messages: parking_lot::Mutex<Vec<(Vec<String>, String)>>,
        bodies: parking_lot::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl crate::mail::MailTransport for CapturingMail {
        async fn send(&self, mail: &crate::mail::OutboundMail) -> anyhow::Result<()> {
            self.messages
                .lock()
                .push((mail.to.clone(), mail.subject.clone()));
            self.bodies.lock().push(mail.body.clone());
            Ok(())
        }
    }

    struct TemplateBrand;

    impl crate::branding::BrandingProvider for TemplateBrand {
        fn brand(&self) -> crate::branding::BrandContext {
            crate::branding::BrandContext::default()
        }

        fn email_template(&self) -> Option<crate::mail::EmailTemplate> {
            Some(crate::mail::EmailTemplate {
                subject: "alert {{alert_type}} at {{ip}}".to_string(),
                body: "type={{alert_type}}\nip={{ip}}\ndata={{payload}}".to_string(),
            })
        }
    }

    async fn wait_for_mail(capture: &CapturingMail) {
        for _ in 0..100 {
            if !capture.messages.lock().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn ban_emits_mail_when_configured() {
        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let capture = Arc::new(CapturingMail::default());
        let store = BanStore::with_clock(db, cfg(2, vec![60], vec![]), None, now).with_mail(
            capture.clone() as Arc<dyn crate::mail::MailTransport>,
            vec!["ops@example.com".to_string()],
        );
        let target = ip("7.7.7.7");
        store.record_auth_failure(target, "u", "REGISTER").await;
        store.record_auth_failure(target, "u", "REGISTER").await;

        for _ in 0..100 {
            if !capture.messages.lock().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let messages = capture.messages.lock();
        assert_eq!(messages.len(), 1, "ban must produce exactly one mail");
        assert_eq!(messages[0].0, vec!["ops@example.com".to_string()]);
        assert!(messages[0].1.starts_with("rustpbx auth_ban"));
    }

    struct PartialTemplateBrand;

    impl crate::branding::BrandingProvider for PartialTemplateBrand {
        fn brand(&self) -> crate::branding::BrandContext {
            crate::branding::BrandContext::default()
        }

        fn email_template(&self) -> Option<crate::mail::EmailTemplate> {
            Some(crate::mail::EmailTemplate {
                subject: String::new(),
                body: "custom {{alert_type}} {{ip}}".to_string(),
            })
        }
    }

    #[tokio::test]
    async fn ban_mail_uses_branding_template_when_configured() {
        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let capture = Arc::new(CapturingMail::default());
        let store = BanStore::with_clock(db, cfg(2, vec![60], vec![]), None, now).with_mail(
            capture.clone() as Arc<dyn crate::mail::MailTransport>,
            vec!["ops@example.com".to_string()],
        );
        let store = Arc::new(store).with_branding(Some(Arc::new(TemplateBrand)));

        let target = ip("7.7.7.7");
        store.record_auth_failure(target, "u", "REGISTER").await;
        store.record_auth_failure(target, "u", "REGISTER").await;
        wait_for_mail(&capture).await;

        let messages = capture.messages.lock();
        let bodies = capture.bodies.lock();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].1, "alert auth_ban at 7.7.7.7");
        assert!(bodies[0].starts_with("type=auth_ban\nip=7.7.7.7\n"));
        assert!(bodies[0].contains("\"type\": \"auth_ban\""));
    }

    #[tokio::test]
    async fn ban_mail_keeps_default_when_no_branding_template() {
        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let capture = Arc::new(CapturingMail::default());
        let store = BanStore::with_clock(db, cfg(2, vec![60], vec![]), None, now).with_mail(
            capture.clone() as Arc<dyn crate::mail::MailTransport>,
            vec!["ops@example.com".to_string()],
        );

        let target = ip("7.7.7.7");
        store.record_auth_failure(target, "u", "REGISTER").await;
        store.record_auth_failure(target, "u", "REGISTER").await;
        wait_for_mail(&capture).await;

        let messages = capture.messages.lock();
        let bodies = capture.bodies.lock();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].1, "rustpbx auth_ban: 7.7.7.7");
        assert!(bodies[0].starts_with("{\n"));
        assert!(bodies[0].contains("\"type\": \"auth_ban\""));
    }

    #[tokio::test]
    async fn ban_mail_template_falls_back_for_empty_rendered_field() {
        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let capture = Arc::new(CapturingMail::default());
        let store = BanStore::with_clock(db, cfg(2, vec![60], vec![]), None, now).with_mail(
            capture.clone() as Arc<dyn crate::mail::MailTransport>,
            vec!["ops@example.com".to_string()],
        );
        let store = Arc::new(store).with_branding(Some(Arc::new(PartialTemplateBrand)));

        let target = ip("7.7.7.7");
        store.record_auth_failure(target, "u", "REGISTER").await;
        store.record_auth_failure(target, "u", "REGISTER").await;
        wait_for_mail(&capture).await;

        let messages = capture.messages.lock();
        let bodies = capture.bodies.lock();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].1, "rustpbx auth_ban: 7.7.7.7");
        assert_eq!(bodies[0], "custom auth_ban 7.7.7.7");
    }
    #[tokio::test]
    async fn unanswered_challenges_promote_and_answered_ones_cancel() {
        let db = migrated_db().await;
        let (clock, now) = FakeClock::new();
        let mut c = cfg(2, vec![60], vec![]);
        c.challenge_settle_secs = 5;
        let store = BanStore::with_clock(db, c, None, now);
        let target = ip("203.0.113.9");

        // A normal digest first leg: challenge then authenticated retry.
        store.record_challenge(target, "cid-1");
        clock.advance(1);
        store.cancel_challenge(&target, "cid-1");
        clock.advance(10);
        assert!(!store.enforce_ip(target).await);
        assert_eq!(store.counters_snapshot().challenge_failures_total, 0);

        // Retransmissions of the same Call-ID count once.
        store.record_challenge(target, "cid-2");
        store.record_challenge(target, "cid-2");
        store.record_challenge(target, "cid-2");
        clock.advance(6);
        assert!(!store.enforce_ip(target).await);
        assert_eq!(store.counters_snapshot().challenge_failures_total, 1);

        // Second unanswered Call-ID reaches the threshold and bans.
        store.record_challenge(target, "cid-3");
        clock.advance(6);
        assert!(store.enforce_ip(target).await);
        assert!(store.is_banned(&target));
        assert_eq!(store.counters_snapshot().challenge_failures_total, 2);
    }

    #[tokio::test]
    async fn zero_challenge_settle_disables_unanswered_counting() {
        let db = migrated_db().await;
        let (clock, now) = FakeClock::new();
        let mut c = cfg(1, vec![60], vec![]);
        c.challenge_settle_secs = 0;
        let store = BanStore::with_clock(db, c, None, now);
        let target = ip("203.0.113.10");
        store.record_challenge(target, "cid");
        assert_eq!(store.pending_challenges.len(), 0);
        clock.advance(600);
        assert!(!store.enforce_ip(target).await);
        assert!(!store.is_banned(&target));
    }

    #[tokio::test]
    async fn disabled_store_ignores_failures_and_challenges() {
        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let mut c = cfg(1, vec![60], vec![]);
        c.enabled = false;
        let store = BanStore::with_clock(db, c, None, now);
        let target = ip("203.0.113.11");
        for _ in 0..5 {
            store.record_auth_failure(target, "u", "INVITE").await;
            store.record_challenge(target, "cid");
        }
        assert!(!store.is_banned(&target));
        assert!(!store.enforce_ip(target).await);
        assert!(store.summary().await.active_bans == 0);
    }

    #[tokio::test]
    async fn apply_config_is_validated_and_hot_applied() {
        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let store = BanStore::with_clock(db, cfg(5, vec![60], vec![]), None, now);
        let target = ip("203.0.113.12");
        store.record_auth_failure(target, "u", "INVITE").await;

        let mut sec = SecurityConfig::default();
        sec.bans.max_failures = 1;
        sec.bans.challenge_settle_secs = 0;
        sec.alerts.webhook_url = Some("https://hooks.example.com/x".to_string());
        store.apply_config(&sec, None).await.unwrap();
        assert_eq!(store.config_snapshot().max_failures, 1);
        assert!(store.webhook_url_snapshot().is_some());
        // One recorded failure from before the reload is still inside the
        // window, so the next failure now reaches the lowered threshold.
        store.record_auth_failure(target, "u", "INVITE").await;
        assert!(store.is_banned(&target));

        let mut invalid = sec.clone();
        invalid.bans.max_failures = 0;
        assert!(store.apply_config(&invalid, None).await.is_err());
        assert_eq!(store.config_snapshot().max_failures, 1);

        let mut disabled = sec.clone();
        disabled.bans.enabled = false;
        store.apply_config(&disabled, None).await.unwrap();
        assert!(!store.is_banned(&target), "disabled config stops enforcement");

        let mut reenabled = sec.clone();
        reenabled.alerts.webhook_url = None;
        store.apply_config(&reenabled, None).await.unwrap();
        assert!(store.is_banned(&target), "re-enabling restores DB active bans");
        assert!(store.webhook_url_snapshot().is_none());
    }

    #[tokio::test]
    async fn protected_cidrs_hot_update_unblocks_existing_bans() {
        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let store = BanStore::with_clock(db, cfg(1, vec![3600], vec![]), None, now);
        let target = ip("10.1.2.3");
        store.record_auth_failure(target, "u", "INVITE").await;
        assert!(store.is_banned(&target));

        let mut sec = SecurityConfig::default();
        sec.bans.max_failures = 1;
        sec.bans.ban_durations_secs = vec![3600];
        sec.bans.protected_cidrs = vec!["10.0.0.0/8".to_string()];
        store.apply_config(&sec, None).await.unwrap();
        assert!(!store.is_banned(&target), "protected CIDR clears in-memory ban");
        assert!(store.list_active().await.unwrap().iter().any(|r| r.ip == "10.1.2.3"));

        // Further failures/challenges from the protected range never ban.
        for _ in 0..5 {
            store.record_auth_failure(target, "u", "INVITE").await;
            store.record_challenge(target, "cid");
        }
        assert!(!store.is_banned(&target));
    }

    #[tokio::test]
    async fn release_all_clears_state_and_emits_event() {
        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let store = BanStore::with_clock(db, cfg(1, vec![3600], vec![]), None, now);
        let mut events = store.subscribe();
        let a = ip("203.0.113.13");
        let b = ip("203.0.113.14");
        store.record_auth_failure(a, "u", "INVITE").await;
        store.record_auth_failure(b, "u", "INVITE").await;
        assert!(store.is_banned(&a) && store.is_banned(&b));

        // Drain the two ban events.
        let _ = events.recv().await;
        let _ = events.recv().await;

        let count = store.release_all("ops").await.unwrap();
        assert_eq!(count, 2);
        assert!(!store.is_banned(&a) && !store.is_banned(&b));
        assert!(store.list_active().await.unwrap().is_empty());
        let ev = events.recv().await.unwrap();
        assert_eq!(ev.action, "release_all");
        assert_eq!(ev.actor.as_deref(), Some("ops"));
        assert!(store.recent_events(10).iter().any(|e| e.action == "release_all"));
    }

    #[tokio::test]
    async fn cluster_events_apply_ban_and_release_without_db_row() {
        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let store = BanStore::with_clock(db, cfg(5, vec![60], vec![]), None, now);
        let target = ip("203.0.113.15");
        let until = Utc::now().timestamp() + 60;

        store
            .apply_cluster_event(SecurityEvent {
                action: "ban".to_string(),
                ip: Some(target.to_string()),
                banned_until: Some(until),
                offense_count: Some(1),
                node: Some("peer".to_string()),
                at: Utc::now().timestamp(),
                ..Default::default()
            })
            .await;
        assert!(store.is_banned(&target));
        assert!(store.recent_events(10).iter().any(|e| e.action == "ban"));

        store
            .apply_cluster_event(SecurityEvent {
                action: "release".to_string(),
                ip: Some(target.to_string()),
                actor: Some("ops".to_string()),
                node: Some("peer".to_string()),
                at: Utc::now().timestamp(),
                ..Default::default()
            })
            .await;
        assert!(!store.is_banned(&target));
    }

    #[tokio::test]
    async fn summary_reports_ban_statistics_and_recent_events() {
        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let store = BanStore::with_clock(
            db,
            cfg(1, vec![3600], vec!["192.168.0.0/16".to_string()]),
            None,
            now,
        );
        let target = ip("203.0.113.16");
        store.record_auth_failure(target, "alice", "INVITE").await;
        let summary = store.summary().await;
        assert!(summary.enabled);
        assert_eq!(summary.active_bans, 1);
        assert_eq!(summary.total_bans, 1);
        assert_eq!(summary.released_bans, 0);
        assert_eq!(summary.stats.auth_failures_total, 1);
        assert_eq!(summary.stats.bans_applied_total, 1);
        assert_eq!(summary.top_offenders.len(), 1);
        assert_eq!(summary.top_offenders[0].ip, "203.0.113.16");
        assert_eq!(summary.ladder.iter().map(|b| b.count).sum::<usize>(), 1);
        assert_eq!(summary.webhook_configured, false);
        assert_eq!(summary.protected_cidrs, vec!["192.168.0.0/16"]);
        assert!(store.recent_events(10).iter().any(|e| e.action == "ban"));
    }

    #[tokio::test]
    async fn local_ban_and_release_broadcast_to_cluster_peer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let store = BanStore::with_clock(db, cfg(1, vec![3600], vec![]), None, now);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        crate::utils::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    match tokio::time::timeout(Duration::from_millis(500), socket.read(&mut buf))
                        .await
                    {
                        Ok(Ok(0)) => break,
                        Ok(Ok(n)) => {
                            req.extend_from_slice(&buf[..n]);
                            if let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                                let head = String::from_utf8_lossy(&req[..pos]);
                                let content_length = head
                                    .lines()
                                    .find_map(|l| {
                                        l.to_ascii_lowercase()
                                            .strip_prefix("content-length:")
                                            .and_then(|v| v.trim().parse::<usize>().ok())
                                    })
                                    .unwrap_or(0);
                                if req.len() >= pos + 4 + content_length {
                                    break;
                                }
                            }
                        }
                        _ => break,
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&req).to_string()).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .await;
            }
        });

        let peer = crate::proxy::cluster_sync::AmiPeer {
            addr: "127.0.0.1".into(),
            ami_port: addr.port(),
            ami_path: "/rustpbx/ami/v1".into(),
            sip_addr: "127.0.0.1".into(),
        };
        store.set_cluster_sync(crate::proxy::cluster_sync::ClusterSync::new(
            reqwest::Client::new(),
            vec![peer],
        ));

        let target = ip("203.0.113.20");
        store.record_auth_failure(target, "u", "INVITE").await;
        let first = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("ban broadcast timed out")
            .unwrap();
        assert!(
            first.starts_with("POST /rustpbx/ami/v1/cluster/event/security_ban"),
            "unexpected request: {first}"
        );
        assert!(first.contains("\"action\":\"ban\""));

        store.release("203.0.113.20", "ops").await.unwrap();
        let second = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("release broadcast timed out")
            .unwrap();
        assert!(second.starts_with("POST /rustpbx/ami/v1/cluster/event/security_ban"));
        assert!(second.contains("\"action\":\"release\""));
    }

    #[tokio::test]
    async fn reban_after_release_clears_released_columns() {
        let db = migrated_db().await;
        let (_clock, now) = FakeClock::new();
        let store = BanStore::with_clock(db, cfg(1, vec![3600], vec![]), None, now);
        let target = ip("203.0.113.17");
        store.record_auth_failure(target, "u", "INVITE").await;
        assert!(store.release("203.0.113.17", "ops").await.unwrap());
        assert!(store.list_active().await.unwrap().is_empty());

        store.record_auth_failure(target, "u", "INVITE").await;
        assert!(store.is_banned(&target));
        let active = store.list_active().await.unwrap();
        assert_eq!(active.len(), 1, "re-ban must clear released_at");
        assert_eq!(active[0].offense_count, 2);
        assert!(active[0].released_at.is_none());
    }

}
