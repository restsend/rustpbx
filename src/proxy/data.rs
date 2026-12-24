use anyhow::{Context, Result, anyhow};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use glob::glob;
use ipnet::IpNet;
use prefix_trie::joint::JointPrefixMap;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::HashMap,
    io::ErrorKind,
    net::{IpAddr, SocketAddr},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};
use tracing::{info, warn};

use crate::{
    call::{concurrent_call_limiter::ConcurrentCallLimiter, cps_limiter::CpsLimiter},
    config::{ProxyConfig, RecordingPolicy},
    config_store::GeneratedConfigStore,
    models::{routing, sip_trunk},
    proxy::nat::NatInspector,
    proxy::queue_files::{self as queue_files},
    proxy::routing::matcher::RouteResourceLookup,
    proxy::routing::{
        CacPolicy, CallIdMode, ConfigOrigin, DestConfig, MatchConditions, MediaMode, RewriteRules,
        RouteAction, RouteQueueConfig, RouteRule, TrunkConfig, TrunkDirection, VideoPolicy,
        strip_sip_scheme,
    },
    proxy::trunk_registrar::TrunkRegistrar,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundTrunkCandidate {
    pub name: String,
    pub port: Option<u16>,
}

pub struct ProxyDataContext {
    config: RwLock<Arc<ProxyConfig>>,
    pub trunks: DashMap<String, TrunkConfig>,
    pub acl_inbound_trunks: ArcSwap<JointPrefixMap<IpNet, Vec<InboundTrunkCandidate>>>,
    /// SIP NAT inspector whose trunk exception list is rebuilt on every
    /// trunk reload.
    nat_inspector: NatInspector,
    pub queues: DashMap<String, RouteQueueConfig>,
    routes: RwLock<Vec<RouteRule>>,
    acl_rules: RwLock<Vec<String>>,
    db: Option<DatabaseConnection>,
    /// Credential-scope cipher for trunk auth values (DB columns and the
    /// generated trunks doc). `None` = passthrough (encryption off).
    credential_cipher: Option<Arc<dyn rustpbx_crypto::FieldCipher>>,
    trunk_registrar: Arc<TrunkRegistrar>,
    /// Debug routes — temporary overrides set by IVR Editor.
    pub debug_routes: DashMap<String, (String, Option<serde_json::Value>)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReloadMetrics {
    pub total: usize,
    pub config_count: usize,
    pub file_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generated: Option<GeneratedFileMetrics>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct GeneratedFileMetrics {
    pub entries: usize,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
}

impl ProxyDataContext {
    /// Session-id correlation header name for a trunk: the trunk-level
    /// `session_id_header` override, falling back to the global
    /// `[proxy].session_id_default_header`. `trunk` is the inbound
    /// `TrunkContext` / outbound `OutboundTrunkContext` name; `None` (or an
    /// unknown trunk) → global default only.
    pub fn session_id_header_for(&self, trunk: Option<&str>) -> Option<String> {
        trunk
            .and_then(|name| {
                self.trunks
                    .get(name)
                    .and_then(|t| t.session_id_header.clone())
            })
            .or_else(|| crate::call::session_id::settings().source_header.clone())
    }

    /// Per-trunk `support_prack` override for a named outbound trunk (`None`
    /// means inherit the global `proxy.support_prack` setting).
    pub fn support_prack_for(&self, trunk: Option<&str>) -> Option<bool> {
        trunk.and_then(|name| self.trunks.get(name).and_then(|t| t.support_prack))
    }

    /// Same as [`Self::session_id_header_for`], resolved from the destination
    /// (host:port) when no trunk name is available — direct-to-trunk dialing,
    /// legacy REFER execution, or dynamic legs built without routing hints.
    /// Only destinations that match a configured trunk destination are
    /// considered; an unmatched (non-trunk) target never gets a correlation
    /// header through this fallback.
    pub fn session_id_header_for_destination(&self, host: &str, port: u16) -> Option<String> {
        let trunks = self.trunks_snapshot();
        let trunk = crate::proxy::routing::find_trunk_by_dest(&trunks, host, port)?;
        trunk
            .session_id_header
            .clone()
            .or_else(|| crate::call::session_id::settings().source_header.clone())
    }

    pub async fn new(
        config: Arc<ProxyConfig>,
        db: Option<DatabaseConnection>,
        credential_cipher: Option<Arc<dyn rustpbx_crypto::FieldCipher>>,
    ) -> Result<Self> {
        let trunk_registrar = Arc::new(TrunkRegistrar::new());

        let ctx = Self {
            config: RwLock::new(config.clone()),
            trunks: DashMap::new(),
            acl_inbound_trunks: ArcSwap::from_pointee(JointPrefixMap::new()),
            nat_inspector: NatInspector::new(config.nat_fix),
            queues: DashMap::new(),
            routes: RwLock::new(Vec::new()),
            acl_rules: RwLock::new(Vec::new()),
            db,
            credential_cipher,
            trunk_registrar,
            debug_routes: DashMap::new(),
        };
        let _ = ctx.reload_trunks(true, None).await?;
        let _ = ctx.reload_queues(false, None).await?;
        let _ = ctx.reload_routes(false, None).await?;
        let _ = ctx.reload_acl_rules(false, None).await?;
        Ok(ctx)
    }

    pub fn trunk_registrar(&self) -> &Arc<TrunkRegistrar> {
        &self.trunk_registrar
    }

    pub fn config_store(&self) -> GeneratedConfigStore {
        let config = self.config.read().unwrap();
        if config.use_db_config() {
            if let Some(db) = &self.db {
                // Queue docs carry no credential keys: documented passthrough.
                return GeneratedConfigStore::Database { db: db.clone(),
                    cipher: None,
                    value_markers: Vec::new() };
            }
        }
        GeneratedConfigStore::FileSystem { root: config.generated_root_dir(),
            cipher: None,
            value_markers: Vec::new() }
    }

    pub fn config(&self) -> Arc<ProxyConfig> {
        self.config.read().unwrap().clone()
    }

    pub fn update_config(&self, config: Arc<ProxyConfig>) {
        *self.config.write().unwrap() = config;
    }

    pub fn trunks_snapshot(&self) -> HashMap<String, TrunkConfig> {
        self.trunks.iter().map(|e| (e.key().clone(), e.value().clone())).collect()
    }

    pub fn get_trunk(&self, name: &str) -> Option<TrunkConfig> {
        self.trunks.get(name).map(|v| v.value().clone())
    }

    /// Resolve a source IP (and optional source port) to the inbound trunk it
    /// belongs to, reusing the live `acl_inbound_trunks` trie (longest-prefix
    /// match) plus optional port and From/To user-prefix filtering. This is
    /// the same resolution [`AclModule`] applies at transaction start; factored
    /// out so diagnostics can invoke it without a live SIP request.
    ///
    /// Returns the matched trunk as a [`TrunkContext`] (id / name / did_numbers)
    /// or `None` when no inbound trunk covers the source IP/port.
    pub fn resolve_inbound_trunk_by_ip(
        &self,
        addr: &IpAddr,
        source_port: Option<u16>,
        from_user: Option<&str>,
        to_user: Option<&str>,
    ) -> Option<crate::call::TrunkContext> {
        let inbound_trunks = self.acl_inbound_trunks.load();
        let source_network = ipnet::IpNet::from(*addr);
        let mut matched = None;
        for candidates in inbound_trunks.cover_values(&source_network) {
            for candidate in candidates {
                if let Some(expected_port) = candidate.port
                    && source_port != Some(expected_port)
                {
                    continue;
                }
                let Some(trunk) = self.get_trunk(&candidate.name) else {
                    continue;
                };
                if !trunk.matches_incoming_user_prefixes(from_user, to_user) {
                    continue;
                }
                matched = Some(crate::call::TrunkContext {
                    id: trunk.id,
                    name: candidate.name.clone(),
                    did_numbers: trunk.did_numbers,
                });
                break;
            }
        }
        matched
    }

    pub fn nat_inspector(&self) -> &NatInspector {
        &self.nat_inspector
    }

    pub fn routes_snapshot(&self) -> Vec<RouteRule> {
        self.routes.read().unwrap().clone()
    }

    pub fn queues_snapshot(&self) -> HashMap<String, RouteQueueConfig> {
        self.queues
            .iter()
            .map(|e| (e.key().clone(), e.value().clone()))
            .collect()
    }

    pub fn acl_rules_snapshot(&self) -> Vec<String> {
        self.acl_rules.read().unwrap().clone()
    }

    pub async fn resolve_queue_config(&self, reference: &str) -> Result<Option<RouteQueueConfig>> {
        if reference.trim().is_empty() {
            return Ok(None);
        }

        // Try to resolve by ID first (db-<id>)
        if let Some(id_str) = reference.strip_prefix("db-")
            && id_str.parse::<i64>().is_ok()
        {
            // We need to store the ID in the map key or value to look it up efficiently.
            // Currently keys are canonical names or "db-<id>" from queue_entry_key.
            // Let's check if the key exists directly.
            if let Some(queue) = self.queues.get(reference) {
                return Ok(Some(queue.value().clone()));
            }
        }

        // Try to resolve by file path
        if let Some(config) = self.load_queue_file(reference).await? {
            return Ok(Some(config));
        }

        if reference.chars().all(|c| c.is_ascii_digit()) && !reference.is_empty() {
            let db_key = format!("db-{}", reference);
            return Box::pin(self.resolve_queue_config(&db_key)).await;
        }

        let Some(key) = queue_files::canonical_queue_key(reference) else {
            return Ok(None);
        };

        for entry in self.queues.iter() {
            let name = entry.key();
            let queue = entry.value();
            if let Some(existing) = queue_files::canonical_queue_key(name)
                && existing == key
            {
                return Ok(Some(queue.clone()));
            }
            // Also check the queue name inside the config, in case the key is an ID
            if let Some(queue_name) = &queue.name
                && let Some(existing) = queue_files::canonical_queue_key(queue_name)
                && existing == key
            {
                return Ok(Some(queue.clone()));
            }
        }
        Ok(None)
    }

    pub async fn load_queue_file(&self, reference: &str) -> Result<Option<RouteQueueConfig>> {
        let trimmed = reference.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let store = self.config_store();
        if store.is_db() {
            // In DB mode, try to read the queue file from config_entries
            if let Ok(Some(content)) = store.read("queue", trimmed).await {
                let doc: queue_files::QueueFileDocument = toml::from_str(&content)
                    .with_context(|| format!("failed to parse queue file from db: {}", trimmed))?;
                return Ok(Some(doc.queue));
            }
            return Ok(None);
        }
        let config = self.config.read().unwrap().clone();
        let base = config.generated_queue_dir();
        let path = Self::resolve_reference_path(base.as_path(), trimmed);
        Self::read_queue_document(path).await
    }

    pub async fn resolve_ivr_file(&self, ivr_name: &str) -> String {
        let store = self.config_store();
        if store.is_db() {
            // In DB mode, check if the IVR exists in the config store
            if store
                .exists("ivr", &format!("{}.generated.toml", ivr_name))
                .await
                .unwrap_or(false)
            {
                return format!("db://ivr/{}.generated.toml", ivr_name);
            }
            // Check for non-generated ivr file
            if store
                .exists("ivr", &format!("{}.toml", ivr_name))
                .await
                .unwrap_or(false)
            {
                return format!("db://ivr/{}.toml", ivr_name);
            }
            return ivr_name.to_string();
        }
        let config = self.config.read().unwrap().clone();
        let ivr_dir = config.generated_ivr_dir();
        resolve_ivr_name_to_path(ivr_name, &ivr_dir)
    }

    fn resolve_reference_path(base: &Path, reference: &str) -> PathBuf {
        let candidate = Path::new(reference);
        if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            base.join(candidate)
        }
    }

    async fn read_queue_document(path: PathBuf) -> Result<Option<RouteQueueConfig>> {
        match tokio::fs::read_to_string(&path).await {
            Ok(contents) => {
                let doc: queue_files::QueueFileDocument = toml::from_str(&contents)
                    .with_context(|| format!("failed to parse queue file {}", path.display()))?;
                Ok(Some(doc.queue))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => {
                Err(err).with_context(|| format!("failed to read queue file {}", path.display()))
            }
        }
    }

    /// Try to parse a trunk `dest` field into an `IpNet` for ACL inbound matching.
    /// Handles bare IP, IP:port, CIDR, and `sip:`/`sips:` prefixed variants.
    /// Returns `None` for hostnames (no DNS resolution during config reload).
    pub(crate) fn dest_to_ipnet(dest: &str) -> Option<IpNet> {
        let dest = dest.trim().trim_matches(|c| c == '<' || c == '>');
        let dest = strip_sip_scheme(dest).unwrap_or(dest);
        if dest.is_empty() {
            return None;
        }
        if let Ok(network) = dest.parse::<IpNet>() {
            return Some(network.trunc());
        }
        if let Ok(socket) = dest.parse::<SocketAddr>() {
            return Some(IpNet::from(socket.ip()));
        }
        if let Ok(ip) = dest.parse::<IpAddr>() {
            return Some(IpNet::from(ip));
        }
        None
    }

    pub async fn reload_trunks(
        &self,
        generated_toml: bool,
        config_override: Option<Arc<ProxyConfig>>,
    ) -> Result<ReloadMetrics> {
        if let Some(config) = config_override {
            *self.config.write().unwrap() = config;
        }

        let config = self.config.read().unwrap().clone();

        let started_at = Utc::now();
        let default_dir = config.generated_trunks_dir();
        let mut generated_entries = 0usize;
        let generated = if generated_toml {
            self.export_trunks_to_toml(&config, default_dir.as_path())
                .await?
        } else {
            None
        };
        if let Some(ref info) = generated {
            generated_entries = info.entries;
        }
        let generated_path = if generated.is_none() {
            match resolve_generated_path(
                &config.trunks_files,
                &default_dir,
                "trunks.generated.toml",
            ) {
                Some(path) if tokio::fs::try_exists(&path).await.unwrap_or(false) => Some(path),
                _ => None,
            }
        } else {
            None
        };
        let mut trunks: HashMap<String, TrunkConfig> = HashMap::new();
        let mut config_count = 0usize;
        let mut file_count = 0usize;
        let mut files: Vec<String> = Vec::new();
        let patterns = config.trunks_files.clone();
        if !config.trunks.is_empty() {
            config_count = config.trunks.len();
            info!(count = config_count, "loading trunks from embedded config");
            for (name, trunk) in config.trunks.iter() {
                let mut copy = trunk.clone();
                copy.origin = ConfigOrigin::embedded();
                trunks.insert(name.clone(), copy);
            }
        }
        let store = self.config_store();
        if store.is_db() {
            // In DB mode, load generated trunks directly from the config store
            if let Ok(Some(content)) = store.read("trunks", "trunks.generated.toml").await {
                let data: TrunkIncludeFile = match toml::from_str(&content) {
                    Ok(d) => d,
                    Err(e) => {
                        warn!("failed to parse trunks from db config: {}", e);
                        TrunkIncludeFile::default()
                    }
                };
                let count = data.trunks.len();
                info!(count, "loading trunks from database config store");
                generated_entries = count;
                for (name, mut trunk) in data.trunks {
                    trunk.origin =
                        ConfigOrigin::from_file("db://trunks/trunks.generated.toml".to_string());
                    trunks.insert(name, trunk);
                }
            }
        } else {
            if !config.trunks_files.is_empty() {
                let (file_trunks, file_paths) =
                    load_trunks_from_files(&config.trunks_files, self.credential_cipher.as_deref()).await?;
                file_count = file_trunks.len();
                if !file_paths.is_empty() {
                    files.extend(file_paths);
                }
                trunks.extend(file_trunks);
            }
            if let Some(ref info) = generated {
                let generated_pattern = vec![info.path.clone()];
                let (generated_trunks, _) = load_trunks_from_files(&generated_pattern, self.credential_cipher.as_deref()).await?;
                trunks.extend(generated_trunks);
            } else if let Some(ref path) = generated_path {
                info!(path = %path.display(), "loading previously generated trunks file");
                let generated_pattern = vec![path.to_string_lossy().to_string()];
                match load_trunks_from_files(&generated_pattern, self.credential_cipher.as_deref()).await {
                    Ok((generated_trunks, _)) => {
                        generated_entries = generated_trunks.len();
                        trunks.extend(generated_trunks);
                    }
                    Err(e) => {
                        warn!("failed to load previously generated trunks file: {}", e);
                    }
                }
            }
        }

        for trunk in trunks.values_mut() {
            trunk.cps_limiter = trunk
                .max_cps
                .and_then(NonZeroU32::new)
                .map(CpsLimiter::new)
                .map(Arc::new);
            trunk.concurrent_call_limiter = trunk
                .max_calls
                .map(ConcurrentCallLimiter::new)
                .map(Arc::new);
        }

        let len = trunks.len();
        let mut acl_inbound_trunks: JointPrefixMap<IpNet, Vec<InboundTrunkCandidate>> =
            JointPrefixMap::new();
        let mut inbound_trunks = trunks
            .iter()
            .filter(|(_, trunk)| !matches!(trunk.direction, Some(TrunkDirection::Outbound)))
            .collect::<Vec<_>>();
        // Candidate order is static: caller prefix, callee prefix, then database ID.
        inbound_trunks.sort_by_key(|(_, trunk)| {
            let from_len = trunk
                .incoming_from_user_prefix
                .as_deref()
                .map(str::trim)
                .map(str::len)
                .unwrap_or(0);
            let to_len = trunk
                .incoming_to_user_prefix
                .as_deref()
                .map(str::trim)
                .map(str::len)
                .unwrap_or(0);

            (
                Reverse(from_len),
                Reverse(to_len),
                trunk.id.unwrap_or(i64::MAX),
            )
        });

        for (name, trunk) in inbound_trunks {
            if !trunk.inbound_hosts.is_empty() {
                for host in &trunk.inbound_hosts {
                    let host = host.trim().trim_matches(|c| c == '<' || c == '>');
                    if host.is_empty() {
                        continue;
                    }

                    let parsed = if let Ok(network) = host.parse::<IpNet>() {
                        Some((network.trunc(), None))
                    } else if let Ok(socket) = host.parse::<SocketAddr>() {
                        Some((IpNet::from(socket.ip()), Some(socket.port())))
                    } else if let Ok(ip) = host.parse::<IpAddr>() {
                        Some((IpNet::from(ip), None))
                    } else {
                        None
                    };

                    let Some((network, port)) = parsed else {
                        warn!(trunk = %name, host, "inbound host is not an IP address or CIDR");
                        continue;
                    };
                    let candidate = InboundTrunkCandidate {
                        name: name.clone(),
                        port,
                    };
                    let candidates = acl_inbound_trunks.entry(network).or_default();
                    if !candidates.contains(&candidate) {
                        candidates.push(candidate);
                    }
                }
            } else {
                // Fallback when inbound_hosts is not set: index dest and
                // backup_dest with wildcard port so dest-only inbound trunks
                // keep working.
                if let Some(network) = Self::dest_to_ipnet(&trunk.dest) {
                    let candidate = InboundTrunkCandidate {
                        name: name.clone(),
                        port: None,
                    };
                    let candidates = acl_inbound_trunks.entry(network).or_default();
                    if !candidates.contains(&candidate) {
                        candidates.push(candidate);
                    }
                }
                if let Some(ref backup) = trunk.backup_dest
                    && let Some(network) = Self::dest_to_ipnet(backup)
                {
                    let candidate = InboundTrunkCandidate {
                        name: name.clone(),
                        port: None,
                    };
                    let candidates = acl_inbound_trunks.entry(network).or_default();
                    if !candidates.contains(&candidate) {
                        candidates.push(candidate);
                    }
                }
            }
        }
        // Publish the backing trunk repository before its ACL name index.
        self.trunks.clear();
        for (k, v) in &trunks {
            self.trunks.insert(k.clone(), v.clone());
        }
        self.acl_inbound_trunks.store(Arc::new(acl_inbound_trunks));
        self.nat_inspector.update_trunks(&trunks);

        let acl_enabled = config
            .modules
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .any(|m| m == "acl");
        if !acl_enabled && trunks.values().any(|t| !t.inbound_hosts.is_empty()) {
            warn!(
                "inbound_hosts is configured on one or more trunks but the 'acl' module is \
                 not listed in proxy.modules — inbound IP filtering will be silently skipped. \
                 Add 'acl' to proxy.modules to enable it."
            );
        }

        // Reconcile trunk registrations after reload.
        self.trunk_registrar.reconcile(&trunks).await;

        let finished_at = Utc::now();
        let duration_ms = (finished_at - started_at).num_milliseconds();
        info!(
            total = len,
            config_count, file_count, generated_entries, duration_ms, "trunks reloaded"
        );
        Ok(ReloadMetrics {
            total: len,
            config_count,
            file_count,
            generated,
            files,
            patterns,
            started_at,
            finished_at,
            duration_ms,
        })
    }

    pub async fn reload_queues(
        &self,
        _generated_toml: bool,
        config_override: Option<Arc<ProxyConfig>>,
    ) -> Result<ReloadMetrics> {
        if let Some(config) = config_override {
            *self.config.write().unwrap() = config;
        }

        let config = self.config.read().unwrap().clone();
        let started_at = Utc::now();

        let mut queues: HashMap<String, RouteQueueConfig> = HashMap::new();
        let mut config_count = 0usize;
        let mut file_count = 0usize;
        let mut files: Vec<String> = Vec::new();
        let patterns = config.queues_files.clone();

        if !config.queues.is_empty() {
            config_count = config.queues.len();
            info!(count = config_count, "loading queues from embedded config");
            for (name, mut queue) in config.queues.clone().into_iter() {
                queue.origin = ConfigOrigin::embedded();
                queues.insert(name, queue);
            }
        }

        let store = self.config_store();
        if store.is_db() {
            if let Ok(Some(content)) = store.read("queue", "queues.generated.toml").await {
                match toml::from_str::<HashMap<String, RouteQueueConfig>>(&content) {
                    Ok(loaded) => {
                        let count = loaded.len();
                        info!(count, "loading queues from database config store");
                        queues.extend(loaded);
                    }
                    Err(e) => {
                        tracing::error!("failed to parse queues from db config: {}", e);
                    }
                }
            }
        }
        // Always also load from files (mirrors reload_routes behavior) — file
        // queues are MERGED into the set, with DB entries taking precedence via
        // the .extend above. Without this, file-based queue configs (including
        // skill-group→queue mappings) are invisible when a DB is configured.
        if !config.queues_files.is_empty() {
            match queue_files::load_queues_from_files(&config.queues_files).await {
                Ok((file_queues, file_paths)) => {
                    file_count = file_queues.len();
                    if !file_paths.is_empty() {
                        files.extend(file_paths.clone());
                    }
                    for (key, mut queue) in file_queues {
                        let path = file_paths
                            .iter()
                            .find(|p| p.contains(&key))
                            .cloned()
                            .unwrap_or_else(|| config.queues_files.join(", "));
                        queue.origin = ConfigOrigin::from_file(path);
                        queues.entry(key).or_insert(queue);
                    }
                }
                Err(e) => {
                    tracing::error!("failed to load queues from files: {}", e);
                }
            }
        }

        // Load generated file if it exists (file-based export, for non-DB setups)
        {
            let generated_file = config.generated_queue_dir().join("queues.generated.toml");
            if tokio::fs::try_exists(&generated_file)
                .await
                .unwrap_or(false)
            {
                match tokio::fs::read_to_string(&generated_file).await {
                    Ok(content) => {
                        match toml::from_str::<HashMap<String, RouteQueueConfig>>(&content) {
                            Ok(loaded) => {
                                file_count += loaded.len();
                                files.push(generated_file.display().to_string());
                                queues.extend(loaded);
                            }
                            Err(e) => {
                                tracing::error!("failed to parse queues.generated.toml: {}", e);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("failed to read queues.generated.toml: {}", e);
                    }
                }
            }
        }

        let len = queues.len();
        self.queues.clear();
        for (k, v) in queues {
            self.queues.insert(k, v);
        }
        let finished_at = Utc::now();
        let duration_ms = (finished_at - started_at).num_milliseconds();
        info!(
            total = len,
            config_count, file_count, duration_ms, "queues reloaded"
        );

        Ok(ReloadMetrics {
            total: len,
            config_count,
            file_count,
            generated: None,
            files,
            patterns,
            started_at,
            finished_at,
            duration_ms,
        })
    }

    pub async fn reload_routes(
        &self,
        generated_toml: bool,
        config_override: Option<Arc<ProxyConfig>>,
    ) -> Result<ReloadMetrics> {
        if let Some(config) = config_override {
            *self.config.write().unwrap() = config;
        }

        let config = self.config.read().unwrap().clone();

        let started_at = Utc::now();
        let default_dir = config.generated_routes_dir();
        let generated = if generated_toml {
            self.export_routes_to_toml(&config, default_dir.as_path())
                .await?
        } else {
            None
        };
        let generated_entries = if let Some(ref info) = generated {
            info.entries
        } else {
            0usize
        };
        let mut routes: Vec<RouteRule> = Vec::new();
        let mut config_count = 0usize;
        let mut file_count = 0usize;
        let mut files: Vec<String> = Vec::new();
        let patterns = config.routes_files.clone();
        if let Some(cfg_routes) = config.routes.clone() {
            config_count = cfg_routes.len();
            info!(count = config_count, "loading routes from embedded config");
            for mut route in cfg_routes {
                route.origin = ConfigOrigin::embedded();
                upsert_route(&mut routes, route);
            }
        }
        let store = self.config_store();
        if store.is_db() {
            if let Ok(Some(content)) = store.read("routes", "routes.generated.toml").await {
                let data: RouteIncludeFile = match toml::from_str(&content) {
                    Ok(d) => d,
                    Err(e) => {
                        warn!("failed to parse routes from db config: {}", e);
                        RouteIncludeFile::default()
                    }
                };
                let count = data.routes.len();
                info!(count, "loading routes from database config store");
                for mut route in data.routes {
                    route.origin =
                        ConfigOrigin::from_file("db://routes/routes.generated.toml".to_string());
                    upsert_route(&mut routes, route);
                }
            }
        } else {
            if !config.routes_files.is_empty() {
                let (file_routes, file_paths) =
                    load_routes_from_files(&config.routes_files).await?;
                file_count = file_routes.len();
                if !file_paths.is_empty() {
                    files.extend(file_paths);
                }
                for route in file_routes {
                    upsert_route(&mut routes, route);
                }
            }
            if let Some(ref info) = generated {
                let generated_pattern = vec![info.path.clone()];
                let (generated_routes, _) = load_routes_from_files(&generated_pattern).await?;
                for route in generated_routes {
                    upsert_route(&mut routes, route);
                }
            }
        }

        // The order rules are matched in (priority, then destination-prefix
        // specificity) is fixed here, once per snapshot.
        crate::proxy::routing::sort_routes_for_match(&mut routes);
        let len = routes.len();
        *self.routes.write().unwrap() = routes;
        let finished_at = Utc::now();
        let duration_ms = (finished_at - started_at).num_milliseconds();
        info!(
            total = len,
            config_count, file_count, generated_entries, duration_ms, "routes reloaded"
        );
        Ok(ReloadMetrics {
            total: len,
            config_count,
            file_count,
            generated,
            files,
            patterns,
            started_at,
            finished_at,
            duration_ms,
        })
    }

    pub async fn reload_acl_rules(
        &self,
        _generated_toml: bool,
        config_override: Option<Arc<ProxyConfig>>,
    ) -> Result<ReloadMetrics> {
        if let Some(config) = config_override {
            *self.config.write().unwrap() = config;
        }

        let config = self.config.read().unwrap().clone();

        let started_at = Utc::now();
        let mut rules: Vec<String> = Vec::new();
        let mut config_count = 0usize;
        let mut file_count = 0usize;
        let files_patterns = config.acl_files.clone();
        let mut files: Vec<String> = Vec::new();

        if let Some(cfg_rules) = config.acl_rules.clone() {
            config_count = cfg_rules.len();
            if config_count > 0 {
                info!(
                    count = config_count,
                    "loading acl rules from embedded config"
                );
            }
            rules.extend(cfg_rules);
        }

        if !config.acl_files.is_empty() {
            let (file_rules, file_paths) = load_acl_rules_from_files(&config.acl_files).await?;
            file_count = file_rules.len();
            if !file_paths.is_empty() {
                files.extend(file_paths);
            }
            rules.extend(file_rules);
        }

        let store = self.config_store();
        if store.is_db() {
            if let Ok(Some(content)) = store.read("acl", "acl.generated.toml").await {
                match toml::from_str::<AclIncludeFile>(&content) {
                    Ok(data) => {
                        let count = data.acl_rules.len();
                        info!(count, "loading acl rules from database config store");
                        rules.extend(data.acl_rules);
                    }
                    Err(e) => {
                        tracing::error!("failed to parse acl from db config: {}", e);
                    }
                }
            }
        } else {
            let generated_acl_path = config.generated_acl_dir().join("acl.generated.toml");
            if tokio::fs::try_exists(&generated_acl_path)
                .await
                .unwrap_or(false)
            {
                let generated_pattern = vec![generated_acl_path.to_string_lossy().to_string()];
                let (generated_rules, generated_files) =
                    load_acl_rules_from_files(&generated_pattern).await?;
                if !generated_files.is_empty() {
                    files.extend(generated_files);
                }
                file_count += generated_rules.len();
                rules.extend(generated_rules);
            }
        }

        if rules.is_empty() {
            rules.push("allow all".to_string());
            rules.push("deny all".to_string());
        }

        let len = rules.len();
        *self.acl_rules.write().unwrap() = rules;
        let finished_at = Utc::now();
        let duration_ms = (finished_at - started_at).num_milliseconds();
        info!(
            total = len,
            config_count, file_count, duration_ms, "acl rules reloaded"
        );
        Ok(ReloadMetrics {
            total: len,
            config_count,
            file_count,
            generated: None,
            files,
            patterns: files_patterns,
            started_at,
            finished_at,
            duration_ms,
        })
    }

    async fn export_trunks_to_toml(
        &self,
        config: &ProxyConfig,
        default_dir: &Path,
    ) -> Result<Option<GeneratedFileMetrics>> {
        let Some(db) = self.db.as_ref() else {
            return Ok(None);
        };
        let store = self.config_store();
        let entries;
        if store.is_db() {
            let trunks =
                load_trunks_from_db(db, self.credential_cipher.as_deref()).await?;
            entries = trunks.len();
            let toml = serialize_trunks_toml(&trunks)?;
            store
                .write("trunks", "trunks.generated.toml", &toml)
                .await?;
            info!(entries, "generated trunks config to database");
            Ok(Some(GeneratedFileMetrics {
                entries,
                path: "db://trunks/trunks.generated.toml".to_string(),
                backup: None,
            }))
        } else {
            let Some(target_path) =
                resolve_generated_path(&config.trunks_files, default_dir, "trunks.generated.toml")
            else {
                return Ok(None);
            };
            let trunks =
                load_trunks_from_db(db, self.credential_cipher.as_deref()).await?;
            entries = trunks.len();
            let backup = backup_existing_file(&target_path).await?;
            write_trunks_file(&target_path, &trunks, self.credential_cipher.as_deref()).await?;
            info!(path = %target_path.display(), entries, "generated trunks file from database");
            Ok(Some(GeneratedFileMetrics {
                entries,
                path: target_path.to_string_lossy().to_string(),
                backup: backup.map(|path| path.to_string_lossy().to_string()),
            }))
        }
    }

    async fn export_routes_to_toml(
        &self,
        config: &ProxyConfig,
        default_dir: &Path,
    ) -> Result<Option<GeneratedFileMetrics>> {
        let Some(db) = self.db.as_ref() else {
            return Ok(None);
        };
        let store = self.config_store();
        let trunk_lookup = self
            .trunks
            .iter()
            .filter_map(|entry| entry.id.map(|id| (id, entry.key().clone())))
            .collect::<HashMap<i64, String>>();

        let routes = load_routes_from_db(
            db,
            &trunk_lookup,
            Some(&config.generated_ivr_dir()),
            Some(&store),
        )
        .await?;
        let entries = routes.len();
        if store.is_db() {
            let toml = serialize_routes_toml(&routes)?;
            store
                .write("routes", "routes.generated.toml", &toml)
                .await?;
            info!(entries, "generated routes config to database");
            Ok(Some(GeneratedFileMetrics {
                entries,
                path: "db://routes/routes.generated.toml".to_string(),
                backup: None,
            }))
        } else {
            let Some(target_path) =
                resolve_generated_path(&config.routes_files, default_dir, "routes.generated.toml")
            else {
                return Ok(None);
            };
            let backup = backup_existing_file(&target_path).await?;
            write_routes_file(&target_path, &routes).await?;
            info!(path = %target_path.display(), entries, "generated routes file from database");
            Ok(Some(GeneratedFileMetrics {
                entries,
                path: target_path.to_string_lossy().to_string(),
                backup: backup.map(|path| path.to_string_lossy().to_string()),
            }))
        }
    }
}

#[async_trait]
impl RouteResourceLookup for ProxyDataContext {
    async fn load_queue(&self, path: &str) -> Result<Option<RouteQueueConfig>> {
        self.resolve_queue_config(path).await
    }
}

#[derive(Default, Deserialize, Serialize)]
struct TrunkIncludeFile {
    #[serde(default)]
    trunks: HashMap<String, TrunkConfig>,
}

#[derive(Default, Deserialize, Serialize)]
struct RouteIncludeFile {
    #[serde(default)]
    routes: Vec<RouteRule>,
}

#[derive(Default, Deserialize, Serialize)]
struct AclIncludeFile {
    #[serde(default)]
    acl_rules: Vec<String>,
}

/// Parse a trunk include document, decrypting cipher-managed values first.
/// Plaintext files pass through untouched; hand-written files may carry
/// envelopes for credentials.
async fn parse_trunk_include_file(
    contents: &str,
    credential_cipher: Option<&dyn rustpbx_crypto::FieldCipher>,
) -> Result<TrunkIncludeFile> {
    let mut doc: toml::Value = toml::from_str(contents)?;
    if let Some(cipher) = credential_cipher.filter(|cipher| cipher.is_enabled()) {
        rustpbx_crypto::walk::decode_toml_values(cipher, &[], &mut doc).await?;
    }
    Ok(doc.try_into()?)
}

async fn load_trunks_from_files(
    patterns: &[String],
    credential_cipher: Option<&dyn rustpbx_crypto::FieldCipher>,
) -> Result<(HashMap<String, TrunkConfig>, Vec<String>)> {
    let mut trunks: HashMap<String, TrunkConfig> = HashMap::new();
    let mut files: Vec<String> = Vec::new();
    for pattern in patterns {
        let entries = glob(pattern)
            .map_err(|e| anyhow!("invalid trunk include pattern '{}': {}", pattern, e))?;
        for entry in entries {
            let path =
                entry.map_err(|e| anyhow!("failed to read trunk include glob entry: {}", e))?;
            let path_display = path.display().to_string();
            let contents = tokio::fs::read_to_string(&path)
                .await
                .with_context(|| format!("failed to read trunk include file {}", path_display))?;
            let data: TrunkIncludeFile = parse_trunk_include_file(&contents, credential_cipher)
                .await
                .with_context(|| format!("failed to parse trunk include file {}", path_display))?;
            if !files.contains(&path_display) {
                files.push(path_display.clone());
            }
            if data.trunks.is_empty() {
                info!("trunk include file {} contained no trunks", path_display);
            }
            for (name, mut trunk) in data.trunks {
                info!("loaded trunk '{}' from {}", name, path_display);
                trunk.origin = ConfigOrigin::from_file(path_display.clone());
                trunks.insert(name, trunk);
            }
        }
    }
    Ok((trunks, files))
}

async fn load_routes_from_files(patterns: &[String]) -> Result<(Vec<RouteRule>, Vec<String>)> {
    let mut routes: Vec<RouteRule> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    for pattern in patterns {
        let entries = glob(pattern)
            .map_err(|e| anyhow!("invalid route include pattern '{}': {}", pattern, e))?;
        for entry in entries {
            let path =
                entry.map_err(|e| anyhow!("failed to read route include glob entry: {}", e))?;
            let path_display = path.display().to_string();
            let contents = tokio::fs::read_to_string(&path)
                .await
                .with_context(|| format!("failed to read route include file {}", path_display))?;
            let data: RouteIncludeFile = toml::from_str(&contents)
                .with_context(|| format!("failed to parse route include file {}", path_display))?;
            if !files.contains(&path_display) {
                files.push(path_display.clone());
            }
            if data.routes.is_empty() {
                info!("route include file {} contained no routes", path_display);
            }
            for mut route in data.routes {
                info!("loaded route '{}' from {}", route.name, path_display);
                route.origin = ConfigOrigin::from_file(path_display.clone());
                upsert_route(&mut routes, route);
            }
        }
    }
    Ok((routes, files))
}

async fn load_acl_rules_from_files(patterns: &[String]) -> Result<(Vec<String>, Vec<String>)> {
    let mut rules: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    for pattern in patterns {
        let entries = glob(pattern)
            .map_err(|e| anyhow!("invalid acl include pattern '{}': {}", pattern, e))?;
        for entry in entries {
            let path =
                entry.map_err(|e| anyhow!("failed to read acl include glob entry: {}", e))?;
            let path_display = path.display().to_string();
            let contents = tokio::fs::read_to_string(&path)
                .await
                .with_context(|| format!("failed to read acl include file {}", path_display))?;
            let data: AclIncludeFile = toml::from_str(&contents)
                .with_context(|| format!("failed to parse acl include file {}", path_display))?;
            if !files.contains(&path_display) {
                files.push(path_display.clone());
            }
            if data.acl_rules.is_empty() {
                info!("acl include file {} contained no rules", path_display);
            }
            for rule in data.acl_rules {
                info!("loaded acl rule '{}' from {}", rule, path_display);
                rules.push(rule);
            }
        }
    }
    Ok((rules, files))
}

fn upsert_route(routes: &mut Vec<RouteRule>, route: RouteRule) {
    info!("upserted route '{}'", route.name);
    if let Some(idx) = routes
        .iter()
        .position(|existing| existing.name == route.name)
    {
        routes[idx] = route;
    } else {
        routes.push(route);
    }
}

fn contains_glob_chars(value: &str) -> bool {
    value
        .chars()
        .any(|ch| matches!(ch, '*' | '?' | '[' | ']' | '{' | '}'))
}

fn resolve_generated_path(
    patterns: &[String],
    default_dir: &Path,
    default_name: &str,
) -> Option<PathBuf> {
    for pattern in patterns {
        if pattern.trim().is_empty() {
            continue;
        }
        let path = Path::new(pattern);
        if contains_glob_chars(pattern) {
            if let Some(parent) = path.parent() {
                if parent.as_os_str().is_empty() {
                    return Some(default_dir.join(default_name));
                }
                return Some(parent.to_path_buf().join(default_name));
            }
            return Some(default_dir.join(default_name));
        } else {
            return Some(path.to_path_buf());
        }
    }
    Some(default_dir.join(default_name))
}

async fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    Ok(())
}

async fn backup_existing_file(path: &Path) -> Result<Option<PathBuf>> {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    let timestamp = Utc::now().format("%Y%m%d%H%M%S%f");
    let backup_name = format!("{}.{}.bak", file_name, timestamp);
    let backup_path = path.with_file_name(backup_name);
    match tokio::fs::rename(path, &backup_path).await {
        Ok(_) => Ok(Some(backup_path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| {
            format!(
                "failed to backup {} to {}",
                path.display(),
                backup_path.display()
            )
        }),
    }
}

fn serialize_trunks_toml(trunks: &HashMap<String, TrunkConfig>) -> Result<String> {
    let data = TrunkIncludeFile {
        trunks: trunks
            .iter()
            .map(|(name, trunk)| (name.clone(), trunk.clone()))
            .collect(),
    };
    toml::to_string_pretty(&data).with_context(|| "failed to serialize trunks toml".to_string())
}

/// Write the generated trunks file. With a credential cipher configured the
/// document is encrypted before it lands on disk (fail-closed: an encryption
/// failure aborts the export instead of writing plaintext credentials).
async fn write_trunks_file(
    path: &Path,
    trunks: &HashMap<String, TrunkConfig>,
    credential_cipher: Option<&dyn rustpbx_crypto::FieldCipher>,
) -> Result<()> {
    ensure_parent_dir(path).await?;
    let mut toml = serialize_trunks_toml(trunks)?;
    if let Some(cipher) = credential_cipher.filter(|cipher| cipher.is_enabled()) {
        let mut doc: toml::Value = toml::from_str(&toml)?;
        rustpbx_crypto::walk::encode_toml_values(cipher, &mut doc, &[]).await?;
        toml = toml::to_string_pretty(&doc)?;
    }
    tokio::fs::write(path, toml)
        .await
        .with_context(|| format!("failed to write trunks file {}", path.display()))?;
    Ok(())
}

fn serialize_routes_toml(routes: &[RouteRule]) -> Result<String> {
    let data = RouteIncludeFile {
        routes: routes.to_vec(),
    };
    toml::to_string_pretty(&data).with_context(|| "failed to serialize routes toml".to_string())
}

async fn write_routes_file(path: &Path, routes: &[RouteRule]) -> Result<()> {
    ensure_parent_dir(path).await?;
    let toml = serialize_routes_toml(routes)?;
    tokio::fs::write(path, toml)
        .await
        .with_context(|| format!("failed to write routes file {}", path.display()))?;
    Ok(())
}

async fn load_trunks_from_db(
    db: &DatabaseConnection,
    credential_cipher: Option<&dyn rustpbx_crypto::FieldCipher>,
) -> Result<HashMap<String, TrunkConfig>> {
    let models = sip_trunk::Entity::find()
        .filter(sip_trunk::Column::IsActive.eq(true))
        .order_by_asc(sip_trunk::Column::Name)
        .all(db)
        .await?;

    let mut trunks = HashMap::new();
    for mut model in models {
        // Credential scope is fail-closed: a trunk whose credentials cannot
        // be decrypted is skipped (it would fail registration anyway) —
        // never stored with plaintext or garbage.
        if let Err(error) = decrypt_trunk_credentials(&mut model, credential_cipher).await {
            tracing::error!(
                trunk = %model.name,
                %error,
                "trunk credentials could not be decrypted; skipping trunk (fail-closed)"
            );
            continue;
        }
        if let Some((name, trunk)) = convert_trunk(model) {
            trunks.insert(name, trunk);
        }
    }
    Ok(trunks)
}

/// Decrypt `auth_username` / `auth_password` on a trunk entity read from the
/// DB. Envelope-prefixed values are decrypted through the credential cipher;
/// legacy plaintext values pass through unchanged (dual-read, zero
/// migration). Fails closed on cipher errors.
async fn decrypt_trunk_credentials(
    model: &mut sip_trunk::Model,
    credential_cipher: Option<&dyn rustpbx_crypto::FieldCipher>,
) -> anyhow::Result<()> {
    let Some(cipher) = credential_cipher else {
        return Ok(());
    };
    for slot in [&mut model.auth_username, &mut model.auth_password] {
        if let Some(value) = slot.as_deref() {
            if cipher.is_encoded(value) {
                let decoded = cipher.decode(value).await?;
                if cipher.is_encoded(&decoded) {
                    // Service could not open its own envelope: fail closed.
                    anyhow::bail!("credential could not be decrypted by the cipher service");
                }
                *slot = Some(decoded);
            }
        }
    }
    Ok(())
}

/// Extract SBC-specific config from `metadata.sbc` JSON blob.
pub fn sbc_config_from_metadata(meta: &serde_json::Value) -> TrunkConfig {
    let sbc = meta.get("sbc");
    let from_str = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_str().map(String::from));
    let from_u64 = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_u64().map(|n| n as u32));
    let from_bool = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_bool());
    let from_strs = |v: Option<&serde_json::Value>| -> Vec<String> {
        v.and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };

    let codecs = {
        let audio = from_strs(sbc.and_then(|s| s.get("audio_codecs")));
        if !audio.is_empty() {
            let mut all = audio;
            all.extend(from_strs(sbc.and_then(|s| s.get("video_codecs"))));
            all
        } else {
            from_strs(sbc.and_then(|s| s.get("codecs")))
        }
    };
    let recording = from_bool(sbc.and_then(|s| s.get("recording_enabled"))).map(|enabled| {
        let mut r = crate::config::RecordingPolicy::default();
        r.enabled = Some(enabled);
        r
    });

    TrunkConfig {
        send_p_asserted_identity: from_bool(sbc.and_then(|s| s.get("send_p_asserted_identity"))),
        support_prack: from_bool(sbc.and_then(|s| s.get("support_prack"))),
        call_id_mode: from_str(sbc.and_then(|s| s.get("call_id_mode"))).and_then(|s| {
            match s.as_str() {
                "transparent" => Some(CallIdMode::Transparent),
                "rewrite" => Some(CallIdMode::Rewrite),
                _ => None,
            }
        }),
        session_id_header: from_str(sbc.and_then(|s| s.get("session_id_header"))),
        health_check_enabled: from_bool(sbc.and_then(|s| s.get("health_check_enabled"))),
        health_check_per_ip: from_bool(sbc.and_then(|s| s.get("health_check_per_ip"))),
        health_check_interval_secs: sbc
            .and_then(|s| s.get("health_check_interval"))
            .and_then(|v| v.as_u64()),
        health_check_probe_count: from_u64(sbc.and_then(|s| s.get("health_check_probe_count"))),
        health_check_fallback_trunk: from_str(
            sbc.and_then(|s| s.get("health_check_fallback_trunk")),
        ),
        cac_policy: from_str(sbc.and_then(|s| s.get("cac_policy"))).and_then(|s| {
            match s.as_str() {
                "lossy" => Some(CacPolicy::Lossy),
                "reject" => Some(CacPolicy::Reject),
                "overflow" => Some(CacPolicy::Overflow),
                _ => None,
            }
        }),
        overflow_threshold: from_u64(sbc.and_then(|s| s.get("overflow_threshold"))),
        media_mode: from_str(sbc.and_then(|s| s.get("media_mode"))).and_then(|s| {
            match s.as_str() {
                "none" => Some(MediaMode::None),
                "bypass" => Some(MediaMode::Bypass),
                "auto" => Some(MediaMode::Auto),
                "force_transcode" => Some(MediaMode::ForceTranscode),
                _ => None,
            }
        }),
        video_policy: from_str(sbc.and_then(|s| s.get("video_policy"))).and_then(|s| {
            match s.as_str() {
                "pass_through" => Some(VideoPolicy::PassThrough),
                "strip" => Some(VideoPolicy::Strip),
                "transcode" => Some(VideoPolicy::Transcode),
                _ => None,
            }
        }),
        header_rules: sbc
            .and_then(|s| s.get("header_rules"))
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        header_passthrough: sbc
            .and_then(|s| s.get("header_passthrough"))
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        ringback: sbc
            .and_then(|s| s.get("ringback"))
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        profile: from_str(sbc.and_then(|s| s.get("profile"))),
        external_ip: from_str(sbc.and_then(|s| s.get("external_ip"))),
        bind_ip: from_str(sbc.and_then(|s| s.get("bind_ip"))),
        ice_lite: from_bool(sbc.and_then(|s| s.get("ice_lite"))),
        passthrough_custom_sdp_attrs: from_bool(
            sbc.and_then(|s| s.get("passthrough_custom_sdp_attrs")),
        ),
        nat_fix: from_bool(sbc.and_then(|s| s.get("nat_fix"))),
        retry_policy: sbc
            .and_then(|s| s.get("retry_policy"))
            .and_then(|v| serde_json::from_value::<super::routing::RetryPolicy>(v.clone()).ok())
            .filter(|policy| policy.validate().is_ok()),
        diversion_headers: from_bool(sbc.and_then(|s| s.get("diversion_headers"))),
        history_info: from_bool(sbc.and_then(|s| s.get("history_info"))),
        max_ring_time: from_u64(sbc.and_then(|s| s.get("max_ring_time"))),
        codec: codecs,
        recording: if recording.is_some() { recording } else { None },
        ..Default::default()
    }
}

pub fn convert_trunk(model: sip_trunk::Model) -> Option<(String, TrunkConfig)> {
    let dest = model
        .sip_server
        .clone()
        .or(model.outbound_proxy.clone())
        .unwrap_or_default();

    let backup_dest = model
        .outbound_proxy
        .clone()
        .filter(|outbound| *outbound != dest);

    let transport = Some(model.sip_transport.as_str().to_string());

    let inbound_hosts = extract_string_array(model.allowed_ips.clone());

    let recording = model
        .metadata
        .as_ref()
        .and_then(recording_policy_from_metadata);

    // Base trunk config
    let mut trunk = TrunkConfig {
        dest,
        outbound_proxy: backup_dest.clone(),
        backup_dest,
        username: model.register_username.filter(|user| !user.trim().is_empty())
            .or_else(|| model.auth_username.clone()),
        auth_username: model.auth_username,
        password: model.auth_password,
        codec: Vec::new(),
        disabled: Some(!model.is_active),
        max_calls: model.max_concurrent.map(|v| v as u32),
        max_cps: model.max_cps.map(|v| v as u32),
        max_call_duration: model
            .max_call_duration
            .filter(|secs| *secs > 0)
            .map(|secs| secs as u32),
        weight: None,
        transport,
        id: Some(model.id),
        direction: Some(model.direction.into()),
        inbound_hosts,
        recording,
        incoming_from_user_prefix: model.incoming_from_user_prefix,
        incoming_to_user_prefix: model.incoming_to_user_prefix,
        country: None,
        policy: None,
        register_enabled: if model.register_enabled {
            Some(true)
        } else {
            None
        },
        register_expires: model.register_expires.map(|v| v as u32),
        register_extra_headers: model
            .register_extra_headers
            .and_then(|v| serde_json::from_value(v).ok()),
        rewrite_hostport: model.rewrite_hostport,
        did_numbers: model
            .did_numbers
            .clone()
            .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
            .unwrap_or_default(),
        origin: ConfigOrigin::embedded(),
        ..Default::default()
    };

    // Merge SBC metadata overrides (only if the corresponding metadata field exists)
    if let Some(ref meta) = model.metadata {
        if meta.get("sbc").is_some() {
            let sbc = sbc_config_from_metadata(meta);
            trunk.send_p_asserted_identity = sbc.send_p_asserted_identity;
            trunk.support_prack = sbc.support_prack;
            if sbc.call_id_mode.is_some() {
                trunk.call_id_mode = sbc.call_id_mode;
            }
            if sbc.session_id_header.is_some() {
                trunk.session_id_header = sbc.session_id_header;
            }
            if sbc.health_check_enabled.is_some() {
                trunk.health_check_enabled = sbc.health_check_enabled;
            }
            if sbc.health_check_per_ip.is_some() {
                trunk.health_check_per_ip = sbc.health_check_per_ip;
            }
            if sbc.health_check_interval_secs.is_some() {
                trunk.health_check_interval_secs = sbc.health_check_interval_secs;
            }
            if sbc.health_check_probe_count.is_some() {
                trunk.health_check_probe_count = sbc.health_check_probe_count;
            }
            if sbc.health_check_fallback_trunk.is_some() {
                trunk.health_check_fallback_trunk = sbc.health_check_fallback_trunk;
            }
            if sbc.cac_policy.is_some() {
                trunk.cac_policy = sbc.cac_policy;
            }
            if sbc.overflow_threshold.is_some() {
                trunk.overflow_threshold = sbc.overflow_threshold;
            }
            if sbc.media_mode.is_some() {
                trunk.media_mode = sbc.media_mode;
            }
            if sbc.video_policy.is_some() {
                trunk.video_policy = sbc.video_policy;
            }
            if sbc.header_rules.is_some() {
                trunk.header_rules = sbc.header_rules;
            }
            if sbc.header_passthrough.is_some() {
                trunk.header_passthrough = sbc.header_passthrough;
            }
            if !sbc.codec.is_empty() {
                trunk.codec = sbc.codec;
            }
            if sbc.recording.is_some() {
                trunk.recording = sbc.recording;
            }
            if sbc.ringback.is_some() {
                trunk.ringback = sbc.ringback;
            }
            if sbc.profile.is_some() {
                trunk.profile = sbc.profile;
            }
            if sbc.external_ip.is_some() {
                trunk.external_ip = sbc.external_ip;
            }
            if sbc.bind_ip.is_some() {
                trunk.bind_ip = sbc.bind_ip;
            }
            if sbc.ice_lite.is_some() {
                trunk.ice_lite = sbc.ice_lite;
            }
            if sbc.passthrough_custom_sdp_attrs.is_some() {
                trunk.passthrough_custom_sdp_attrs = sbc.passthrough_custom_sdp_attrs;
            }
            if sbc.nat_fix.is_some() {
                trunk.nat_fix = sbc.nat_fix;
            }
            if sbc.retry_policy.is_some() {
                trunk.retry_policy = sbc.retry_policy;
            }
            if sbc.max_ring_time.is_some() {
                trunk.max_ring_time = sbc.max_ring_time;
            }
        }
    }

    Some((model.name, trunk))
}

pub(crate) async fn load_routes_from_db(
    db: &DatabaseConnection,
    trunk_lookup: &HashMap<i64, String>,
    ivr_dir: Option<&Path>,
    config_store: Option<&GeneratedConfigStore>,
) -> Result<Vec<RouteRule>> {
    // Paused routes are exported as well and carry `disabled = true` so the
    // generated config mirrors the full routing table; the matcher skips them
    // at runtime.
    let models = routing::Entity::find()
        .order_by_desc(routing::Column::Priority)
        .all(db)
        .await?;

    let mut routes = Vec::new();
    for model in models {
        if let Some(route) = convert_route(model, trunk_lookup, ivr_dir, config_store)
            .await
            .context("convert route")?
        {
            routes.push(route);
        }
    }
    Ok(routes)
}

pub(crate) fn recording_policy_from_metadata(value: &serde_json::Value) -> Option<RecordingPolicy> {
    value
        .get("recording")
        .and_then(|entry| serde_json::from_value::<RecordingPolicy>(entry.clone()).ok())
}

#[derive(Debug, Default, Deserialize)]
struct RouteMetadataDocument {
    #[serde(default)]
    action: Option<RouteMetadataAction>,
}

#[derive(Debug, Default, Deserialize)]
struct RouteMetadataAction {
    #[serde(default)]
    target_type: Option<String>,
    #[serde(default)]
    queue_file: Option<String>,
    #[serde(default)]
    voicemail_extension: Option<String>,
    #[serde(default)]
    ivr_file: Option<String>,
    #[serde(default)]
    realtime_preset: Option<String>,
}

async fn convert_route(
    model: routing::Model,
    trunk_lookup: &HashMap<i64, String>,
    ivr_dir: Option<&Path>,
    config_store: Option<&GeneratedConfigStore>,
) -> Result<Option<RouteRule>> {
    let mut match_conditions = MatchConditions::default();
    if let Some(pattern) = model.source_pattern.clone()
        && !pattern.is_empty()
    {
        match_conditions.from_user = Some(pattern);
    }
    if let Some(pattern) = model.destination_pattern.clone()
        && !pattern.is_empty()
    {
        match_conditions.to_user = Some(pattern);
    }

    if let Some(filters) = model.header_filters.clone()
        && let Ok(map) = serde_json::from_value::<HashMap<String, String>>(filters)
    {
        apply_match_filters(&mut match_conditions, map);
    }
    finalize_match_conditions(&mut match_conditions);

    let direction = match model.direction {
        crate::models::routing::RoutingDirection::Any => crate::proxy::routing::RouteDirection::Any,
        crate::models::routing::RoutingDirection::Inbound => crate::proxy::routing::RouteDirection::Inbound,
        crate::models::routing::RoutingDirection::Outbound => crate::proxy::routing::RouteDirection::Outbound,
    };

    let rewrite_rules = model
        .rewrite_rules
        .clone()
        .and_then(|value| serde_json::from_value::<RewriteRules>(value).ok())
        .map(|mut rules| {
            normalize_rewrite_rules(&mut rules);
            rules
        });

    #[derive(Deserialize)]
    struct RouteTrunkDocument {
        name: String,
    }

    let target_trunks: Vec<String> = model
        .target_trunks
        .clone()
        .and_then(|value| serde_json::from_value::<Vec<RouteTrunkDocument>>(value).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|trunk| trunk.name)
        .collect::<Vec<_>>();

    let dest = if target_trunks.is_empty() {
        None
    } else if target_trunks.len() == 1 {
        Some(DestConfig::Single(target_trunks[0].clone()))
    } else {
        Some(DestConfig::Multiple(target_trunks))
    };

    let mut action = RouteAction::default();
    if let Some(dest) = dest {
        action.dest = Some(dest);
    }
    action.select = model.selection_strategy.as_str().to_string();
    action.hash_key = model.hash_key.clone();

    if let Some(metadata) = model.metadata.clone()
        && let Ok(doc) = serde_json::from_value::<RouteMetadataDocument>(metadata)
        && let Some(meta_action) = doc.action
    {
        apply_route_metadata(&mut action, meta_action, ivr_dir, config_store).await;
    }

    let mut source_trunks = Vec::new();
    let mut source_trunk_ids = Vec::new();
    if let Some(id) = model.source_trunk_id {
        source_trunk_ids.push(id);
        if let Some(name) = trunk_lookup.get(&id) {
            source_trunks.push(name.clone());
        }
    }

    let route = RouteRule {
        direction,
        id: Some(model.id),
        name: model.name,
        description: model.description,
        priority: model.priority,
        source_trunks,
        source_trunk_ids,
        match_conditions,
        rewrite: rewrite_rules,
        action,
        disabled: (!model.is_active).then_some(true),
        policy: None,
        origin: ConfigOrigin::embedded(),
        codecs: Vec::new(),
        disable_ice_servers: None,
        max_ring_time: None,
    };
    Ok(Some(route))
}

fn sanitize_ivr_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn resolve_ivr_name_to_path(name: &str, ivr_dir: &Path) -> String {
    let sanitized = sanitize_ivr_filename(name);
    let hand_written = ivr_dir.join(format!("{}.toml", sanitized));
    if hand_written.exists() {
        return hand_written.to_string_lossy().to_string();
    }
    let generated = ivr_dir.join(format!("{}.generated.toml", sanitized));
    if generated.exists() {
        return generated.to_string_lossy().to_string();
    }
    hand_written.to_string_lossy().to_string()
}

async fn apply_route_metadata(
    action: &mut RouteAction,
    meta: RouteMetadataAction,
    ivr_dir: Option<&Path>,
    config_store: Option<&GeneratedConfigStore>,
) {
    let target_type = meta
        .target_type
        .as_deref()
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "sip_trunk".to_string());

    match target_type.as_str() {
        "queue" => {
            if let Some(queue_path) = sanitize_metadata_string(meta.queue_file) {
                action.queue = Some(queue_path);
            }
        }
        "voicemail" => {
            let ext = sanitize_metadata_string(meta.voicemail_extension).unwrap_or_default();
            action.app = Some("voicemail".to_string());
            action.app_params = Some(serde_json::json!({ "extension": ext }));
        }
        "ivr" => {
            if let Some(file) = sanitize_metadata_string(meta.ivr_file) {
                let file_path = if let Some(store) = config_store
                    && store.is_db()
                {
                    if store
                        .exists(
                            "ivr",
                            &format!("{}.generated.toml", sanitize_ivr_filename(&file)),
                        )
                        .await
                        .unwrap_or(false)
                    {
                        format!("db://ivr/{}.generated.toml", sanitize_ivr_filename(&file))
                    } else if store
                        .exists("ivr", &format!("{}.toml", sanitize_ivr_filename(&file)))
                        .await
                        .unwrap_or(false)
                    {
                        format!("db://ivr/{}.toml", sanitize_ivr_filename(&file))
                    } else if let Some(dir) = ivr_dir {
                        resolve_ivr_name_to_path(&file, dir)
                    } else {
                        file
                    }
                } else if let Some(dir) = ivr_dir {
                    resolve_ivr_name_to_path(&file, dir)
                } else {
                    file
                };
                action.app = Some("ivr".to_string());
                action.app_params = Some(serde_json::json!({ "file": file_path }));
            }
        }
        "realtime" => {
            if let Some(preset) = sanitize_metadata_string(meta.realtime_preset) {
                action.app = Some("realtime".to_string());
                action.app_params = Some(serde_json::json!({ "preset": preset }));
            }
        }
        _ => {}
    }
}

fn set_field(target: &mut Option<String>, value: &str) {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return;
    }
    match target {
        Some(existing) if existing == trimmed => {}
        _ => *target = Some(trimmed.to_string()),
    }
}

