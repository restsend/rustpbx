use crate::{
    callrecord::{
        CallRecordManagerBuilder, CallRecordSender,
        recording_upload::{
            RecordingPolicySlot, RecordingRetryWorker, RecordingUploadHook, RecordingUploadManager,
            RecordingUploadRuntime,
        },
        sipflow_upload::{SipFlowConfigSlot, SipFlowUploadHook, SipFlowUploadRuntime},
    },
    config::{CallRecordStorageConfig, ClusterConfig, ClusterPeer, Config, UserBackendConfig},
    handler::middleware::clientaddr::ClientAddr,
    proxy::{
        acl::AclModule,
        auth::AuthModule,
        call::CallModule,
        presence::PresenceModule,
        registrar::RegistrarModule,
        server::{SipServer, SipServerBuilder},
    },
    tls_reloader::TlsReloaderRegistry,
};

use anyhow::Result;
use arc_swap::ArcSwap;
use axum::{
    Json, Router,
    extract::{State, WebSocketUpgrade},
    http::StatusCode,
    middleware,
    response::{Html, IntoResponse, Response},
    routing::get,
};
use axum_server::tls_rustls::RustlsConfig;
use chrono::{DateTime, Utc};
use sea_orm::DatabaseConnection;
use std::net::SocketAddr;
use std::sync::Arc;
use std::{
    path::Path,
    sync::atomic::{AtomicBool, AtomicU64},
};
use tokio::net::TcpListener;
use tokio::select;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tower_http::{
    compression::CompressionLayer,
    cors::{AllowOrigin, CorsLayer},
    services::ServeDir,
};
use tracing::{debug, info, warn};

use crate::proxy::active_call_registry::ActiveProxyCallRegistry;

pub struct CoreContext {
    pub config: Arc<Config>,
    pub db: DatabaseConnection,
    pub http_client: reqwest::Client,
    pub token: CancellationToken,
    pub callrecord_sender: Option<CallRecordSender>,
    pub callrecord_stats: Option<Arc<crate::callrecord::CallRecordStats>>,
    pub storage: crate::storage::Storage,
    /// Late-bound `[recording]` policy + upload storage, shared with the
    /// console for on-demand presigned download URLs. Resolves to no storage
    /// outside S3/HTTP modes.
    pub recording_upload: Option<Arc<RecordingUploadRuntime>>,
    /// Late-bound `[sipflow.upload]` config + storage, shared with the
    /// console for on-demand presigned download URLs. Resolves to no storage
    /// outside S3 mode (or when unconfigured).
    pub sipflow_upload: Option<Arc<SipFlowUploadRuntime>>,
    /// Field cipher handles (`[cipher.http]`, or builder-injected).
    pub cipher: rustpbx_crypto::CipherHandles,
    /// Display masking of sensitive CDR values on console read paths.
    /// `None` = masking disabled (values pass through as-is).
    pub masking: Option<Arc<rustpbx_crypto::masking::DefaultMasker>>,
    pub rwi_auth: Option<crate::rwi::RwiAuthRef>,
    pub rwi_gateway: Option<crate::rwi::RwiGatewayRef>,
    pub rwi_call_registry: Option<Arc<ActiveProxyCallRegistry>>,
}

pub struct AppStateInner {
    pub core: Arc<CoreContext>,
    pub sip_server: SipServer,
    pub http_client: reqwest::Client,
    pub skip_migrate: bool,
    pub total_calls: AtomicU64,
    pub total_failed_calls: AtomicU64,
    pub uptime: DateTime<Utc>,
    pub config_loaded_at: DateTime<Utc>,
    pub config_path: Option<String>,
    pub reload_requested: AtomicBool,
    pub addon_registry: Arc<crate::addons::registry::AddonRegistry>,
    /// Merged call-error registry (catalogs from all compiled-in subsystems).
    /// Powers call-record error rendering and the live error-codes manual page.
    pub call_errors: Arc<crate::call_errors::CallErrRegistry>,
    #[cfg(feature = "console")]
    pub console: Option<Arc<crate::console::ConsoleState>>,
    pub tls_reloader: Arc<RwLock<Option<Arc<TlsReloaderRegistry>>>>,
    /// Cluster config with RwLock for live updates (written on save, read by UI).
    pub cluster_config: std::sync::RwLock<Option<ClusterConfig>>,
    /// Shared outbound dial concurrency limiter (`[outbound] max_concurrent`).
    /// Every `/ami/v1/outbound/dial` holds a permit from originate until its
    /// SSE pipeline terminates. `None` when the outbound module is disabled.
    /// Created once at startup — changing `max_concurrent` requires a restart.
    pub outbound_limiter: Option<Arc<tokio::sync::Semaphore>>,
    /// Handle for the core scheduled report task, awaited during shutdown so
    /// the tick loop exits cleanly instead of being aborted with the runtime.
    pub reporting_rollup_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Shared live `[reporting].enabled` gate used by core and CC scheduled
    /// report jobs and the console Reports scheduler toggle.
    pub reporting_gate: Arc<crate::report::gate::ReportingGate>,
    /// Background `CallRecordManager::serve` task handle, awaited during
    /// shutdown before `addon_registry.shutdown_all()` so queued CDRs finish
    /// draining and overflow handlers flush before addons tear down.
    pub(crate) callrecord_handle: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl CoreContext {
    /// Config-scope cipher for config documents; `None` when encryption is
    /// off, so callers skip the decrypt step entirely.
    pub fn config_cipher(&self) -> Option<Arc<dyn rustpbx_crypto::FieldCipher>> {
        let cipher = self.cipher.config.clone();
        cipher.is_enabled().then_some(cipher)
    }

    /// `[cipher] value_markers`.
    pub fn value_markers(&self) -> Vec<String> {
        self.config
            .cipher
            .as_ref()
            .map(|cipher| cipher.value_markers.clone())
            .unwrap_or_default()
    }
}

pub type AppState = Arc<AppStateInner>;

pub struct AppStateBuilder {
    pub config: Option<Config>,
    pub callrecord_sender: Option<CallRecordSender>,
    pub cancel_token: Option<CancellationToken>,
    pub proxy_builder: Option<SipServerBuilder>,
    pub config_loaded_at: Option<DateTime<Utc>>,
    pub config_path: Option<String>,
    pub skip_sip_bind: bool,
    pub skip_migrate: bool,
    /// Embedder-provided cipher handles. When absent, the runtime builds the
    /// built-in HTTP handles from `[cipher.http]` (absent section → identity).
    /// Injected handles are never touched by config reloads.
    pub cipher: Option<rustpbx_crypto::CipherHandles>,
}

impl AppStateInner {
    /// Update the cluster config in-memory (used after save to enable backfill on refresh).
    pub fn update_cluster_config(&self, config: Option<ClusterConfig>) {
        *self.cluster_config.write().unwrap() = config;
    }

    /// Resolve the currently configured cluster peers.
    ///
    /// Prefers the in-memory [`Self::cluster_config`] override (hot-updated by
    /// the settings UI) and falls back to the static `[cluster]` config.
    pub fn cluster_peers(&self) -> Vec<ClusterPeer> {
        let in_memory = self
            .cluster_config
            .read()
            .ok()
            .and_then(|guard| guard.clone());
        in_memory
            .or_else(|| self.config().cluster.clone())
            .map(|c| c.peers)
            .unwrap_or_default()
    }

    /// Whether this node is part of a cluster (at least one peer configured).
    pub fn is_cluster(&self) -> bool {
        !self.cluster_peers().is_empty()
    }

    /// Get an addon state by type from the console state.
    /// Returns None if the console is not configured or the state is not registered.
    #[cfg(feature = "console")]
    pub fn get_addon_state<T: crate::console::AddonState>(&self) -> Option<T> {
        self.console.as_ref().and_then(|c| c.get_addon_state::<T>())
    }

    /// Insert an addon state into the console state.
    /// Does nothing if the console is not configured.
    #[cfg(feature = "console")]
    pub fn insert_addon_state<T: crate::console::AddonState>(&self, state: T) {
        if let Some(ref console) = self.console {
            console.insert_addon_state(state);
        }
    }

    pub fn config(&self) -> &Arc<Config> {
        &self.core.config
    }

    pub fn http_client(&self) -> &reqwest::Client {
        &self.http_client
    }

    pub fn db(&self) -> &DatabaseConnection {
        &self.core.db
    }


    pub fn token(&self) -> &CancellationToken {
        &self.core.token
    }

    pub fn sip_server(&self) -> &SipServer {
        &self.sip_server
    }

    pub fn skip_migrate(&self) -> bool {
        self.skip_migrate
    }

    pub fn get_dump_events_file(&self, session_id: &str) -> String {
        let sanitized_id = crate::utils::sanitize_id(session_id);
        let recorder_root = self.config().recorder_path();
        let root = Path::new(&recorder_root);
        if !root.exists() {
            match std::fs::create_dir_all(root) {
                Ok(_) => {
                    info!("created dump events root: {}", root.to_string_lossy());
                }
                Err(e) => {
                    warn!(
                        "Failed to create dump events root: {} {}",
                        e,
                        root.to_string_lossy()
                    );
                }
            }
        }
        root.join(format!("{}.events.jsonl", sanitized_id))
            .to_string_lossy()
            .to_string()
    }

    pub fn get_recorder_file(&self, session_id: &str) -> String {
        let sanitized_id = crate::utils::sanitize_id(session_id);
        let recorder_root = self.config().recorder_path();
        let root = Path::new(&recorder_root);
        if !root.exists() {
            match std::fs::create_dir_all(root) {
                Ok(_) => {
                    info!("created recorder root: {}", root.to_string_lossy());
                }
                Err(e) => {
                    warn!(
                        "Failed to create recorder root: {} {}",
                        e,
                        root.to_string_lossy()
                    );
                }
            }
        }
        let mut recorder_file = root.join(sanitized_id);
        recorder_file.set_extension("wav");
        recorder_file.to_string_lossy().to_string()
    }
}

impl Default for AppStateBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl AppStateBuilder {
    pub fn new() -> Self {
        Self {
            config: None,
            callrecord_sender: None,
            cancel_token: None,
            proxy_builder: None,
            config_loaded_at: None,
            config_path: None,
            skip_sip_bind: false,
            skip_migrate: false,
            cipher: None,
        }
    }

    /// Inject custom [`rustpbx_crypto::FieldCipher`] implementations. The
    /// runtime reload flow never replaces injected handles; the embedder
    /// drives them via [`AppStateInner::update_cipher`].
    pub fn with_cipher(mut self, cipher: rustpbx_crypto::CipherHandles) -> Self {
        self.cipher = Some(cipher);
        self
    }

    pub fn with_skip_sip_bind(mut self) -> Self {
        self.skip_sip_bind = true;
        self
    }

    pub fn with_skip_migrate(mut self) -> Self {
        self.skip_migrate = true;
        self
    }

    pub fn with_config(mut self, mut config: Config) -> Self {
        config.ensure_recording_defaults();
        self.config = Some(config);
        if self.config_loaded_at.is_none() {
            self.config_loaded_at = Some(Utc::now());
        }
        self
    }

    pub fn with_callrecord_sender(mut self, sender: CallRecordSender) -> Self {
        self.callrecord_sender = Some(sender);
        self
    }

    pub fn with_proxy_builder(mut self, builder: SipServerBuilder) -> Self {
        self.proxy_builder = Some(builder);
        self
    }

    pub fn with_cancel_token(mut self, token: CancellationToken) -> Self {
        self.cancel_token = Some(token);
        self
    }

    pub fn with_config_metadata(mut self, path: Option<String>, loaded_at: DateTime<Utc>) -> Self {
        self.config_path = path;
        self.config_loaded_at = Some(loaded_at);
        self
    }