fn sanitize_metadata_string(value: Option<String>) -> Option<String> {
    value
        .map(|raw| raw.trim().to_string())
        .filter(|trimmed| !trimmed.is_empty())
}

fn canonical_condition_key(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace(['_', '-'], ".")
}

fn handle_match_key(match_conditions: &mut MatchConditions, key: &str, value: &str) -> bool {
    let trimmed_key = key.trim();
    if trimmed_key.is_empty() {
        return true;
    }
    let canonical = canonical_condition_key(trimmed_key);
    match canonical.as_str() {
        "from.user" | "caller" | "from" => {
            set_field(&mut match_conditions.from_user, value);
            true
        }
        "from.host" => {
            set_field(&mut match_conditions.from_host, value);
            true
        }
        "to.user" | "callee" | "to" => {
            set_field(&mut match_conditions.to_user, value);
            true
        }
        "to.user.prefix" => {
            set_field(&mut match_conditions.to_user_prefix, value);
            true
        }
        "to.host" => {
            set_field(&mut match_conditions.to_host, value);
            true
        }
        "to.port" => {
            set_field(&mut match_conditions.to_port, value);
            true
        }
        "request.uri.user" => {
            set_field(&mut match_conditions.request_uri_user, value);
            true
        }
        "request.uri.host" => {
            set_field(&mut match_conditions.request_uri_host, value);
            true
        }
        "request.uri.port" => {
            set_field(&mut match_conditions.request_uri_port, value);
            true
        }
        _ => false,
    }
}

fn apply_match_filters(match_conditions: &mut MatchConditions, map: HashMap<String, String>) {
    let mut headers = HashMap::new();
    for (key, raw_value) in map {
        let value = raw_value.trim();
        if value.is_empty() {
            continue;
        }
        if handle_match_key(match_conditions, &key, value) {
            continue;
        }
        headers.insert(key.trim().to_string(), value.to_string());
    }
    match_conditions.headers = headers;
}

fn finalize_match_conditions(match_conditions: &mut MatchConditions) {
    if let Some(value) = match_conditions.from.take() {
        set_field(&mut match_conditions.from_user, value.as_str());
    }
    if let Some(value) = match_conditions.caller.take() {
        set_field(&mut match_conditions.from_user, value.as_str());
    }
    if let Some(value) = match_conditions.to.take() {
        set_field(&mut match_conditions.to_user, value.as_str());
    }
    if let Some(value) = match_conditions.callee.take() {
        set_field(&mut match_conditions.to_user, value.as_str());
    }

    let entries = std::mem::take(&mut match_conditions.headers);
    for (key, raw_value) in entries {
        let trimmed_key = key.trim();
        if trimmed_key.is_empty() {
            continue;
        }
        let value = raw_value.trim();
        if value.is_empty() {
            continue;
        }
        if handle_match_key(match_conditions, trimmed_key, value) {
            continue;
        }
        match_conditions
            .headers
            .insert(trimmed_key.to_string(), value.to_string());
    }
}