    pub async fn build(self) -> Result<AppState> {
        let config: Arc<Config> = Arc::new(self.config.unwrap_or_default());
        // Cipher resolution: embedder injection wins; otherwise the built-in
        // HTTP backend from `[cipher.http]`; absent section → identity.
        let mut cipher = match self.cipher {
            Some(handles) => handles,
            None => rustpbx_crypto::build_from_config(
                config.cipher.as_ref().and_then(|c| c.http.as_ref()),
            )?,
        };
        // `[cipher] on_encode_error` governs the CDR scope only (CDR rows,
        // CDR files, cc_calls): credential and config writes fail closed.
        // Wrap unconditionally when the CDR cipher is enabled (including the
        // default `Plaintext` policy) so a cipher outage follows the policy
        // instead of surfacing a raw encode error.
        let on_encode_error = config
            .cipher
            .as_ref()
            .map(|c| c.on_encode_error)
            .unwrap_or_else(|| cipher.cdr.on_encode_error());
        if cipher.cdr.is_enabled() {
            cipher.cdr = Arc::new(rustpbx_crypto::WritePolicyCipher::new(
                cipher.cdr.clone(),
                on_encode_error,
            ));
        }
        let masking = config
            .cipher
            .as_ref()
            .and_then(|c| c.masking.as_ref())
            .filter(|m| m.enabled)
            .map(|_| Arc::new(rustpbx_crypto::masking::DefaultMasker));
        let http_client = crate::http_util::build_keepalive_client(None, None)?;
        let storage_config = config.storage.clone().unwrap_or_default();
        let storage = crate::storage::Storage::new(&storage_config)?;

        let token = self.cancel_token.unwrap_or_default();
        let config_loaded_at = self.config_loaded_at.unwrap_or_else(Utc::now);
        let config_path = self.config_path.clone();
        let pool_cfg = Some(&config.database_pool);
        let db_conn = if self.skip_migrate {
            crate::models::connect_db(&config.database_url, pool_cfg).await?
        } else {
            crate::models::create_db(&config.database_url, pool_cfg).await?
        };

        let addon_registry = Arc::new(crate::addons::registry::AddonRegistry::new());

        // Run addon migrations if not skipped
        if !self.skip_migrate
            && let Err(e) = addon_registry.run_migrations(&db_conn).await
        {
            tracing::error!("Failed to run addon migrations: {}", e);
        }

        // Pre-build the SipFlow backend so it can be shared between the SipServer
        // (for recording RTP packets) and the SipFlowUploadHook (for post-call upload).
        // Building it here ensures only one backend instance is ever created for a given
        // spool directory, avoiding concurrent SQLite writes.
        let sipflow_backend_arc: Option<Arc<dyn crate::sipflow::SipFlowBackend>> =
            if let Some(cfg) = config.sipflow.as_ref() {
                crate::sipflow::backend::create_backend(cfg, token.clone())
                    .await
                    .map_err(|e| warn!("Failed to create sipflow backend: {e}"))
                    .ok()
            } else {
                None
            };

        // The upload hook is wired in when [sipflow.upload] is configured
        // for either Local or Remote backend. The config lives in a shared
        // slot so hot-reloads (console save → reload_sipflow) propagate to
        // the hooks, the server and the console without a restart.
        let sipflow_config_slot: SipFlowConfigSlot =
            Arc::new(ArcSwap::new(Arc::new(config.sipflow.clone())));
        let sipflow_upload_runtime = Arc::new(SipFlowUploadRuntime::new(sipflow_config_slot.clone()));
        let sipflow_upload_config: Option<crate::config::SipFlowUploadConfig> =
            sipflow_upload_runtime.config();
        let recording_policy_slot: RecordingPolicySlot =
            Arc::new(ArcSwap::new(Arc::new(config.recording.clone())));
        let recording_upload_runtime =
            Arc::new(RecordingUploadRuntime::new(recording_policy_slot.clone()));
        let recording_upload_policy = config
            .recording
            .as_ref()
            .filter(|policy| policy.uploads_recording())
            .cloned();

        // Create RWI gateway early so it can be shared with call record hooks
        // (e.g. RecordingUploadHook emits RecordingMetadataAvailable after upload).
        let rwi_gateway: Option<crate::rwi::RwiGatewayRef> =
            if config.rwi.is_some() || config.rwi_webhook.is_some() {
                Some(std::sync::Arc::new(parking_lot::RwLock::new(
                    crate::rwi::RwiGateway::new(),
                )))
            } else {
                None
            };

        let mut callrecord_stats = None;
        let mut callrecord_overflow = None;
        let mut callrecord_manager = None;
        // (archive dir, scan interval secs, per-scan batch) for the fallback
        // replay worker; filled only when the core-local overflow archive is
        // in play (no addon override).
        let mut fallback_replay: Option<(String, u64, usize)> = None;
        let mut recording_upload_manager: Option<RecordingUploadManager> = None;
        let mut recording_retry_policy: Option<crate::config::RecordingPolicy> = None;
        // Late-bound handle to the SipFlow wrapper, shared with the call-record
        // upload hooks. Filled in as soon as the SIP server (owning SipFlow)
        // has been built below.
        let sipflow_slot: crate::callrecord::sipflow::SipFlowSlot =
            Arc::new(std::sync::OnceLock::new());
        let callrecord_sender = if let Some(sender) = self.callrecord_sender {
            Some(sender)
        } else {
            // Always build a CallRecordManager. When [callrecord] is not
            // configured, records default to the `rustpbx_call_records` DB
            // table. When [callrecord] type is s3/http/local, records go
            // exclusively to that storage — no DB writes.
            let mut builder = CallRecordManagerBuilder::new()
                .with_cancel_token(token.child_token())
                .with_main_db(db_conn.clone())
                .with_pool_config(config.database_pool.clone())
                .with_cipher(cipher.cdr.clone());

            match config.callrecord.as_ref() {
                Some(cr) => {
                    let ty = match &cr.storage {
                        CallRecordStorageConfig::Database { .. } => "database",
                        CallRecordStorageConfig::S3 { .. } => "s3",
                        CallRecordStorageConfig::Http { .. } => "http",
                        CallRecordStorageConfig::Local { .. } => "local",
                    };
                    tracing::info!(storage_type = ty, "callrecord config detected");
                    builder = builder.with_config(cr.clone());
                }
                None => {
                    tracing::info!("no [callrecord] section, defaulting to database");
                }
            }

            // Attach SipFlow upload hooks (run after the saver has persisted
            // the record). They must run *before* RecordingUploadHook so the
            // uploaded URL is stashed on the record for the recording hook to
            // emit in a single RecordingMetadataAvailable event.
            // The hooks receive a late-bound handle to the SipFlow wrapper:
            // the server (which owns SipFlow) is built after this point, and
            // the handle is filled in as soon as it exists.
            if sipflow_upload_config.is_some() {
                match config.sipflow.as_ref() {
                    // Remote + delegate_upload: POST upload params to the bin
                    // instead of downloading WAV and re-uploading locally.
                    Some(crate::config::SipFlowConfig::Remote {
                        nodes,
                        delegate_upload: true,
                        ..
                    }) => {
                        builder = builder.with_hook(Box::new(
                            crate::callrecord::sipflow_remote_upload::SipFlowRemoteUploadHook::new(
                                nodes.clone(),
                                sipflow_upload_runtime.clone(),
                                Some(db_conn.clone()),
                                sipflow_slot.clone(),
                            )?,
                        ));
                    }
                    // Local or Remote without delegate: use the existing in-process
                    // hook that calls generate_wav_file / query_flow on the backend.
                    _ => {
                        if let Some(backend) = sipflow_backend_arc.as_ref() {
                            builder = builder.with_hook(Box::new(SipFlowUploadHook::new(
                                backend.clone(),
                                sipflow_slot.clone(),
                                sipflow_upload_runtime.clone(),
                                Some(db_conn.clone()),
                            )?));
                        }
                    }
                }
            }

            if recording_upload_policy.is_some() {
                let (mut hook, upload_manager, _) = RecordingUploadHook::with_runtime_and_db(
                    recording_upload_runtime.clone(),
                    Some(db_conn.clone()),
                    cipher.cdr.clone(),
                )?;
                recording_upload_manager = upload_manager;
                recording_retry_policy = recording_upload_policy.clone();
                if let Some(ref gw) = rwi_gateway {
                    hook = hook.with_rwi_gateway(gw.clone());
                }
                builder = builder.with_hook(Box::new(hook));
            }

            for hook in addon_registry.get_call_record_hooks(&config, &db_conn) {
                builder = builder.with_hook(hook);
            }
            // An addon override relocates the archive; the core replay
            // worker only scans the core-local fallback directory.
            let addon_overflow = addon_registry.get_call_record_overflow_handler(&config);
            if let Some(handler) = addon_overflow.as_ref() {
                builder = builder.with_overflow_handler(handler.clone());
            }
            if addon_overflow.is_none() {
                let cdr_config = config.callrecord.clone().unwrap_or_default();
                fallback_replay = cdr_config
                    .resolved_fallback_dir()
                    .map(|dir| (dir.to_string(), cdr_config.fallback_replay_interval_secs, cdr_config.fallback_replay_batch));
            }

            let manager = builder.build().await?;
            let sender = manager.sender.clone();
            callrecord_overflow = manager.overflow.clone();
            callrecord_stats = Some(manager.stats.clone());
            callrecord_manager = Some(manager);
            Some(sender)
        };

        #[cfg(feature = "console")]
        let console_state = match config.console.clone() {
            Some(console_config) => Some(
                crate::console::ConsoleState::initialize(
                    db_conn.clone(),
                    console_config,
                    config.callrecord.clone(),
                )
                .await?,
            ),
            None => None,
        };

        let mut core = Arc::new(CoreContext {
            config: config.clone(),
            db: db_conn.clone(),
            http_client: http_client.clone(),
            token: token.clone(),
            callrecord_sender: callrecord_sender.clone(),
            callrecord_stats: callrecord_stats.clone(),
            storage: storage.clone(),
            recording_upload: Some(recording_upload_runtime.clone()),
            sipflow_upload: Some(sipflow_upload_runtime.clone()),
            rwi_auth: crate::rwi::create_rwi_auth(&config),
            rwi_gateway: rwi_gateway.clone(),
            rwi_call_registry: None,
            cipher: cipher.clone(),
            masking: masking.clone(),
        });

        let sip_server = match self.proxy_builder {
            Some(builder) => builder
                .with_http_client(http_client.clone())
                .with_sipflow_config_slot(sipflow_config_slot.clone())
                .with_recording_policy_slot(recording_policy_slot.clone())
                .with_credential_cipher(cipher.credential.clone())
                .build()
                .await,
            None => {
                let mut proxy_config = config.proxy.clone();
                for backend in proxy_config.user_backends.iter_mut() {
                    if let UserBackendConfig::Extension { database_url, .. } = backend
                        && database_url.is_none()
                    {
                        *database_url = Some(config.database_url.clone());
                    }
                }
                if proxy_config.recording.is_none() {
                    proxy_config.recording = config.recording.clone();
                }

                proxy_config.ensure_recording_defaults();
                let proxy_config = Arc::new(proxy_config);
                let call_record_hooks = addon_registry.get_call_record_hooks(&config, &db_conn);

                // Derive cluster peer SocketAddrs from Config.cluster peers
                let cluster_peers: Vec<SocketAddr> = config
                    .cluster
                    .as_ref()
                    .map(|c| c.peers.as_slice())
                    .unwrap_or(&[])
                    .iter()
                    .filter_map(|p| format!("{}:{}", p.addr, p.sip_port).parse().ok())
                    .collect();

                #[allow(unused_mut)]
                let mut builder = SipServerBuilder::new(proxy_config.clone())
                    .with_cluster_config(config.cluster.clone())
                    .with_cluster_peers(cluster_peers)
                    .with_cancel_token(core.token.child_token())
                    .with_callrecord_sender(core.callrecord_sender.clone())
                    .with_callrecord_overflow(callrecord_overflow.clone())
                    .with_rtp_config(config.rtp_config())
                    .with_sip_contact_config(config.sip_contact_config())
                    .with_network_profiles(
                        config.effective_network_profiles(),
                        config.default_network_profile_id(),
                    )
                    .with_database_connection(core.db.clone())
                    .with_http_client(core.http_client.clone())
                    .with_call_record_hooks(call_record_hooks)
                    .with_storage(core.storage.clone())
                    .with_sipflow_config(config.sipflow.clone())
                    .with_sipflow_config_slot(sipflow_config_slot.clone())
                    .with_recording_policy_slot(recording_policy_slot.clone())
                    .with_sipflow_backend(sipflow_backend_arc.clone())
                    .with_no_bind(self.skip_sip_bind)
                    .with_skip_migrate(self.skip_migrate)
                    .with_addon_registry(Some(addon_registry.clone()))
                    .register_module("acl", AclModule::create)
                    .register_module("auth", AuthModule::create)
                    .register_module("presence", PresenceModule::create)
                    .register_module("registrar", RegistrarModule::create)
                    .register_module("call", CallModule::create)
                    .with_session_hook(Arc::new(
                        crate::proxy::proxy_call::ivr_exec_hook::IvrExecHook,
                    ));

                // Pass RWI gateway to the SIP server so call lifecycle events can be emitted.
                if let Some(ref gw) = core.rwi_gateway {
                    // Also register it process-wide so non-session code paths
                    // (DB failure reporting, background persistence) can emit
                    // RWI events without a gateway handle.
                    crate::rwi::set_global_gateway(gw.clone());
                    builder = builder.with_rwi_gateway(gw.clone());
                }

                // Apply addon proxy server hooks (including CC addon's AgentRegistry registration)
                builder = addon_registry.apply_proxy_server_hooks(builder, core.clone()).await;

                // Register emergency routing inspector (core feature)
                if let Some(ref emg) = config.proxy.emergency {
                    builder = builder.with_dialplan_inspector_entry(
                        crate::proxy::routing::inspector_stack::OrderedDialplanInspector::new(
                            "core.emergency",
                            crate::proxy::routing::stack::RoutingPhase::PreRoute,
                            crate::proxy::routing::stack::default_priority_for_id("core.emergency"),
                            crate::proxy::routing::stack::EvalMode::PreRoute,
                            Box::new(crate::proxy::emergency::EmergencyInspector::new(Some(
                                emg.clone(),
                            ))),
                        ),
                    );
                }
                builder = builder.with_dialplan_inspector_entry(
                    crate::proxy::routing::inspector_stack::OrderedDialplanInspector::new(
                        "core.number_pool",
                        crate::proxy::routing::stack::RoutingPhase::PreRoute,
                        crate::proxy::routing::stack::default_priority_for_id("core.number_pool"),
                        crate::proxy::routing::stack::EvalMode::PreRoute,
                        Box::new(crate::proxy::number_pool::NumberPoolInspector::default()),
                    ),
                );

                builder = builder.finalize_dialplan_inspectors(&config);
                builder = builder
                    .with_credential_cipher(cipher.credential.clone());

                builder.build().await
            }
        }?;

        // Late-bind the SipFlow wrapper into the call-record upload hooks:
        // the server owns the SipFlow instance, and from this point on any
        // hook flush drains the writer batch + backend pipeline.
        if let Some(sipflow) = sip_server.inner.sip_flow.as_ref() {
            let _ = sipflow_slot.set(sipflow.clone());
        }

        // Note: CC addon state is created and managed by the addon itself during initialize()
        // The proxy_server_hook registers the AgentRegistry adapter with the SIP server

        // Stamp this node's cluster-internal IP onto every RWI event as `node_ip`
        // when cluster is enabled. `cluster_self_addr` is resolved at startup from
        // `[cluster].peers` by matching a peer `addr:sip_port` against local endpoint
        // listeners; it is `None` in single-node mode (or when no peer matches, e.g.
        // NAT), so no injection happens then.
        if let Some(ref gw) = core.rwi_gateway {
            let node_ip = sip_server
                .inner
                .cluster_self_addr
                .as_ref()
                .map(|addr| addr.addr.host.to_string());
            gw.write().set_node_ip(node_ip);
        }

        // Update rwi_call_registry with the active call registry from sip_server
        if config.rwi.is_some() {
            let registry = sip_server.inner.active_call_registry.clone();
            core = Arc::new(CoreContext {
                config: core.config.clone(),
                db: core.db.clone(),
                http_client: core.http_client.clone(),
                token: core.token.clone(),
                callrecord_sender: core.callrecord_sender.clone(),
                callrecord_stats: core.callrecord_stats.clone(),
                storage: core.storage.clone(),
                recording_upload: core.recording_upload.clone(),
                sipflow_upload: core.sipflow_upload.clone(),
                rwi_auth: core.rwi_auth.clone(),
                rwi_gateway: core.rwi_gateway.clone(),
                rwi_call_registry: Some(registry),
                cipher: core.cipher.clone(),
                masking: core.masking.clone(),
            });
        }

        let reporting_gate = Arc::new(crate::report::gate::ReportingGate::new(
            config.reporting.enabled,
            config_path.clone(),
        ));
        let app_state = Arc::new(AppStateInner {
            core: core.clone(),
            sip_server,
            http_client,
            skip_migrate: self.skip_migrate,
            total_calls: AtomicU64::new(0),
            total_failed_calls: AtomicU64::new(0),
            uptime: chrono::Utc::now(),
            config_loaded_at,
            config_path: config_path.clone(),
            reload_requested: AtomicBool::new(false),
            addon_registry: addon_registry.clone(),
            call_errors: {
                let mut reg = crate::call_errors::build_core_registry();
                addon_registry.merge_error_catalogs_into(&mut reg);
                crate::call_errors::install_registry(reg.clone());
                std::sync::Arc::new(reg)
            },
            #[cfg(feature = "console")]
            console: console_state,
            tls_reloader: Arc::new(RwLock::new(Some(Arc::new(TlsReloaderRegistry::new())))),
            cluster_config: std::sync::RwLock::new(config.cluster.clone()),
            outbound_limiter: config
                .outbound
                .as_ref()
                .filter(|c| c.enabled)
                .map(|c| Arc::new(tokio::sync::Semaphore::new(c.max_concurrent.max(1)))),
            reporting_rollup_task: std::sync::Mutex::new(None),
            reporting_gate,
            callrecord_handle: tokio::sync::Mutex::new(None),
        });

        // Register SIP TLS reloader if TLS is enabled
        if let Some(tls_listener) = app_state.sip_server().get_tls_listener() {
            let reloader = Arc::new(crate::tls_reloader::RsipstackTlsReloader::new(tls_listener));
            if let Some(registry_guard) = app_state.tls_reloader.read().await.as_ref() {
                registry_guard.register_sip_tls(reloader).await;
            }
        }

        if let Some(mut manager) = recording_upload_manager {
            crate::utils::spawn(async move {
                manager.serve().await;
            });
        }

        if recording_retry_policy.is_some() {
            let worker = RecordingRetryWorker::with_runtime(recording_upload_runtime.clone())
                .with_cipher(Some(cipher.cdr.clone()))
                .with_db(db_conn.clone());
            // A retried upload re-emits its segment's ready notification
            // through the same gateway the initial attempt used.
            let worker = match core.rwi_gateway.clone() {
                Some(gateway) => worker.with_rwi_gateway(gateway),
                None => worker,
            };
            crate::utils::spawn(async move {
                worker.serve().await;
            });
        }

        if let Some(mut manager) = callrecord_manager {
            let handle = crate::utils::spawn(async move {
                manager.serve().await;
            });
            *app_state.callrecord_handle.lock().await = Some(handle);
        }

        if let Some((dir, interval_secs, batch)) = fallback_replay
            && interval_secs > 0
        {
            let worker = crate::callrecord::fallback_replay::FallbackReplayWorker::new(
                std::path::PathBuf::from(dir),
                db_conn.clone(),
                cipher.cdr.clone(),
                std::time::Duration::from_secs(interval_secs),
                batch,
            );
            crate::utils::spawn(async move {
                worker.serve().await;
            });
        }

        // Start RWI webhook handler if configured.
        if let Some(webhook_config) = config.rwi_webhook.clone()
            && let Some(gateway_ref) = core.rwi_gateway.clone()
        {
            let webhook_tx = crate::rwi::webhook::start_rwi_webhook_handler(
                webhook_config,
                config.proxy.rwi_webhook_channel_size,
            );
            let mut gw = gateway_ref.write();
            gw.set_webhook_tx(webhook_tx);
            drop(gw);
            app_state
                .sip_server()
                .inner
                .rwi_webhook_config
                .store(std::sync::Arc::new(config.rwi_webhook.clone()));
        }

        // Initialize addons
        if let Err(e) = addon_registry.initialize_all(app_state.clone()).await {
            tracing::error!("Failed to initialize addons: {}", e);
        }

        // ── Local stats log (optional; Prometheus-independent summary) ─────
        if let Some(path) = config.stats_log.as_deref().filter(|p| !p.trim().is_empty()) {
            let interval = std::time::Duration::from_secs(config.stats_interval.max(1));
            let cancel = core.token.child_token();
            match crate::stats_log::StatsLogger::try_new(path, app_state.clone(), cancel, interval)
            {
                Ok(logger) => {
                    logger.spawn();
                    tracing::info!(
                        path,
                        interval_secs = interval.as_secs(),
                        "local stats log enabled"
                    );
                }
                Err(e) => {
                    tracing::warn!(path, error = %e, "local stats log disabled: cannot open file")
                }
            }
        }

        // ── Prometheus process/media sampler ─────────────────────────────
        // Feeds rustpbx_process_* (CPU / RSS / fds / connections / uptime),
        // rustpbx_rtp_* and the active-bridge gauge. The /proc readers are
        // Linux-only and no-op elsewhere; without a recorder installed the
        // metrics facade calls are no-ops, so this is safe to always spawn.
        crate::metrics_sampler::spawn(core.token.child_token());

        // ── Daily CDR rollup (rustpbx_cdr_daily) ─────────────────────────
        // Recomputes today + yesterday aggregates every 5 minutes so the
        // dashboard / reports drill down without scanning raw CDRs. The
        // `[reporting].enabled` gate is hot-reloaded from config.toml on each
        // 30s poll; shutdown cancels an in-flight refresh and the dedicated
        // lock connection releases any session lock as the transaction drops.
        {
            tracing::info!(
                instance_id = %crate::utils::instance_id(),
                reporting_enabled = config.reporting.enabled,
                "scheduled reporting configuration"
            );
            let reporting_gate = app_state.reporting_gate.clone();
            let rollup_db = crate::report::lock::ReportConnection::new(app_state.db());
            let rollup_cancel = core.token.child_token();
            let handle = crate::utils::spawn(async move {
                crate::report::scheduler::run_periodic_report_job(
                    "cdr_daily_rollup",
                    reporting_gate,
                    rollup_cancel,
                    std::time::Duration::from_secs(30),
                    std::time::Duration::from_secs(300),
                    || {
                        let db = rollup_db.clone();
                        async move { crate::report::rollup::rollup_recent_days_on(&db).await }
                    },
                )
                .await;
                rollup_db.close().await;
            });
            if let Ok(mut slot) = app_state.reporting_rollup_task.lock() {
                *slot = Some(handle);
            }
        }

        // ── Runtime snapshots (locator / capacity watermarks) ────────────
        // 120s samples into rustpbx_runtime_snapshots power the locator and
        // capacity trend charts (the smallest chart bucket is an hour and
        // queries aggregate with AVG per bucket); rows older than 30 days
        // are pruned.
        {
            use crate::models::runtime_snapshot;
            let snap_app = app_state.clone();
            let snap_db = app_state.db().clone();
            let snap_cancel = core.token.child_token();
            crate::utils::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(120));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let mut last_prune = Option::<std::time::Instant>::None;
                loop {
                    tokio::select! {
                        _ = snap_cancel.cancelled() => break,
                        _ = tick.tick() => {}
                    }
                    // Prune once an hour (best-effort).
                    if last_prune
                        .map(|t| t.elapsed().as_secs() >= 3600)
                        .unwrap_or(true)
                    {
                        last_prune = Some(std::time::Instant::now());
                        let cutoff = chrono::Utc::now() - chrono::Duration::days(30);
                        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
                        let _ = runtime_snapshot::Entity::delete_many()
                            .filter(runtime_snapshot::Column::CreatedAt.lt(cutoff))
                            .exec(&snap_db)
                            .await;
                        // Client-report log bodies share the 30-day retention
                        // (day directories, see client_report.rs).
                        if let Some(console) = snap_app.console.as_ref() {
                            crate::console::handlers::client_report::prune_telemetry_files(
                                console,
                                30,
                            );
                        }
                    }
                    let server = snap_app.sip_server().inner.clone();
                    let now = chrono::Utc::now();
                    let instance = Some(std::env::var("RUSTPBX_INSTANCE_ID").unwrap_or_default())
                        .filter(|s| !s.is_empty());
                    // Locator population.
                    if let Ok(stats) = server.locator.online_stats().await {
                        let model = runtime_snapshot::ActiveModel {
                            id: sea_orm::NotSet,
                            kind: sea_orm::Set("locator".to_string()),
                            created_at: sea_orm::Set(now),
                            num1: sea_orm::Set(stats.online_locations as i64),
                            num2: sea_orm::Set(stats.online_users as i64),
                            num3: sea_orm::Set(stats.webrtc_locations as i64),
                            num4: sea_orm::Set(0.0),
                            data: sea_orm::Set(Some(
                                serde_json::to_value(&stats.by_transport).unwrap_or_default(),
                            )),
                            instance_id: sea_orm::Set(instance.clone()),
                        };
                        if let Err(e) = runtime_snapshot::append_row(&snap_db, model).await {
                            tracing::debug!(error = %e, "locator snapshot insert failed");
                        }
                    }
                    // Concurrency watermark.
                    let model = runtime_snapshot::ActiveModel {
                        id: sea_orm::NotSet,
                        kind: sea_orm::Set("system_capacity".to_string()),
                        created_at: sea_orm::Set(now),
                        num1: sea_orm::Set(server.active_call_registry.count() as i64),
                        num2: sea_orm::Set(
                            server.proxy_config.load().max_concurrency.unwrap_or(0) as i64
                        ),
                        num3: sea_orm::Set(0),
                        num4: sea_orm::Set(0.0),
                        data: sea_orm::Set(None),
                        instance_id: sea_orm::Set(instance),
                    };
                    if let Err(e) = runtime_snapshot::append_row(&snap_db, model).await {
                        tracing::debug!(error = %e, "capacity snapshot insert failed");
                    }
                }
            });
        }

        // ── Wire cluster AMI sync ────────────────────────────────────────
        // Build the peer list for AMI-based cluster sync, excluding self.
        //
        // Self-exclusion: match by (local_IP, ami_port). A single machine may
        // run multiple instances (different ports), so both IP and port must
        // match to identify "self".
        if let Some(ref cluster_cfg) = config.cluster
            && !cluster_cfg.peers.is_empty()
        {
            use crate::proxy::cluster_sync::{AmiPeer, ClusterSync};

            let local_ips = get_local_ips();

            // Determine the local AMI port from the configured HTTP address.
            let local_ami_port = config
                .http_addr
                .split(':')
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok());

            let ami_peers: Vec<AmiPeer> = cluster_cfg
                .peers
                .iter()
                .filter(|p| {
                    // Exclude self: match IP AND ami_port both equal to local.
                    let ip_match = local_ips.contains(&p.addr);
                    let port_match = local_ami_port.map_or(false, |lp| lp == p.ami_port);
                    if ip_match && port_match {
                        debug!(
                            "cluster sync: excluding self peer {}:{}",
                            p.addr, p.ami_port
                        );
                        return false;
                    }
                    true
                })
                .map(|p| AmiPeer {
                    addr: p.addr.clone(),
                    ami_port: p.ami_port,
                    ami_path: config
                        .proxy
                        .ami_path
                        .clone()
                        .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string()),
                    sip_addr: p.addr.clone(),
                })
                .collect();
            if !ami_peers.is_empty() {
                let peer_count = ami_peers.len();
                let sync = ClusterSync::new(app_state.http_client.clone(), ami_peers);
                // `[cluster].relay_locator_presence_events` (default false)
                // gates only the locator/presence fan-out; AGENT_STATUS and
                // USER_DATA relays stay on, and peers converge CC agent
                // state via AGENT_STATUS plus the shared locator table.
                let relay_locator_presence = config
                    .cluster
                    .as_ref()
                    .map(|c| c.relay_locator_presence_events)
                    .unwrap_or(false);
                app_state
                    .sip_server()
                    .inner
                    .presence_manager
                    .set_cluster_sync(sync.clone());
                app_state
                    .sip_server()
                    .inner
                    .presence_manager
                    .set_relay_presence_events(relay_locator_presence);
                if let Some(ref hub) = app_state.sip_server().inner.cluster_event_hub {
                    hub.set_cluster_sync(sync);
                    hub.set_relay_locator_presence_events(relay_locator_presence);
                    // Replicate session user data across nodes so a call that
                    // migrates still enriches its events with the business
                    // context set on the original node.
                    if let Some(ref gateway) = app_state.sip_server().inner.rwi_gateway {
                        let hub = hub.clone();
                        gateway.write().set_user_data_sync(Some(std::sync::Arc::new(
                            move |session_id: &crate::rwi::SessionId,
                                  data: Option<serde_json::Value>| {
                                // Replication is best-effort: `call_finished`
                                // cleanup can run from a `Drop` on any thread,
                                // where spawning would panic.
                                if tokio::runtime::Handle::try_current().is_ok() {
                                    hub.send_user_data_to_peers(session_id, data);
                                }
                            },
                        )));
                    }
                }
                info!(peer_count = %peer_count, "Cluster AMI sync initialized");
            }
        }

        // Commerce: verify licenses for all commercial addons at startup and
        // populate the in-memory cache so the UI can show status without restart.
        #[cfg(feature = "commerce")]
        {
            let commercial_ids: Vec<String> = addon_registry
                .list_addons(app_state.clone())
                .into_iter()
                .filter(|a| a.category == crate::addons::AddonCategory::Commercial)
                .map(|a| a.id.clone())
                .collect();

            if !commercial_ids.is_empty() {
                let license_cfg = app_state.config().licenses.clone();
                let results =
                    crate::license::check_all_addon_licenses(&commercial_ids, &license_cfg).await;
                if !results.is_empty() {
                    tracing::info!(
                        "License check at startup: {} addon(s) verified",
                        results.len()
                    );
                    crate::license::record_startup_results(results);
                }
            }
        }

        #[cfg(feature = "console")]
        {
            if let Some(ref console_state) = app_state.console {
                // Spawn background update checker only when the console is enabled
                // (checks miuda.ai/api/check_update at startup, then every 24 hours).
                crate::version::spawn_update_checker(app_state.clone(), token.clone());
                console_state.set_sip_server(Some(app_state.sip_server().get_inner()));
                // Register addon locale directories into the i18n manager before
                // binding the app_state so that all subsequent renders pick up the
                // merged translations immediately.
                for (addon_id, locale_dir) in
                    app_state.addon_registry.get_locale_dirs(app_state.clone())
                {
                    console_state
                        .i18n()
                        .register_addon_locales(&addon_id, locale_dir);
                }
                // Fail fast on packaging gaps: an enabled addon whose template
                // directory resolves nowhere renders 500 TemplateNotFound in
                // production images. Addon assets must ship as
                // `templates/<addon_id>` / `locales/<addon_id>` when the
                // source tree (`src/addons/<addon_id>`) is not packaged.
                for addon_id in
                    app_state.addon_registry.enabled_addons_missing_templates(app_state.config())
                {
                    tracing::warn!(
                        "enabled addon '{}' has no template directory on disk — its console pages will fail with TemplateNotFound (image packaging: ship templates/{})",
                        addon_id,
                        addon_id
                    );
                }
                console_state.set_app_state(Some(Arc::downgrade(&app_state)));
            }
        }

        Ok(app_state)
    }
}

pub async fn run(state: AppState, mut router: Router) -> Result<()> {
    let token = state.token().clone();
    let addr: SocketAddr = state.config().http_addr.parse()?;
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("Failed to bind to {}: {}", addr, e);
            return Err(anyhow::anyhow!("Failed to bind to {}: {}", addr, e));
        }
    };

    if let Some(ref ws_handler) = state.sip_server().inner.proxy_config.load().ws_handler {
        info!(
            "Registering WebSocket handler to sip server: {}",
            ws_handler
        );
        let endpoint_ref = state.sip_server().inner.endpoint.inner.clone();
        let drain = state.sip_server().inner.drain_conns.clone();
        let token = token.clone();
        router = router.route(
            ws_handler,
            axum::routing::get(
                async move |client_ip: ClientAddr, ws: WebSocketUpgrade| -> Response {
                    crate::proxy::ws::sip_ws_upgrade(
                        token.clone(),
                        Some(drain.clone()),
                        endpoint_ref.clone(),
                        client_ip,
                        ws,
                    )
                    .await
                },
            ),
        );
    }

    // Check for HTTPS config
    let mut ssl_config = None;
    if let (Some(cert), Some(key)) = (
        &state.config().ssl_certificate,
        &state.config().ssl_private_key,
    ) {
        ssl_config = Some((cert.clone(), key.clone()));
    } else {
        // Auto-detect from config/certs
        let cert_dir = std::path::Path::new("config/certs");
        if tokio::fs::try_exists(cert_dir).await.unwrap_or(false)
            && let Ok(mut entries) = tokio::fs::read_dir(cert_dir).await
        {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) == Some("crt") {
                    let key_path = path.with_extension("key");
                    if tokio::fs::try_exists(&key_path).await.unwrap_or(false) {
                        ssl_config = Some((
                            path.to_string_lossy().to_string(),
                            key_path.to_string_lossy().to_string(),
                        ));
                        break;
                    }
                }
            }
        }
    }

    let https_config = if let Some((cert, key)) = ssl_config {
        match RustlsConfig::from_pem_file(&cert, &key).await {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::error!("Failed to load SSL certs: {}", e);
                None
            }
        }
    } else {
        None
    };

    // Register HTTPS reloader for ACME auto-renew hot-reload
    if let Some(ref config) = https_config {
        let reloader = Arc::new(crate::tls_reloader::AxumRustlsReloader::new(Arc::new(
            config.clone(),
        )));
        if let Some(registry_guard) = state.tls_reloader.read().await.as_ref() {
            registry_guard.register_https(reloader).await;
        }
    }

    let https_addr = if https_config.is_some() {
        let addr_str = state
            .config()
            .https_addr
            .as_deref()
            .unwrap_or("0.0.0.0:8443");
        match addr_str.parse::<SocketAddr>() {
            Ok(a) => Some(a),
            Err(e) => {
                tracing::error!("Invalid HTTPS address {}: {}", addr_str, e);
                None
            }
        }
    } else {
        None
    };

    if let Some(addr) = https_addr {
        info!("HTTPS enabled on {}", addr);
    }

    // ── HTTP/SIP isolation (hotfix 2026-11-26) ──────────────────────────────
    // The HTTP serve future used to be polled inside the same `select!` task
    // as `sip_server().serve()`. If any sibling future blocks inside `poll`,
    // the whole task stalls and the HTTP accept loop stops forever — no panic,
    // no error: the listener just stops accepting, taking down console/API
    // AND SIP-over-WS together (incident 2026-11-26 06:00:40: accept backlog
    // full at 63/128 while UDP SIP, media and queue ticks kept running).
    // Run the accept loop on its own task so it is always polled by a free
    // runtime worker, no matter what the SIP future does.
    let (http_done_tx, http_done_rx) = tokio::sync::oneshot::channel::<std::io::Result<()>>();
    let http_cancel = token.clone();
    let http_router = router.clone();
    let http_join = tokio::spawn(async move {
        let serve = axum::serve(
            listener,
            http_router.into_make_service_with_connect_info::<SocketAddr>(),
        );
        let result = tokio::select! {
            serve_result = serve => serve_result,
            _ = http_cancel.cancelled() => Ok(()),
        };
        let _ = http_done_tx.send(result);
    });

    let https_router = if https_addr.is_some() {
        router.layer(middleware::from_fn(
            |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                req.headers_mut()
                    .insert("x-forwarded-proto", "https".parse().unwrap());
                next.run(req).await
            },
        ))
    } else {
        router
    };

    select! {
        http_result = async { http_done_rx.await } => {
            match http_result {
                Ok(Ok(_)) => info!("Server shut down gracefully"),
                Ok(Err(e)) => {
                    tracing::error!("Server error: {}", e);
                    return Err(anyhow::anyhow!("Server error: {}", e));
                }
                // The isolated task ended without reporting (panic or abort):
                // fail hard so the supervisor restarts the node instead of
                // quietly serving SIP without console/API forever.
                Err(_) => {
                    tracing::error!("HTTP serve task ended without reporting (panic?)");
                    return Err(anyhow::anyhow!("HTTP serve task ended without reporting"));
                }
            }
        }
        https_result = async {
            if let (Some(config), Some(addr)) = (https_config, https_addr) {
                 axum_server::bind_rustls(addr, config)
                    .serve(https_router.into_make_service_with_connect_info::<SocketAddr>())
                    .await
            } else {
                std::future::pending().await
            }
        } => {
             match https_result {
                Ok(_) => info!("HTTPS Server shut down gracefully"),
                Err(e) => {
                    tracing::error!("HTTPS Server error: {}", e);
                    return Err(anyhow::anyhow!("HTTPS Server error: {}", e));
                }
            }
        }
        prx_result = state.sip_server().serve()  => {
            if let Err(e) = prx_result {
                tracing::error!("Sip server error: {}", e);
            }
        }
        _ = token.cancelled() => {
            info!("Application shutting down due to cancellation");
        }
    }

    // Isolation cleanup: when a non-HTTP branch won the select (SIP error or
    // cancellation), stop the HTTP serve task explicitly — the pre-isolation
    // code achieved this by dropping the serve future inside select!, which
    // closed the listener. abort() reclaims the listener before addon drain.
    http_join.abort();

    // Ensure cancellation is signalled before waiting on background tasks so
    // `CallRecordManager::serve` enters its shutdown drain even if the main
    // select! exited due to HTTP/SIP server termination.
    token.cancel();

    // Wait for CallRecordManager to finish draining queued CDRs and flushing
    // overflow before shutting down addons (which may own the overflow handler).
    if let Some(handle) = state.callrecord_handle.lock().await.take()
        && let Err(err) = handle.await
    {
        if err.is_cancelled() {
            warn!("CallRecordManager task was cancelled during shutdown");
        } else {
            tracing::error!(error = %err, "CallRecordManager task failed during shutdown");
        }
    }

    // Shutdown addons (release background tasks, connections, etc.)
    state.addon_registry.shutdown_all().await;

    let rollup_task = state
        .reporting_rollup_task
        .lock()
        .ok()
        .and_then(|mut slot| slot.take());
    if let Some(handle) = rollup_task {
        match tokio::time::timeout(std::time::Duration::from_secs(5), handle).await {
            Ok(_) => {}
            Err(_) => warn!("cdr daily rollup task did not stop within shutdown timeout"),
        }
    }

    Ok(())
}