fn handle_rewrite_key(rules: &mut RewriteRules, key: &str, value: &str) -> bool {
    let trimmed_key = key.trim();
    if trimmed_key.is_empty() {
        return true;
    }
    let canonical = canonical_condition_key(trimmed_key);
    match canonical.as_str() {
        "from.user" => {
            set_field(&mut rules.from_user, value);
            true
        }
        "from.host" => {
            set_field(&mut rules.from_host, value);
            true
        }
        "to.user" => {
            set_field(&mut rules.to_user, value);
            true
        }
        "to.host" => {
            set_field(&mut rules.to_host, value);
            true
        }
        "to.port" => {
            set_field(&mut rules.to_port, value);
            true
        }
        "request.uri.user" => {
            set_field(&mut rules.request_uri_user, value);
            true
        }
        "request.uri.host" => {
            set_field(&mut rules.request_uri_host, value);
            true
        }
        "request.uri.port" => {
            set_field(&mut rules.request_uri_port, value);
            true
        }
        _ => false,
    }
}

fn normalize_rewrite_rules(rules: &mut RewriteRules) {
    let mut headers = HashMap::new();
    let existing = std::mem::take(&mut rules.headers);
    for (key, raw_value) in existing {
        let value = raw_value.trim();
        if value.is_empty() {
            continue;
        }
        if handle_rewrite_key(rules, &key, value) {
            continue;
        }
        headers.insert(key.trim().to_string(), value.to_string());
    }
    rules.headers = headers;
}