// ICE servers handler
async fn iceservers_handler(State(config): State<Arc<Config>>) -> Response {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let response = match config.browser_ice_servers(now) {
        Ok(servers) => Json(servers).into_response(),
        Err(error) => {
            warn!(%error, "Invalid TURN REST configuration");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid TURN REST configuration",
            )
                .into_response()
        }
    };
    // These responses can contain expiring credentials, including on failure.
    ([(axum::http::header::CACHE_CONTROL, "no-store")], response).into_response()
}

// Phone config handler (exposes proxy paths for static HTML clients and the
// cc-phone/cc-desk discovery source). Field names mirror the [proxy] config
// keys (ws_handler / ice_servers_path / ami_path) plus the console api/base
// prefixes — no duplicates. cc-desk fetches these and assembles cc-phone.
async fn phone_config_handler(State(state): State<AppState>) -> impl IntoResponse {
    let proxy_cfg = &state.config().proxy;
    let ws_path = proxy_cfg
        .ws_handler
        .clone()
        .unwrap_or_else(|| crate::config::DEFAULT_WS_PATH.to_string());
    let ice_path = proxy_cfg
        .ice_servers_path
        .clone()
        .unwrap_or_else(|| crate::config::DEFAULT_ICE_SERVERS_PATH.to_string());
    #[cfg(feature = "console")]
    let (api_prefix, console_base_path) = match state.console.as_ref() {
        Some(c) => (c.api_prefix().to_string(), c.base_path().to_string()),
        None => ("/api".to_string(), "/console".to_string()),
    };
    #[cfg(not(feature = "console"))]
    let (api_prefix, console_base_path) = ("/api".to_string(), "/console".to_string());
    let config = serde_json::json!({
        "ws_handler": ws_path,
        "ice_servers_path": ice_path,
        "ami_path": proxy_cfg.ami_path.clone().unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string()),
        "api_prefix": api_prefix,
        "static_path": state.config().static_path(),
        "base_path": console_base_path,
    });
    Json(config).into_response()
}

pub fn create_router(state: AppState) -> Router {
    create_router_with_access_log(state, None)
}

/// Assemble the router with an embedder-supplied access-log renderer: when
/// `Some`, the access middleware records entry/exit facts and hands them to
/// the renderer (which decides the lines — entry/exit records, seconds,
/// route templates, its own style). `None` keeps the legacy single-line
/// access log byte-for-byte. The template capture middleware is only
/// layered when a renderer is configured; the renderer instance itself is
/// captured at build time — no statics.
pub fn create_router_with_access_log(
    state: AppState,
    renderer: Option<Arc<dyn crate::handler::middleware::access_log::HttpLogRenderer>>,
) -> Router {
    let mut router = Router::new();

    // Serve static files
    let static_files_service = ServeDir::new("static");

    // If static/index.html exists, serve it at the root
    if std::path::Path::new("static/index.html").exists() {
        router = router.route(
            "/",
            get(|| async {
                match tokio::fs::read_to_string("static/index.html").await {
                    Ok(content) => Html(content).into_response(),
                    Err(_) => StatusCode::NOT_FOUND.into_response(),
                }
            }),
        );
    }

    // CORS configuration to allow cross-origin requests
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::any())
        .allow_methods([
            axum::http::Method::GET,
            axum::http::Method::POST,
            axum::http::Method::PUT,
            axum::http::Method::DELETE,
            axum::http::Method::OPTIONS,
        ])
        .allow_headers([
            axum::http::header::CONTENT_TYPE,
            axum::http::header::AUTHORIZATION,
            axum::http::header::ACCEPT,
            axum::http::header::ORIGIN,
        ]);

    // Read paths from proxy config (fallback to hardcoded defaults)
    let proxy_cfg = &state.config().proxy;
    let ice_servers_path = proxy_cfg
        .ice_servers_path
        .clone()
        .unwrap_or_else(|| crate::config::DEFAULT_ICE_SERVERS_PATH.to_string());
    let static_path = state.config().static_path();

    // Merge call and WebSocket handlers with static file serving
    let call_routes = crate::handler::ami_router(state.clone()).with_state(state.clone());
    #[allow(unused_mut)]
    let mut router = router.route(
        "/api/config/phone",
        get(phone_config_handler).with_state(state.clone()),
    );
    // An enabled addon may take over the ICE servers endpoint; when it does,
    // the addon's router registers the same configured path and core's static
    // handler is skipped entirely.
    if let Some(ice_route) = state.addon_registry.get_ice_servers_route(state.clone()) {
        router = router.merge(ice_route);
    } else {
        router = router.route(
            &ice_servers_path,
            get(iceservers_handler).with_state(state.config().clone()),
        );
    }
    router = router
        .merge(state.addon_registry.get_routers(state.clone()))
        .nest_service(&static_path, static_files_service)
        .merge(call_routes)
        .layer(cors);

    // Add RWI WebSocket endpoint if configured
    if let (Some(auth), Some(gateway), Some(call_registry)) = (
        state.core.rwi_auth.clone(),
        state.core.rwi_gateway.clone(),
        state.core.rwi_call_registry.clone(),
    ) {
        let rwi_path = state
            .config()
            .proxy
            .rwi_path
            .clone()
            .unwrap_or_else(|| "/rwi/v1".to_string());
        let rwi_auth = auth;
        let rwi_gateway = gateway.clone();
        let rwi_call_registry = call_registry.clone();
        let rwi_sip_server: Option<crate::proxy::server::SipServerRef> =
            Some(state.sip_server().get_inner());
        router = router.route(
            &rwi_path,
            axum::routing::get(
                async move |client_addr: crate::handler::middleware::clientaddr::ClientAddr,
                            ws: axum::extract::ws::WebSocketUpgrade,
                            axum::extract::Query(params): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >,
                            headers: axum::http::HeaderMap| {
                    use axum::Extension;
                    use axum::extract::Query;

                    crate::rwi::handler::rwi_ws_handler(
                        client_addr,
                        ws,
                        Query(params),
                        Extension(rwi_auth),
                        Extension(rwi_gateway),
                        Extension(rwi_call_registry),
                        Extension(rwi_sip_server),
                        headers,
                    )
                    .await
                },
            ),
        );
    }

    #[cfg(feature = "console")]
    if let Some(console_state) = state.console.clone() {
        router = router.merge(crate::console::router(console_state.clone()));
        router = router.merge(crate::api::router(console_state));
    }

    // SSO login broker — commerce builds only, mounted only when [sso]
    // is enabled and its provider section validates. Routes simply do not
    // exist otherwise.
    #[cfg(feature = "commerce")]
    if let Some(sso_router) = crate::auth::sso::mount_router(state.config()) {
        router = router.merge(sso_router);
    }

    let access_log_skip_paths = Arc::new(state.config().http_access_skip_paths.clone());

    // Embedder-configured access-log renderer: capture the matched route
    // template (route_layer — runs after routing where MatchedPath exists)
    // and inject the renderer as a request extension (outermost, so it is
    // visible to the access middleware before the handler runs). Without a
    // renderer neither is layered — legacy behavior untouched.
    if renderer.is_some() {
        router = router.route_layer(middleware::from_fn(
            crate::handler::middleware::access_log::capture_route_template,
        ));
    }

    router = router.layer(middleware::from_fn_with_state(
        access_log_skip_paths,
        crate::handler::middleware::request_log::log_requests,
    ));

    if let Some(renderer) = renderer {
        router = router.layer(middleware::from_fn(move |mut req: axum::extract::Request, next: axum::middleware::Next| {
            let renderer = renderer.clone();
            async move {
                req.extensions_mut().insert(
                    crate::handler::middleware::access_log::AccessLogRenderer(renderer),
                );
                next.run(req).await
            }
        }));
    }

    if state.config().http_gzip {
        router = router.layer(CompressionLayer::new().gzip(true));
    }

    router
}