fn extract_string_array(value: Option<serde_json::value::Value>) -> Vec<String> {
    match value {
        Some(json) => match json {
            serde_json::Value::Array(items) => items
                .into_iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect(),
            serde_json::Value::String(s) => vec![s],
            _ => Vec::new(),
        },
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, Database};
    use sea_orm_migration::{MigrationTrait, SchemaManager};

    #[tokio::test]
    async fn startup_generates_and_loads_active_trunks_from_database() {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let manager = SchemaManager::new(&db);
        sip_trunk::Migration
            .up(&manager)
            .await
            .expect("create sip trunk table");

        let active = sip_trunk::ActiveModel {
            name: Set("database-inbound".to_string()),
            direction: Set(sip_trunk::SipTrunkDirection::Inbound),
            allowed_ips: Set(Some(serde_json::json!(["203.0.113.10"]))),
            max_cps: Set(Some(3)),
            max_concurrent: Set(Some(4)),
            is_active: Set(true),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert active trunk");
        sip_trunk::ActiveModel {
            name: Set("inactive-database-inbound".to_string()),
            direction: Set(sip_trunk::SipTrunkDirection::Inbound),
            allowed_ips: Set(Some(serde_json::json!(["203.0.113.11"]))),
            is_active: Set(false),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert inactive trunk");

        let generated_dir = tempfile::tempdir().expect("create temporary generated config dir");
        let mut config = ProxyConfig::default();
        config.acl_rules = None;
        config.generated_dir = generated_dir.path().to_string_lossy().to_string();

        let context = ProxyDataContext::new(Arc::new(config), Some(db), None)
            .await
            .expect("initialize proxy data without a generated trunk file");
        let trunks = context.trunks_snapshot();

        assert_eq!(
            context.acl_rules_snapshot(),
            vec!["allow all".to_string(), "deny all".to_string()]
        );
        assert_eq!(trunks.len(), 1);
        let trunk = trunks
            .get("database-inbound")
            .expect("active database trunk should be loaded at startup");
        assert_eq!(trunk.id, Some(active.id));
        assert_eq!(trunk.inbound_hosts, vec!["203.0.113.10"]);
        assert_eq!(
            trunk.cps_limiter.as_ref().map(|limiter| limiter.limit()),
            Some(3)
        );
        assert_eq!(
            trunk
                .concurrent_call_limiter
                .as_ref()
                .map(|limiter| limiter.limit()),
            Some(4)
        );
        assert!(!trunks.contains_key("inactive-database-inbound"));
        assert!(
            generated_dir
                .path()
                .join("trunks/trunks.generated.toml")
                .exists()
        );
        let source_network = IpNet::from(
            "203.0.113.10"
                .parse::<IpAddr>()
                .expect("parse inbound source IP"),
        );
        assert!(
            context
                .acl_inbound_trunks
                .load()
                .cover_values(&source_network)
                .any(|candidates| candidates
                    .iter()
                    .any(|candidate| candidate.name == "database-inbound"))
        );
    }

    #[test]
    fn slugify_queue_name_strips_whitespace() {
        assert_eq!(
            queue_files::slugify_queue_name("  Sales Support  "),
            "sales-support"
        );
        assert_eq!(queue_files::slugify_queue_name("UPPER_case"), "upper-case");
        assert_eq!(queue_files::slugify_queue_name("..special??"), "special");
    }

    #[tokio::test]
    async fn routes_are_loaded_with_higher_priority_values_first() {
        let mut config = ProxyConfig::default();
        config.routes = Some(vec![
            RouteRule {
                direction: Default::default(),
                name: "low".to_string(),
                priority: 1,
                ..Default::default()
            },
            RouteRule {
                direction: Default::default(),
                name: "high-first".to_string(),
                priority: 10,
                ..Default::default()
            },
            RouteRule {
                direction: Default::default(),
                name: "high-second".to_string(),
                priority: 10,
                ..Default::default()
            },
            RouteRule {
                direction: Default::default(),
                name: "middle".to_string(),
                priority: 5,
                ..Default::default()
            },
        ]);

        let context = ProxyDataContext::new(Arc::new(config), None, None)
            .await
            .expect("initialize proxy data");
        let route_names: Vec<_> = context
            .routes_snapshot()
            .into_iter()
            .map(|route| route.name)
            .collect();

        assert_eq!(
            route_names,
            vec!["high-first", "high-second", "middle", "low"]
        );
    }

    #[tokio::test]
    async fn convert_route_keeps_database_id() {
        // DB routes must preserve `rustpbx_routes.id` on the runtime rule so
        // the CDR can reference the matched route.
        let model = routing::Model {
            id: 42,
            name: "us-outbound".to_string(),
            description: None,
            direction: routing::RoutingDirection::Outbound,
            priority: 100,
            is_active: true,
            selection_strategy: routing::RoutingSelectionStrategy::RoundRobin,
            hash_key: None,
            source_trunk_id: None,
            default_trunk_id: None,
            source_pattern: None,
            destination_pattern: Some("1001".to_string()),
            header_filters: None,
            rewrite_rules: None,
            target_trunks: None,
            owner: None,
            notes: None,
            metadata: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            last_deployed_at: None,
        };
        let trunk_lookup = HashMap::new();
        let route = convert_route(model, &trunk_lookup, None, None)
            .await
            .expect("convert route")
            .expect("route produced");
        assert_eq!(route.id, Some(42));
        assert_eq!(route.name, "us-outbound");
        assert_eq!(
            route.direction,
            crate::proxy::routing::RouteDirection::Outbound,
            "the stored direction rides into the runtime rule"
        );

        let mut model = route_model_fixture(7, "inbound-only", 100, true);
        model.direction = routing::RoutingDirection::Inbound;
        let route = convert_route(model, &trunk_lookup, None, None)
            .await
            .expect("convert route")
            .expect("route produced");
        assert_eq!(
            route.direction,
            crate::proxy::routing::RouteDirection::Inbound,
        );

        let mut model = route_model_fixture(8, "unrestricted", 100, true);
        model.direction = routing::RoutingDirection::Any;
        let route = convert_route(model, &trunk_lookup, None, None)
            .await
            .expect("convert route")
            .expect("route produced");
        assert_eq!(route.direction, crate::proxy::routing::RouteDirection::Any);
        let toml = toml::to_string(&route).expect("serialize");
        assert!(
            !toml.contains("direction"),
            "`any` is the default and is not written into the rule document"
        );
    }

    fn route_model_fixture(id: i64, name: &str, priority: i32, is_active: bool) -> routing::Model {
        routing::Model {
            id,
            name: name.to_string(),
            description: None,
            direction: routing::RoutingDirection::Outbound,
            priority,
            is_active,
            selection_strategy: routing::RoutingSelectionStrategy::RoundRobin,
            hash_key: None,
            source_trunk_id: None,
            default_trunk_id: None,
            source_pattern: None,
            destination_pattern: Some("1001".to_string()),
            header_filters: None,
            rewrite_rules: None,
            target_trunks: None,
            owner: None,
            notes: None,
            metadata: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            last_deployed_at: None,
        }
    }

    #[tokio::test]
    async fn convert_route_marks_paused_routes_disabled() {
        // Paused routes must serialize `disabled = true` so the generated
        // config keeps them visible while the matcher skips them at runtime;
        // active routes must not emit the field at all.
        let trunk_lookup = HashMap::new();

        let paused = convert_route(
            route_model_fixture(1, "paused-route", 10, false),
            &trunk_lookup,
            None,
            None,
        )
        .await
        .expect("convert paused route")
        .expect("paused route produced");
        assert_eq!(paused.disabled, Some(true));
        let paused_toml = serialize_routes_toml(&[paused]).expect("serialize paused route");
        assert!(paused_toml.contains("disabled = true"));

        let active = convert_route(
            route_model_fixture(2, "active-route", 10, true),
            &trunk_lookup,
            None,
            None,
        )
        .await
        .expect("convert active route")
        .expect("active route produced");
        assert_eq!(active.disabled, None);
        let active_toml = serialize_routes_toml(&[active]).expect("serialize active route");
        assert!(!active_toml.contains("disabled"));
    }

    #[tokio::test]
    async fn load_routes_from_db_exports_paused_routes_as_disabled() {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let manager = SchemaManager::new(&db);
        sip_trunk::Migration
            .up(&manager)
            .await
            .expect("create sip trunk table");
        routing::Migration
            .up(&manager)
            .await
            .expect("create routing table");

        routing::ActiveModel {
            name: Set("active-first".to_string()),
            priority: Set(10),
            is_active: Set(true),
            destination_pattern: Set(Some("1001".to_string())),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert active route");
        routing::ActiveModel {
            name: Set("paused-second".to_string()),
            priority: Set(5),
            is_active: Set(false),
            destination_pattern: Set(Some("1001".to_string())),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert paused route");

        let trunk_lookup = HashMap::new();
        let routes = load_routes_from_db(&db, &trunk_lookup, None, None)
            .await
            .expect("load routes from db");

        // Both routes are exported, ordered by priority (higher first), and
        // the paused one carries `disabled = true`.
        let names: Vec<_> = routes.iter().map(|route| route.name.as_str()).collect();
        assert_eq!(names, vec!["active-first", "paused-second"]);
        assert_eq!(routes[0].disabled, None);
        assert_eq!(routes[1].disabled, Some(true));
    }

    /// Real-world `db://routes/routes.generated.toml` content (trimmed to the
    /// entries relevant for callee `88880002`; route names anglicized).
    const PRODUCTION_GENERATED_ROUTES_TOML: &str = r#"
[[routes]]
name = "staging-inbound"
id = 22
priority = 1071
select = "rr"
app = "ivr"
auto_answer = true

[routes.match]
"to.user" = "^88880002$"

[routes.rewrite]
"header.Vendor-Entry-Node-ID" = "1411020000U"
"header.tenantId" = "didi"
"header.Vendor-Business-Type" = "1411"
"header.Vendor-Customer-Type" = "2"

[routes.app_params]
file = "db://ivr/lf-step-ivr.generated.toml"

[[routes]]
name = "chunsun-drivers-test"
id = 32
priority = 1001
select = "rr"
app = "ivr"
auto_answer = true
disabled = true

[routes.match]
"to.user" = "^(88880002)$"

[routes.rewrite]
"header.tenantid" = "didi"
"header.x-entry-node-id" = "3420000U"
"header.x-customer-type" = "2"
"header.x-business-type" = "34"
"header.routepoint" = "chunsun-drivers-test"

[routes.app_params]
file = "db://ivr/lf-step-ivr.generated.toml"

[[routes]]
name = "test-route"
id = 2
priority = 100
select = "rr"
app = "ivr"
auto_answer = true

[routes.match]
"from.user" = "^0001212000(.*)|183****8383$"

[routes.app_params]
file = "db://ivr/lf-step-ivr.generated.toml"
"#;

    fn parse_generated_routes(toml_str: &str) -> Vec<RouteRule> {
        let data: RouteIncludeFile = toml::from_str(toml_str).expect("parse generated routes toml");
        let mut routes = data.routes;
        // Mirror `reload_routes`: same order the runtime snapshot uses.
        crate::proxy::routing::sort_routes_for_match(&mut routes);
        routes
    }

    async fn match_callee_88880002(
        routes: &Vec<RouteRule>,
    ) -> crate::proxy::routing::matcher::RouteTrace {
        use crate::proxy::routing::matcher::match_invite_with_trace;
        use crate::proxy::tests::common::create_test_request;
        use rsipstack::dialog::invitation::InviteOption;

        let uri = rsipstack::sip::Uri::try_from("sip:88880002@10.0.0.1").expect("callee uri");
        let option = InviteOption {
            caller: uri.clone(),
            callee: uri,
            ..Default::default()
        };
        let origin = create_test_request(
            rsipstack::sip::Method::Invite,
            "88880002",
            None,
            "10.0.0.1",
            None,
        );

        let mut trace = crate::proxy::routing::matcher::RouteTrace::default();
        let result = match_invite_with_trace(
            None,
            Some(routes),
            None,
            option,
            &origin,
            None,
            Arc::new(crate::call::RoutingState::new()),
            &crate::call::DialDirection::Inbound,
            &mut trace,
        )
        .await
        .expect("match invite");
        assert!(
            matches!(result, crate::config::RouteResult::Application { .. }),
            "expected an ivr application route"
        );
        trace
    }

    #[tokio::test]
    async fn generated_toml_routes_match_higher_priority_and_skip_disabled() {
        // With the CURRENT generated file loaded, a call to 88880002 must hit
        // staging-inbound (priority 1071); chunsun-drivers-test is disabled and
        // must be skipped even though it also matches `to.user`.
        let routes = parse_generated_routes(PRODUCTION_GENERATED_ROUTES_TOML);

        let stale = routes
            .iter()
            .find(|route| route.name == "chunsun-drivers-test")
            .expect("chunsun-drivers-test route present");
        assert_eq!(stale.disabled, Some(true));
        assert_eq!(stale.priority, 1001);

        let trace = match_callee_88880002(&routes).await;
        assert_eq!(
            trace.matched_rule.as_deref(),
            Some("staging-inbound"),
            "the enabled higher-priority rule must win"
        );
    }

    #[tokio::test]
    async fn stale_snapshot_without_reload_reproduces_stale_route_match() {
        // Reproduces the production report: if the running proxy still holds
        // the OLD snapshot (chunsun-drivers-test still enabled,
        // staging-inbound not yet present), the same call hits
        // chunsun-drivers-test. This proves the discrepancy comes from a stale
        // runtime snapshot, not from rule evaluation.
        let mut routes = parse_generated_routes(PRODUCTION_GENERATED_ROUTES_TOML);
        routes.retain(|route| route.name != "staging-inbound");
        let stale = routes
            .iter_mut()
            .find(|route| route.name == "chunsun-drivers-test")
            .expect("chunsun-drivers-test route present");
        stale.disabled = None; // old snapshot: route was still active

        let trace = match_callee_88880002(&routes).await;
        assert_eq!(
            trace.matched_rule.as_deref(),
            Some("chunsun-drivers-test"),
            "a stale snapshot without the newer rule hits the old route"
        );
    }

    #[tokio::test]
    async fn route_metadata_sets_queue_fields() {
        let mut action = RouteAction::default();
        let meta = RouteMetadataAction {
            target_type: Some("queue".to_string()),
            queue_file: Some("queues/support.toml".to_string()),
            voicemail_extension: None,
            ivr_file: None,
            realtime_preset: None,
        };
        apply_route_metadata(&mut action, meta, None, None).await;
        assert_eq!(action.queue.as_deref(), Some("queues/support.toml"));
    }

    #[tokio::test]
    async fn route_metadata_sets_voicemail_fields() {
        let mut action = RouteAction::default();
        let meta = RouteMetadataAction {
            target_type: Some("voicemail".to_string()),
            queue_file: None,
            voicemail_extension: Some("1001".to_string()),
            ivr_file: None,
            realtime_preset: None,
        };
        apply_route_metadata(&mut action, meta, None, None).await;
        assert_eq!(action.app.as_deref(), Some("voicemail"));
        let params = action.app_params.unwrap();
        assert_eq!(params["extension"], "1001");
    }

    #[tokio::test]
    async fn route_metadata_sets_ivr_fields() {
        let mut action = RouteAction::default();
        let meta = RouteMetadataAction {
            target_type: Some("ivr".to_string()),
            queue_file: None,
            voicemail_extension: None,
            ivr_file: Some("config/ivr/main.toml".to_string()),
            realtime_preset: None,
        };
        apply_route_metadata(&mut action, meta, None, None).await;
        assert_eq!(action.app.as_deref(), Some("ivr"));
        let params = action.app_params.unwrap();
        assert_eq!(params["file"], "config/ivr/main.toml");
    }

    #[tokio::test]
    async fn route_metadata_sets_realtime_fields() {
        let mut action = RouteAction::default();
        let meta = RouteMetadataAction {
            target_type: Some("realtime".to_string()),
            queue_file: None,
            voicemail_extension: None,
            ivr_file: None,
            realtime_preset: Some("support-bot".to_string()),
        };
        apply_route_metadata(&mut action, meta, None, None).await;
        assert_eq!(action.app.as_deref(), Some("realtime"));
        let params = action.app_params.unwrap();
        assert_eq!(params["preset"], "support-bot");

        // An empty preset name must not produce a broken realtime action.
        let mut action = RouteAction::default();
        let meta = RouteMetadataAction {
            target_type: Some("realtime".to_string()),
            realtime_preset: Some("   ".to_string()),
            ..Default::default()
        };
        apply_route_metadata(&mut action, meta, None, None).await;
        assert!(action.app.is_none());
        assert!(action.app_params.is_none());
    }

    #[test]
    fn acl_module_presence_check() {
        let acl_enabled = |modules: Option<Vec<String>>| -> bool {
            modules.as_deref().unwrap_or(&[]).iter().any(|m| m == "acl")
        };

        assert!(!acl_enabled(None), "None modules → acl not enabled");
        assert!(
            !acl_enabled(Some(vec!["recording".to_string()])),
            "modules without acl → not enabled"
        );
        assert!(
            acl_enabled(Some(vec!["acl".to_string(), "recording".to_string()])),
            "modules with acl → enabled"
        );
        assert!(
            acl_enabled(Some(vec!["acl".to_string()])),
            "only acl → enabled"
        );
    }

    #[test]
    fn trunk_with_inbound_hosts_detected() {
        let mut trunks: HashMap<String, TrunkConfig> = HashMap::new();
        let no_hosts = TrunkConfig {
            dest: "sip:192.0.2.1".to_string(),
            inbound_hosts: vec![],
            ..Default::default()
        };
        let with_hosts = TrunkConfig {
            dest: "sip:192.0.2.2".to_string(),
            inbound_hosts: vec!["203.0.113.1".to_string()],
            ..Default::default()
        };

        trunks.insert("no-hosts".to_string(), no_hosts);
        assert!(
            !trunks.values().any(|t| !t.inbound_hosts.is_empty()),
            "no trunk has inbound_hosts"
        );

        trunks.insert("with-hosts".to_string(), with_hosts);
        assert!(
            trunks.values().any(|t| !t.inbound_hosts.is_empty()),
            "one trunk has inbound_hosts — warning should fire"
        );
    }

    #[test]
    fn sbc_config_extracts_ringback_from_metadata() {
        let meta: serde_json::Value = serde_json::from_str(
            r#"{
            "sbc": {
                "ringback": {
                    "busy": "/sounds/busy.wav",
                    "reject": "/sounds/reject.wav"
                }
            }
        }"#,
        )
        .unwrap();
        let cfg = sbc_config_from_metadata(&meta);
        let rb = cfg.ringback.as_ref().expect("ringback should be parsed");
        assert_eq!(rb.busy, Some("/sounds/busy.wav".to_string()));
        assert_eq!(rb.reject, Some("/sounds/reject.wav".to_string()));
    }

    #[test]
    fn sbc_config_ringback_absent_when_not_in_metadata() {
        let meta: serde_json::Value =
            serde_json::from_str(r#"{"sbc": {"media_mode": "bypass"}}"#).unwrap();
        let cfg = sbc_config_from_metadata(&meta);
        assert!(
            cfg.ringback.is_none(),
            "no ringback field → ringback should be None"
        );
    }

    #[tokio::test]
    async fn registration_identity_migration_preserves_existing_auth() {
        use sea_orm::{ConnectionTrait, Database, Statement, DbBackend};
        use sea_orm_migration::{MigrationTrait, SchemaManager};
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("CREATE TABLE rustpbx_sip_trunks (id INTEGER PRIMARY KEY, auth_username VARCHAR(160))").await.unwrap();
        db.execute_unprepared("INSERT INTO rustpbx_sip_trunks (id, auth_username) VALUES (1, 'legacy@ims.test')").await.unwrap();
        let manager = SchemaManager::new(&db);
        let migration = crate::models::add_sip_trunk_register_username::Migration;
        migration.up(&manager).await.unwrap();
        migration.up(&manager).await.unwrap();
        let row = db.query_one_raw(Statement::from_string(DbBackend::Sqlite,
            "SELECT auth_username, register_username FROM rustpbx_sip_trunks WHERE id = 1"
        )).await.unwrap().unwrap();
        assert_eq!(row.try_get::<String>("", "auth_username").unwrap(), "legacy@ims.test");
        assert_eq!(row.try_get::<Option<String>>("", "register_username").unwrap(), None);
    }

    #[tokio::test]
    async fn trunk_pai_is_per_trunk_and_defaults_to_disabled() {
        let generated_dir = tempfile::tempdir().unwrap();
        let mut config = ProxyConfig::default();
        config.generated_dir = generated_dir.path().to_string_lossy().to_string();
        let context = ProxyDataContext::new(Arc::new(config), None, None).await.unwrap();
        for (name, setting) in [("default", None), ("on", Some(true)), ("off", Some(false))] {
            context.trunks.insert(name.into(), TrunkConfig {
                dest: "sip:ims.example.com".into(),
                send_p_asserted_identity: setting,
                ..Default::default()
            });
        }
        let snapshot = context.trunks_snapshot();
        for (name, expected) in [("default", false), ("on", true), ("off", false)] {
            assert_eq!(snapshot[name].send_p_asserted_identity.unwrap_or(false), expected);
            assert_eq!(context.get_trunk(name).unwrap().send_p_asserted_identity.unwrap_or(false), expected);
        }
        assert_eq!(context.trunks.get("default").unwrap().send_p_asserted_identity, None);
        assert!(serde_json::to_value(ProxyConfig::default()).unwrap().get("send_p_asserted_identity").is_none());
    }

    #[test]
    fn convert_trunk_pai_option() {
        for setting in [None, Some(false), Some(true)] {
            let metadata = setting.map(|enabled| serde_json::json!({
                "sbc": {"send_p_asserted_identity": enabled}
            }));
            let model = sip_trunk::Model {
                name: "ims".into(),
                sip_server: Some("ims.example.com".into()),
                metadata,
                ..Default::default()
            };
            let (_, trunk) = convert_trunk(model).unwrap();
            assert_eq!(trunk.send_p_asserted_identity, setting);
        }
    }

    #[test]
    fn convert_trunk_support_prack_option() {
        for setting in [None, Some(false), Some(true)] {
            let metadata = setting.map(|enabled| serde_json::json!({
                "sbc": {"support_prack": enabled}
            }));
            let model = sip_trunk::Model {
                name: "ims".into(),
                sip_server: Some("ims.example.com".into()),
                metadata,
                ..Default::default()
            };
            let (_, trunk) = convert_trunk(model).unwrap();
            assert_eq!(trunk.support_prack, setting);
        }
    }

    #[test]
    fn convert_trunk_separates_registration_and_digest_identity() {
        for identity in [None, Some(""), Some("+12025550123")] {
            let model = sip_trunk::Model {
                name: "ims".into(),
                sip_server: Some("ims.example.com".into()),
                register_username: identity.map(str::to_string),
                auth_username: Some("12025550123@ims.example.com".into()),
                ..Default::default()
            };
            let (_, trunk) = convert_trunk(model).unwrap();
            assert_eq!(trunk.username.as_deref(), Some(identity.filter(|s| !s.is_empty())
                .unwrap_or("12025550123@ims.example.com")));
            assert_eq!(trunk.auth_username.as_deref(), Some("12025550123@ims.example.com"));
        }
    }

    #[test]
    fn convert_trunk_merges_sbc_ringback() {
        let model = sip_trunk::Model {
            id: 1,
            name: "test".to_string(),
            sip_server: Some("sip:1.2.3.4:5060".to_string()),
            metadata: Some(serde_json::json!({
                "sbc": {
                    "ringback": {
                        "offline": "/sounds/offline.wav",
                        "notfound": "/sounds/notfound.wav"
                    }
                }
            })),
            ..Default::default()
        };
        let (_, trunk) = convert_trunk(model).expect("should convert");
        let rb = trunk.ringback.as_ref().expect("ringback should be merged");
        assert_eq!(rb.offline, Some("/sounds/offline.wav".to_string()));
        assert_eq!(rb.notfound, Some("/sounds/notfound.wav".to_string()));
    }

    /// Console-managed trunks store the ICE-lite switch in
    /// `metadata.sbc.ice_lite` (no dedicated column): the parsed value must
    /// surface on the trunk config, absent → None (inherit global).
    #[test]
    fn convert_trunk_merges_sbc_ice_lite() {
        let model = sip_trunk::Model {
            id: 1,
            name: "teams".to_string(),
            sip_server: Some("sip:1.2.3.4:5060".to_string()),
            metadata: Some(serde_json::json!({"sbc": {"ice_lite": true}})),
            ..Default::default()
        };
        let (_, trunk) = convert_trunk(model).expect("should convert");
        assert_eq!(trunk.ice_lite, Some(true));

        let model = sip_trunk::Model {
            id: 2,
            name: "plain".to_string(),
            sip_server: Some("sip:1.2.3.4:5060".to_string()),
            ..Default::default()
        };
        let (_, trunk) = convert_trunk(model).expect("should convert");
        assert_eq!(trunk.ice_lite, None);
    }

    /// Console-managed trunks store the custom-SDP-attribute pass-through
    /// switch in `metadata.sbc.passthrough_custom_sdp_attrs` (no dedicated
    /// column): the parsed value must surface on the trunk config, absent →
    /// None (pass-through enabled by default).
    #[test]
    fn convert_trunk_merges_sbc_passthrough_custom_sdp_attrs() {
        let model = sip_trunk::Model {
            id: 1,
            name: "strict".to_string(),
            sip_server: Some("sip:1.2.3.4:5060".to_string()),
            metadata: Some(serde_json::json!({"sbc": {"passthrough_custom_sdp_attrs": false}})),
            ..Default::default()
        };
        let (_, trunk) = convert_trunk(model).expect("should convert");
        assert_eq!(trunk.passthrough_custom_sdp_attrs, Some(false));

        let model = sip_trunk::Model {
            id: 2,
            name: "plain".to_string(),
            sip_server: Some("sip:1.2.3.4:5060".to_string()),
            ..Default::default()
        };
        let (_, trunk) = convert_trunk(model).expect("should convert");
        assert_eq!(trunk.passthrough_custom_sdp_attrs, None);
    }

    /// Source and destination trunks merge with AND semantics: a single
    /// disabled trunk strips custom SDP attributes for the whole call.
    #[test]
    fn merge_trunk_media_hints_and_semantics_for_custom_sdp_attrs() {
        use crate::proxy::routing::matcher::merge_trunk_media_hints;
        use crate::proxy::routing::TrunkConfig;

        let disabled = TrunkConfig {
            passthrough_custom_sdp_attrs: Some(false),
            ..Default::default()
        };
        let enabled = TrunkConfig {
            passthrough_custom_sdp_attrs: Some(true),
            ..Default::default()
        };

        // Default: pass-through enabled.
        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &enabled);
        assert_eq!(hints.as_ref().unwrap().passthrough_custom_sdp_attrs, Some(true));

        // Source disabled + destination enabled → disabled.
        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &disabled);
        merge_trunk_media_hints(&mut hints, &enabled);
        assert_eq!(hints.as_ref().unwrap().passthrough_custom_sdp_attrs, Some(false));

        // Source enabled + destination disabled → disabled.
        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &enabled);
        merge_trunk_media_hints(&mut hints, &disabled);
        assert_eq!(hints.as_ref().unwrap().passthrough_custom_sdp_attrs, Some(false));

        // Both enabled → enabled.
        let mut hints = None;
        merge_trunk_media_hints(&mut hints, &enabled);
        merge_trunk_media_hints(&mut hints, &enabled);
        assert_eq!(hints.as_ref().unwrap().passthrough_custom_sdp_attrs, Some(true));
    }

    #[test]
    fn convert_trunk_keeps_registrar_dest_and_outbound_proxy_apart() {
        let model = sip_trunk::Model {
            id: 3,
            name: "via-sbc".to_string(),
            sip_server: Some("sip:registrar.carrier.example".to_string()),
            outbound_proxy: Some("sbc.carrier.example:5060".to_string()),
            ..Default::default()
        };
        let (_, trunk) = convert_trunk(model).expect("should convert");
        assert_eq!(trunk.dest, "sip:registrar.carrier.example");
        assert_eq!(trunk.outbound_proxy.as_deref(), Some("sbc.carrier.example:5060"));

        // Proxy alone becomes the destination itself, not a separate proxy.
        let model = sip_trunk::Model {
            id: 4,
            name: "proxy-only".to_string(),
            outbound_proxy: Some("sbc.carrier.example".to_string()),
            ..Default::default()
        };
        let (_, trunk) = convert_trunk(model).expect("should convert");
        assert_eq!(trunk.dest, "sbc.carrier.example");
        assert_eq!(trunk.outbound_proxy, None);
    }

    #[test]
    fn convert_trunk_merges_retry_policy_without_schema_fields() {
        let model = sip_trunk::Model {
            id: 3,
            name: "carrier".to_string(),
            sip_server: Some("sip:1.2.3.4:5060".to_string()),
            metadata: Some(serde_json::json!({"sbc": {
                "ice_lite": true,
                "max_ring_time": 20,
                "retry_policy": {"status_codes": [408, 503]}
            }})),
            ..Default::default()
        };
        let (_, trunk) = convert_trunk(model).expect("should convert");
        let policy = trunk.retry_policy.as_ref().expect("policy should be merged");
        assert_eq!(policy.status_codes, vec![408, 503]);
        assert_eq!(trunk.max_ring_time, Some(20));
        assert_eq!(trunk.ice_lite, Some(true));

        let encoded = toml::to_string(&trunk).expect("serialize trunk config");
        let decoded: TrunkConfig = toml::from_str(&encoded).expect("read trunk config");
        assert_eq!(decoded.retry_policy, trunk.retry_policy);
        assert!(sbc_config_from_metadata(&serde_json::json!({})).retry_policy.is_none());
        assert!(sbc_config_from_metadata(&serde_json::json!({"sbc": {
            "retry_policy": {"status_codes": [200]}
        }})).retry_policy.is_none());
    }

    /// Console/DB-managed trunks carry SBC overrides in `metadata.sbc`.
    /// `session_id_header` must survive the model → TrunkConfig conversion —
    /// otherwise per-trunk correlation headers silently fall back to the
    /// global default (or disappear entirely).
    #[test]
    fn convert_trunk_merges_sbc_session_id_header() {
        let model = sip_trunk::Model {
            id: 7,
            name: "g-system".to_string(),
            sip_server: Some("sip:10.0.0.9:5060".to_string()),
            metadata: Some(serde_json::json!({
                "sbc": {"session_id_header": "X-GSession-ID"}
            })),
            ..Default::default()
        };
        let (_, trunk) = convert_trunk(model).expect("should convert");
        assert_eq!(
            trunk.session_id_header.as_deref(),
            Some("X-GSession-ID")
        );
    }

    #[test]
    fn convert_trunk_no_ringback_without_sbc_metadata() {
        let model = sip_trunk::Model {
            id: 2,
            name: "test-no-sbc".to_string(),
            sip_server: Some("sip:5.6.7.8:5060".to_string()),
            metadata: None,
            ..Default::default()
        };
        let (_, trunk) = convert_trunk(model).expect("should convert");
        assert!(trunk.ringback.is_none(), "no metadata → no ringback");
    }

    /// The `max_call_duration` column reaches the trunk; 0 means no limit.
    #[test]
    fn convert_trunk_maps_max_call_duration() {
        let model = |secs| sip_trunk::Model {
            id: 1,
            name: "limited".to_string(),
            sip_server: Some("sip:203.0.113.52:5060".to_string()),
            max_call_duration: secs,
            ..Default::default()
        };
        let limit = |secs| {
            convert_trunk(model(secs))
                .expect("should convert")
                .1
                .max_call_duration
        };
        assert_eq!(limit(Some(3600)), Some(3600));
        assert_eq!(limit(Some(0)), None);
        assert_eq!(limit(None), None);
    }

    /// `metadata.sbc.nat_fix` (no dedicated column) must reach the trunk.
    #[test]
    fn convert_trunk_merges_sbc_nat_fix() {
        let model = sip_trunk::Model {
            id: 1,
            name: "nat-trunk".to_string(),
            sip_server: Some("sip:203.0.113.52:5060".to_string()),
            metadata: Some(serde_json::json!({"sbc": {"nat_fix": false}})),
            ..Default::default()
        };
        let (_, trunk) = convert_trunk(model).unwrap();
        assert_eq!(trunk.nat_fix, Some(false));
    }

    #[test]
    fn dest_to_ipnet_bare_ip() {
        let net = ProxyDataContext::dest_to_ipnet("192.168.1.1");
        assert_eq!(net, Some("192.168.1.1/32".parse().unwrap()));
    }

    #[test]
    fn dest_to_ipnet_ip_with_port() {
        let net = ProxyDataContext::dest_to_ipnet("198.51.100.210:7731");
        assert_eq!(net, Some("198.51.100.210/32".parse().unwrap()));
    }

    #[test]
    fn dest_to_ipnet_cidr() {
        let net = ProxyDataContext::dest_to_ipnet("10.0.0.0/24");
        assert_eq!(net, Some("10.0.0.0/24".parse().unwrap()));
    }

    #[test]
    fn dest_to_ipnet_sip_prefix() {
        let net = ProxyDataContext::dest_to_ipnet("sip:192.168.1.1");
        assert_eq!(net, Some("192.168.1.1/32".parse().unwrap()));
    }

    #[test]
    fn dest_to_ipnet_sip_with_port() {
        let net = ProxyDataContext::dest_to_ipnet("sip:198.51.100.210:7731");
        assert_eq!(net, Some("198.51.100.210/32".parse().unwrap()));
    }

    #[test]
    fn dest_to_ipnet_sips_with_port() {
        for value in ["sips:198.51.100.210:5061", "SIPS:198.51.100.210:5061"] {
            assert_eq!(
                ProxyDataContext::dest_to_ipnet(value),
                Some("198.51.100.210/32".parse().unwrap())
            );
        }
    }

    #[test]
    fn dest_to_ipnet_hostname_returns_none() {
        let net = ProxyDataContext::dest_to_ipnet("sip.provider.com");
        assert_eq!(net, None);
    }

    #[test]
    fn dest_to_ipnet_hostname_with_port_returns_none() {
        let net = ProxyDataContext::dest_to_ipnet("sip.provider.com:5060");
        assert_eq!(net, None);
    }

    #[test]
    fn dest_to_ipnet_empty_returns_none() {
        let net = ProxyDataContext::dest_to_ipnet("");
        assert_eq!(net, None);
    }

    #[test]
    fn dest_to_ipnet_ipv6() {
        let net = ProxyDataContext::dest_to_ipnet("[::1]:5060");
        assert_eq!(net, Some("::1/128".parse().unwrap()));
    }

    #[test]
    fn dest_to_ipnet_sip_ipv6() {
        let net = ProxyDataContext::dest_to_ipnet("sip:[::1]:5060");
        assert_eq!(net, Some("::1/128".parse().unwrap()));
    }

    // ── resolve_ivr_file in DB mode ──────────────────────────────────────────

    #[tokio::test]
    async fn resolve_ivr_file_db_mode_returns_db_uri() {
        // Setup DB with required tables
        let db = Database::connect("sqlite::memory:").await.unwrap();
        {
            use sea_orm::Schema;
            use sea_orm::{ConnectionTrait, sea_query::SqliteQueryBuilder};
            let schema = Schema::new(db.get_database_backend());
            // config_entries table is needed for config store
            let stmt = schema.create_table_from_entity(crate::models::config_entry::Entity);
            let sql = stmt.to_string(SqliteQueryBuilder);
            db.execute_unprepared(&sql).await.unwrap();
            db.execute_unprepared(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_config_entries_category_name \
                 ON config_entries (category, entry_name)",
            )
            .await
            .unwrap();
            // sip_trunks table is needed by ProxyDataContext::new -> reload_trunks
            let stmt = schema.create_table_from_entity(crate::models::sip_trunk::Entity);
            let sql = stmt.to_string(SqliteQueryBuilder);
            db.execute_unprepared(&sql).await.unwrap();
        }
        let store = GeneratedConfigStore::Database { db: db.clone(), cipher: None, value_markers: Vec::new() };

        // Write an IVR entry to the store
        store
            .write("ivr", "my-ivr.generated.toml", "content")
            .await
            .unwrap();

        // Create ProxyDataContext with generated_db = true
        let generated_dir = tempfile::tempdir().unwrap();
        let mut config = ProxyConfig::default();
        config.generated_db = true;
        config.acl_rules = None;
        config.generated_dir = generated_dir.path().to_string_lossy().to_string();

        let context = ProxyDataContext::new(Arc::new(config), Some(db), None)
            .await
            .unwrap();

        let uri = context.resolve_ivr_file("my-ivr").await;
        assert_eq!(uri, "db://ivr/my-ivr.generated.toml");
    }

    #[tokio::test]
    async fn resolve_ivr_file_db_mode_nonexistent_returns_name() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        {
            use sea_orm::Schema;
            use sea_orm::{ConnectionTrait, sea_query::SqliteQueryBuilder};
            let schema = Schema::new(db.get_database_backend());
            // config_entries and sip_trunks tables are needed for ProxyDataContext
            let stmt = schema.create_table_from_entity(crate::models::config_entry::Entity);
            let sql = stmt.to_string(SqliteQueryBuilder);
            db.execute_unprepared(&sql).await.unwrap();
            db.execute_unprepared(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_config_entries_category_name \
                 ON config_entries (category, entry_name)",
            )
            .await
            .unwrap();
            let stmt = schema.create_table_from_entity(crate::models::sip_trunk::Entity);
            let sql = stmt.to_string(SqliteQueryBuilder);
            db.execute_unprepared(&sql).await.unwrap();
        }

        let generated_dir = tempfile::tempdir().unwrap();
        let mut config = ProxyConfig::default();
        config.generated_db = true;
        config.acl_rules = None;
        config.generated_dir = generated_dir.path().to_string_lossy().to_string();

        let context = ProxyDataContext::new(Arc::new(config), Some(db), None)
            .await
            .unwrap();

        let uri = context.resolve_ivr_file("nonexistent-ivr").await;
        // When not found, resolve_ivr_file returns the ivr_name itself as fallback
        assert_eq!(uri, "nonexistent-ivr");
    }

    #[tokio::test]
    async fn resolve_ivr_file_db_mode_respects_non_generated_file() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        {
            use sea_orm::Schema;
            use sea_orm::{ConnectionTrait, sea_query::SqliteQueryBuilder};
            let schema = Schema::new(db.get_database_backend());
            // config_entries and sip_trunks tables are needed for ProxyDataContext
            let stmt = schema.create_table_from_entity(crate::models::config_entry::Entity);
            let sql = stmt.to_string(SqliteQueryBuilder);
            db.execute_unprepared(&sql).await.unwrap();
            db.execute_unprepared(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_config_entries_category_name \
                 ON config_entries (category, entry_name)",
            )
            .await
            .unwrap();
            let stmt = schema.create_table_from_entity(crate::models::sip_trunk::Entity);
            let sql = stmt.to_string(SqliteQueryBuilder);
            db.execute_unprepared(&sql).await.unwrap();
        }
        let store = GeneratedConfigStore::Database { db: db.clone(), cipher: None, value_markers: Vec::new() };

        // Write a non-generated (hand-written) file
        store
            .write("ivr", "my-ivr.toml", "handwritten content")
            .await
            .unwrap();

        let generated_dir = tempfile::tempdir().unwrap();
        let mut config = ProxyConfig::default();
        config.generated_db = true;
        config.acl_rules = None;
        config.generated_dir = generated_dir.path().to_string_lossy().to_string();

        let context = ProxyDataContext::new(Arc::new(config), Some(db), None)
            .await
            .unwrap();

        // Should prefer .toml when no .generated.toml exists
        let uri = context.resolve_ivr_file("my-ivr").await;
        assert_eq!(uri, "db://ivr/my-ivr.toml");
    }
}