/// Collect all IP addresses bound to local network interfaces.
/// Used to exclude self from the AMI cluster peer list.
fn get_local_ips() -> std::collections::HashSet<String> {
    crate::utils::local_ips()
}

#[cfg(test)]
mod ice_servers_tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use tower::ServiceExt;

    #[tokio::test]
    async fn test_turn_rest_ice_servers_http_response() {
        let config: Config = toml::from_str(
            r#"
            [[ice_servers]]
            urls = ["stun:example.com:3478"]
            [[ice_servers]]
            urls = ["turn:example.com:3478"]
            secrete = "server-only-secret"
            username = "agent"
            lifetime = 120
            [proxy]
            addr = "127.0.0.1"
        "#,
        )
        .unwrap();
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let app = Router::new().route(
            "/iceservers",
            get(iceservers_handler).with_state(Arc::new(config)),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/iceservers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[axum::http::header::CACHE_CONTROL],
            "no-store"
        );
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        assert!(!text.contains("server-only-secret"));
        assert!(!text.contains("secrete"));
        assert!(!text.contains("lifetime"));
        let servers: Vec<rustrtc::IceServer> = serde_json::from_slice(&body).unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].urls, vec!["stun:example.com:3478"]);
        let (expires, user) = servers[1]
            .username
            .as_ref()
            .unwrap()
            .split_once(':')
            .unwrap();
        let after = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!((before + 120..=after + 120).contains(&expires.parse::<u64>().unwrap()));
        assert_eq!(user, "agent");
        let credential = servers[1].credential.as_ref().unwrap();
        assert_eq!(credential.len(), 28);
        assert_eq!(STANDARD.decode(credential).unwrap().len(), 20);
    }

    #[tokio::test]
    async fn test_turn_rest_ice_servers_http_invalid_config() {
        let config: Config = toml::from_str(
            r#"
            [[ice_servers]]
            urls = []
            secrete = "server-only-secret"
            [proxy]
            addr = "127.0.0.1"
        "#,
        )
        .unwrap();
        let response = iceservers_handler(State(Arc::new(config))).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response.headers()[axum::http::header::CACHE_CONTROL],
            "no-store"
        );
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(&body[..], b"Invalid TURN REST configuration");
    }
}