#[cfg(test)]
mod credential_tests {
    use super::*;
    use rustpbx_crypto::FieldCipher;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, Database};
    use sea_orm_migration::{MigrationTrait, SchemaManager};

    /// Deterministic credential fake: `e1.cred.<value>`; decode strips it.
    struct FakeCredCipher;

    #[async_trait::async_trait]
    impl rustpbx_crypto::FieldCipher for FakeCredCipher {
    fn is_encoded(&self, value: &str) -> bool {
        value.starts_with("e1.cred.")
    }

        async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values
                .iter()
                .map(|v| {
                    if v.is_empty() {
                        String::new()
                    } else {
                        format!("e1.cred.{v}")
                    }
                })
                .collect())
        }

        async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values
                .iter()
                .map(|v| {
                    v.strip_prefix("e1.cred.")
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect())
        }
    }

    /// Contract-violating fake: encode produces envelopes, decode returns the
    /// envelope unchanged (service could not open it) — credential scope must
    /// fail closed.
    struct BrokenCredCipher;

    #[async_trait::async_trait]
    impl rustpbx_crypto::FieldCipher for BrokenCredCipher {
    fn is_encoded(&self, value: &str) -> bool {
        value.starts_with("e1.cred.")
    }

        async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values.iter().map(|v| format!("e1.cred.{v}")).collect())
        }

        async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values.iter().map(|v| v.to_string()).collect())
        }
    }

    async fn trunk_db() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.expect("connect");
        let manager = SchemaManager::new(&db);
        sip_trunk::Migration.up(&manager).await.expect("migrate");
        db
    }

    async fn insert_trunk(db: &DatabaseConnection, name: &str, user: &str, pass: &str) {
        sip_trunk::ActiveModel {
            name: Set(name.to_string()),
            auth_username: Set(Some(user.to_string())),
            auth_password: Set(Some(pass.to_string())),
            is_active: Set(true),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert trunk");
    }

    #[tokio::test]
    async fn trunk_credentials_encrypt_at_rest_and_decrypt_on_load() {
        let db = trunk_db().await;
        // Row A: credentials stored as envelopes (console write path).
        let encoded = FakeCredCipher
            .encode_many(&["reg-user", "reg-secret"])
            .await
            .unwrap();
        insert_trunk(&db, "cred-trunk", &encoded[0], &encoded[1]).await;
        // Row B: legacy plaintext (pre-cipher) — dual-read.
        insert_trunk(&db, "legacy-trunk", "legacy-user", "legacy-secret").await;

        // Raw row A stays enveloped at rest.
        let raw = sip_trunk::Entity::find().all(&db).await.unwrap();
        let a = raw.iter().find(|t| t.name == "cred-trunk").unwrap();
        assert_eq!(a.auth_password.as_deref(), Some("e1.cred.reg-secret"));

        let generated_dir = tempfile::tempdir().unwrap();
        let mut config = ProxyConfig::default();
        config.acl_rules = None;
        config.generated_dir = generated_dir.path().to_string_lossy().to_string();
        let context = ProxyDataContext::new(
            Arc::new(config),
            Some(db),
            Some(Arc::new(FakeCredCipher) as Arc<dyn rustpbx_crypto::FieldCipher>),
        )
        .await
        .unwrap();
        let trunks = context.trunks_snapshot();
        assert_eq!(
            trunks.get("cred-trunk").unwrap().password.as_deref(),
            Some("reg-secret")
        );
        assert_eq!(
            trunks.get("cred-trunk").unwrap().username.as_deref(),
            Some("reg-user")
        );
        assert_eq!(
            trunks.get("legacy-trunk").unwrap().password.as_deref(),
            Some("legacy-secret")
        );
    }

    #[tokio::test]
    async fn trunk_with_undecryptable_credentials_is_skipped_fail_closed() {
        let db = trunk_db().await;
        // Written through a (now-dead) cipher service: envelope that cannot
        // be opened any more.
        insert_trunk(&db, "dead-trunk", "dead-user", "e1.cred.garbage").await;
        // Legacy plaintext row must still load.
        insert_trunk(&db, "live-trunk", "plain-user", "plain-secret").await;

        let generated_dir = tempfile::tempdir().unwrap();
        let mut config = ProxyConfig::default();
        config.acl_rules = None;
        config.generated_dir = generated_dir.path().to_string_lossy().to_string();
        let context = ProxyDataContext::new(
            Arc::new(config),
            Some(db),
            Some(Arc::new(BrokenCredCipher) as Arc<dyn rustpbx_crypto::FieldCipher>),
        )
        .await
        .unwrap();
        let trunks = context.trunks_snapshot();
        // Fail-closed: the dead trunk is skipped entirely (registration with
        // a garbage credential would fail anyway), the plaintext trunk loads.
        assert!(!trunks.contains_key("dead-trunk"));
        assert!(trunks.contains_key("live-trunk"));
    }
    /// File mode: the generated `trunks.generated.toml` never carries a
    /// plaintext `auth_password` on disk (review BUG-4 — the direct file
    /// write used to bypass the store's encryption), and it loads back with
    /// decrypted credentials.
    #[tokio::test]
    async fn generated_trunks_file_is_encrypted_on_disk_and_loads_back() {
        let db = trunk_db().await;
        insert_trunk(&db, "file-trunk", "file-user", "file-secret").await;

        let generated_dir = tempfile::tempdir().unwrap();
        let mut config = ProxyConfig::default();
        config.acl_rules = None;
        config.generated_dir = generated_dir.path().to_string_lossy().to_string();
        let context = ProxyDataContext::new(
            Arc::new(config),
            Some(db),
            Some(Arc::new(FakeCredCipher) as Arc<dyn FieldCipher>),
        )
        .await
        .unwrap();

        let on_disk = std::fs::read_to_string(
            generated_dir.path().join("trunks/trunks.generated.toml"),
        )
        .unwrap();
        assert!(
            on_disk.contains("password = \"e1.cred.file-secret\""),
            "{on_disk}"
        );
        assert!(
            !on_disk.contains("password = \"file-secret\""),
            "plaintext credential on disk: {on_disk}"
        );

        // Loaded back through the same decrypting reader.
        let trunks = context.trunks_snapshot();
        let trunk = trunks.get("file-trunk").expect("file trunk loads");
        assert_eq!(trunk.username.as_deref(), Some("file-user"));
        assert_eq!(trunk.password.as_deref(), Some("file-secret"));
    }

    /// File mode without a cipher: the generated file stays plaintext and
    /// loads exactly as before (disabled posture).
    #[tokio::test]
    async fn generated_trunks_file_stays_plaintext_without_a_cipher() {
        let db = trunk_db().await;
        insert_trunk(&db, "plain-file-trunk", "file-user", "file-secret").await;

        let generated_dir = tempfile::tempdir().unwrap();
        let mut config = ProxyConfig::default();
        config.acl_rules = None;
        config.generated_dir = generated_dir.path().to_string_lossy().to_string();
        let context = ProxyDataContext::new(Arc::new(config), Some(db), None)
            .await
            .unwrap();

        let on_disk = std::fs::read_to_string(
            generated_dir.path().join("trunks/trunks.generated.toml"),
        )
        .unwrap();
        assert!(on_disk.contains("password = \"file-secret\""), "{on_disk}");
        let trunks = context.trunks_snapshot();
        assert_eq!(
            trunks.get("plain-file-trunk").unwrap().password.as_deref(),
            Some("file-secret")
        );
    }

}

#[cfg(test)]
mod match_filter_tests {
    use super::*;

    #[test]
    fn prefix_keys_map_to_the_typed_field_in_both_spellings() {
        for key in ["to_user_prefix", "to-user-prefix", "to.user_prefix"] {
            let mut conditions = MatchConditions::default();
            apply_match_filters(
                &mut conditions,
                HashMap::from([
                    (key.to_string(), " 1380 ".to_string()),
                    ("Vendor-Custom".to_string(), "v".to_string()),
                ]),
            );
            assert_eq!(conditions.to_user_prefix.as_deref(), Some("1380"), "{key}: trimmed like every value");
            assert!(conditions.to_user.is_none(), "{key}");
            assert_eq!(conditions.headers.len(), 1, "{key}: an unknown key stays a header condition");
        }
    }
}

