pub mod cli;
pub mod log_writer;

pub use cli::{Cli, Commands};
pub use log_writer::{ActiveFileRollingWriteGuard, ActiveFileRollingWriter, LogRotationMode};
pub(crate) use log_writer::{
    await_app_with_file_log_reporting, file_log_writer, report_file_log_drops,
};

use crate::addons::Addon;
use crate::app::{AppStateBuilder, create_router};
use crate::config::Config;
use crate::handler::middleware::request_log::AccessLogEventFormat;
use crate::{log_reload, preflight, version};
use anyhow::Result;
use chrono::Utc;
use clap::Parser as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::time::{Duration, sleep};
use tracing::{debug, info};
use tracing_subscriber::{
    EnvFilter, fmt::time::LocalTime, layer::SubscriberExt, util::SubscriberInitExt,
};

/// Signal-triggered graceful shutdown: enter drain mode (new calls and
/// registrations rejected with 503, OPTIONS/health report 500 — the
/// in-front load balancer stops routing here within one probe), wait
/// for active calls to finish, then cancel the runtime token.
///
/// Same behaviour as AMI `POST /shutdown`: `docker stop` /
/// `systemctl stop` and the HTTP endpoint are interchangeable. The
/// drain timeout comes from `[graceful_shutdown].drain_timeout_secs`
/// (default 3600s, 0 = wait forever).

pub async fn drain_and_stop(state: &crate::app::AppState) {
    let first = crate::shutdown::initiate();
    let timeout = state.config().graceful_shutdown_timeout();
    let sip = state.sip_server();
    if first {
        let active_calls = sip.inner.active_call_registry.count();
        info!(
            ?timeout,
            active_calls,
            "draining: rejecting new calls/registrations, waiting for active calls to end"
        );
    } else {
        // Already draining (AMI /shutdown raced the signal): join the
        // same wait instead of cancelling now — an immediate cancel
        // would cut active calls the drain is protecting. Cancelling
        // the token afterwards is idempotent.
        info!("already draining; joining the drain wait");
    }
    let outcome = crate::shutdown::wait_until_drained(
        || {
            sip.inner.active_call_registry.count() == 0
                && !sip.inner.dialog_layer.all_dialog_ids().iter().any(|id| {
                    matches!(
                        sip.inner.dialog_layer.get_dialog_with(id),
                        Some(rsipstack::dialog::dialog::Dialog::Invite(_))
                    )
                })
        },
        timeout,
    )
    .await;
    crate::shutdown::log_drain_outcome(outcome);
    state.token().cancel();
}

/// Full process entry for downstream app binaries: installs the crypto and
/// database drivers, parses the CLI, and runs the server with the given
/// extra addons. A downstream `main` reduces to constructing the addon list.
pub fn main_with_addons(extra_addons: Vec<Arc<dyn Addon>>) -> Result<()> {
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");
    sqlx::any::install_default_drivers();

    dotenvy::dotenv().ok();
    let cli = Cli::parse();

    AppBuilder::from_cli(cli).extra_addons(extra_addons).run()
}

pub struct AppBuilder {
    cli: Cli,
    extra_addons: Vec<Arc<dyn Addon>>,
}

impl Default for AppBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl AppBuilder {
    pub fn new() -> Self {
        Self {
            cli: Cli::default(),
            extra_addons: Vec::new(),
        }
    }

    pub fn from_cli(cli: Cli) -> Self {
        Self {
            cli,
            extra_addons: Vec::new(),
        }
    }

    pub fn addon(mut self, addon: impl Addon + 'static) -> Self {
        self.extra_addons.push(Arc::new(addon));
        self
    }

    pub fn extra_addons(mut self, addons: Vec<Arc<dyn Addon>>) -> Self {
        self.extra_addons.extend(addons);
        self
    }

    pub fn run(self) -> Result<()> {
        let cli = self.cli;
        let extra_addons = Arc::new(self.extra_addons);
        let config_path = cli.conf.clone();
        let config = if let Some(ref path) = config_path {
            println!("Loading config from: {}", path);
            // The boot path must go through the async loader: `[cipher.http]`
            // values only decrypt inside an async context (the remote cipher
            // backend does a network call — see docs/field_cipher.md). The
            // sync `Config::load` stays for one-shot CLI commands only; a
            // server boot seeded from it would run against envelope strings
            // until the first reload.
            tokio::runtime::Runtime::new()
                .expect("temporary runtime for config load")
                .block_on(Config::load_async(path))
                .expect("Failed to load config")
        } else {
            println!("Loading default config");
            Config::default()
        };

        // Pin the node identity BEFORE any cluster/CC code runs: it keys CC
        // presence ownership, cluster_sync dedup, and the shared ACD queue's
        // `enqueued_by`. Resolution: RUSTPBX_INSTANCE_ID env → `instance_id`
        // config → [cluster].peers self-match → hostname (see utils).
        crate::utils::init_instance_identity(&config);

        // Forwarding headers are only trusted when explicitly configured —
        // see `ClientAddr` / `trust_forward_headers` for the reasoning.
        crate::handler::middleware::clientaddr::set_trust_forwarded_headers(
            config.trust_forward_headers,
        );
        if config.trust_forward_headers {
            info!("trusting X-Forwarded-* headers (trust_forward_headers = true)");
        }

        // ---- Handle one-shot commands before starting the server ----------------
        if let Some(Commands::Dump { database_url }) = &cli.command {
            let url = database_url.clone().unwrap_or(config.database_url.clone());
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(dump_ddl(&url, &extra_addons))?;
            return Ok(());
        }

        crate::utils::init_instance_identity(&config);

        println!("Start at {}", Utc::now());
        println!("{}", version::get_version_info());

        // ---- Dual tokio runtime setup -----------------------------------------
        // SIP runtime: few threads (signalling is lightweight).
        // Media runtime: the rest of the cores — dedicated worker threads so that
        // heavy RTP forwarding does not starve SIP timer/transaction tasks.
        let sip_workers = config.proxy.sip_worker_threads.max(1);
        let media_workers = config.proxy.media_worker_threads.max(1);
        let rwi_webhook_workers = config.proxy.rwi_webhook_worker_threads.max(1);

        println!(
            "SIP workers={} Media workers={} RWI webhook workers={}",
            sip_workers, media_workers, rwi_webhook_workers
        );

        let media_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(media_workers)
            .thread_name("media-worker")
            .thread_stack_size(8 * 1024 * 1024)
            .enable_all()
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build media runtime: {}", e))?;
        crate::utils::set_media_runtime(media_runtime.handle().clone());

        // Rolling handover runtime: created ONCE before the retry loop
        // (recreating per attempt would stack hello pingers). Shared by
        // successor (waiting/serving) and predecessor (handover + window).
        // NOTE: the hello pinger is started INSIDE the sip runtime below
        // (`utils::spawn` needs a reactor context) — at process start, NOT
        // at the first successful bind: the documented flow starts the
        // successor while the predecessor still owns the ports, so the
        // AppState build keeps failing in the wait loop and a post-bind
        // pinger could never deliver the heartbeat the predecessor's
        // SIGTERM gate requires. Standalone instances harmlessly self-ping
        // (ignored by `note_hello`) until `mark_bound` stops the loop.
        let rolling: Option<Arc<crate::rolling::RollingRuntime>> = config
            .rolling
            .clone()
            .filter(|r| r.enabled)
            .map(|cfg| crate::rolling::RollingRuntime::new(cfg, &config.http_addr));
        // Process-global drain policy: the SIP request loop and the sessions
        // consult it on every request that arrives while draining.
        if let Some(cfg) = config.rolling.as_ref() {
            crate::shutdown::set_drain_reply_5xx(cfg.drain_reply_5xx);
        }
        // Recorder tasks wake per captured RTP packet; keep them off the small
        // SIP runtime so high-concurrency recording cannot starve SIP timers.
        crate::media::media_recorder::set_recorder_runtime(media_runtime.handle().clone());

        let rwi_webhook_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(rwi_webhook_workers)
            .thread_name("rwi-webhook")
            .thread_stack_size(8 * 1024 * 1024)
            .enable_all()
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build RWI webhook runtime: {}", e))?;
        crate::utils::set_rwi_webhook_runtime(rwi_webhook_runtime.handle().clone());

        let sip_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(sip_workers)
            .thread_name("sip-worker")
            // The SIP call-setup path (originate → attach_caller_dialog →
            // ensure_caller_leg → rustrtc SDP negotiation) is a very deep async
            // call chain whose debug-build frames are large. The tokio default
            // (2 MB) overflows on originated calls; 8 MB is a safe margin.
            .thread_stack_size(8 * 1024 * 1024)
            .enable_all()
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build SIP runtime: {}", e))?;

        let _result = sip_runtime.block_on(async move {
            // Rolling: hello heartbeat from PROCESS START (inside the
            // runtime — `utils::spawn` needs a reactor). The successor must
            // ping while it is still WAITING for the ports; the
            // predecessor's SIGTERM heartbeat gate requires it. The start
            // is idempotent (the later post-bind call is a no-op).
            if let Some(ref rolling) = rolling {
                rolling.start_hello_pinger();
            }
            // Everything that follows is the original async main body,
            // running inside the SIP-dedicated runtime.
            if matches!(cli.command, Some(Commands::CheckConfig)) {
                match preflight::validate_start(&config).await {
                    Ok(_) => {
                        println!("Configuration is valid; all required sockets are available.");
                        return Ok(());
                    }
                    Err(err) => {
                        eprintln!("Configuration validation failed:");
                        for issue in err.issues {
                            eprintln!("- {}: {}", issue.field, issue.message);
                        }
                        std::process::exit(1);
                    }
                }
            }

            #[cfg(feature = "console")]
            if let Some(super_username) = cli.super_username.as_deref() {
                let super_password = cli
                    .super_password
                    .as_deref()
                    .expect("super_password is required when super_username is provided");
                let super_email = cli
                    .super_email
                    .as_deref()
                    .map(|email| email.to_string())
                    .unwrap_or_else(|| format!("{}@localhost", super_username));

                let db =
                    crate::models::create_db(&config.database_url, Some(&config.database_pool))
                        .await
                        .expect("Failed to create or connect to database");

                crate::models::user::Model::upsert_super_user(
                    &db,
                    super_username,
                    &super_email,
                    super_password,
                )
                .await
                .expect("Failed to create or update super user");
                println!(
                    "Console super user '{}' ensured with email '{}'",
                    super_username, super_email
                );
                return Ok(());
            }

            let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                let mut env_filter = if let Some(level) = config.log_level.as_deref() {
                    EnvFilter::new(level)
                } else {
                    EnvFilter::new("info")
                };

                // Suppress noisy third-party crates to warn level by default when
                // the user did not provide an explicit RUST_LOG override. rustrtc is
                // pinned to info (not warn) so its media milestone INFO logs — first
                // inbound RTP/RTCP, both-directions confirmed — still surface while
                // its per-connection DEBUG lifecycle noise is silenced. Targets the
                // user already named in `log_level` are left untouched: a later
                // directive would override the user's explicit per-target level.
                let configured = config.log_level.as_deref().unwrap_or_default();
                let mut noisy = vec!["hyper_util", "rustls", "sqlx", "rsipstack", "reqwest"];
                noisy.retain(|t| !configured.contains(t));
                for target in &noisy {
                    if let Ok(d) = format!("{}=warn", target).parse() {
                        env_filter = env_filter.add_directive(d);
                    }
                }
                if !configured.contains("rustrtc") && let Ok(d) = "rustrtc=info".parse() {
                    env_filter = env_filter.add_directive(d);
                }

                env_filter
            });

            // Wrap EnvFilter in a reloadable layer so the log level can be changed
            // at runtime without restarting the service.
            let (filter_layer, filter_handle) = log_reload::ReloadableFilterLayer::new(env_filter);
            log_reload::set_log_filter_handle(filter_handle);

            let tokio_console_enabled = cli.tokio_console.is_some();
            let mut console_layer = None;
            if tokio_console_enabled {
                use console_subscriber::ServerAddr;
                let mut builder = console_subscriber::ConsoleLayer::builder()
                    .retention(std::time::Duration::from_secs(60));
                if let Some(addr) = &cli.tokio_console {
                    builder = match addr.parse::<SocketAddr>() {
                        Ok(sock) => builder.server_addr(ServerAddr::Tcp(sock)),
                        Err(_) => {
                            #[cfg(unix)]
                            {
                                builder.server_addr(ServerAddr::Unix(PathBuf::from(addr)))
                            }
                            #[cfg(not(unix))]
                            {
                                tracing::warn!(
                                    "tokio-console unix socket path '{}' is not supported on this target, falling back to 127.0.0.1:6669",
                                    addr
                                );
                                builder.server_addr(ServerAddr::Tcp(
                                    "127.0.0.1:6669".parse().expect("valid socket addr"),
                                ))
                            }
                        }
                    };
                } else {
                    builder = {
                        #[cfg(unix)]
                        {
                            builder
                                .server_addr(ServerAddr::Unix(PathBuf::from("/tmp/tokio-console")))
                        }
                        #[cfg(not(unix))]
                        {
                            builder.server_addr(ServerAddr::Tcp(
                                "127.0.0.1:6669".parse().expect("valid socket addr"),
                            ))
                        }
                    };
                }
                console_layer = Some(builder.spawn());
            }
            let mut file_layer = None;
            let mut guard_holder = None;
            let mut file_log_errors = None;
            let mut fmt_layer = None;
            if let Some(ref log_file) = config.log_file {
                let log_path = PathBuf::from(log_file);
                let mode = LogRotationMode::from_config(&config.log_rotation);
                let appender = ActiveFileRollingWriter::new(log_path, mode)?;
                let (non_blocking, guard) = file_log_writer(appender);
                file_log_errors = Some(non_blocking.error_counter());
                guard_holder = Some(guard);
                file_layer = Some(
                    tracing_subscriber::fmt::layer()
                        .with_timer(LocalTime::rfc_3339())
                        .event_format(AccessLogEventFormat::new(LocalTime::rfc_3339()))
                        .with_ansi(false)
                        .with_writer(non_blocking),
                );
            } else {
                fmt_layer = Some(
                    tracing_subscriber::fmt::layer()
                        .with_timer(LocalTime::rfc_3339())
                        .event_format(AccessLogEventFormat::new(LocalTime::rfc_3339()))
                        .with_ansi(false),
                );
            }
            // Every branch receives the same layer stack regardless of logging backend.
            let untracked_layer = crate::untracked_tasks::UntrackedTaskLayer::default();
            if let Some(console_layer) = console_layer {
                tracing_subscriber::registry()
                    .with(filter_layer)
                    .with(untracked_layer)
                    .with(console_layer)
                    .try_init()?;
            } else if let Some(file_layer) = file_layer {
                tracing_subscriber::registry()
                    .with(filter_layer)
                    .with(untracked_layer)
                    .with(file_layer)
                    .try_init()?;
            } else if let Some(fmt_layer) = fmt_layer {
                tracing_subscriber::registry()
                    .with(filter_layer)
                    .with(untracked_layer)
                    .with(fmt_layer)
                    .try_init()?;
            }

            let _ = guard_holder; // keep the guard alive

            let mut file_log_tick = tokio::time::interval(Duration::from_secs(15));
            file_log_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut previously_sampled_log_drops = 0usize;

            // Route panics (including tokio worker threads) into tracing while keeping
            // the default stderr output. Must be installed after the subscriber is set.
            let prev_hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                prev_hook(info);
                tracing_panic::panic_hook(info);
            }));

            let mut cached_config = Some(config);
            let mut next_config_path = config_path.clone();
            let mut retry_count = 0;
            let max_retries = 10;
            let retry_interval = Duration::from_secs(5);

            loop {
                let config = if let Some(cfg) = cached_config.take() {
                    cfg
                } else if let Some(ref path) = next_config_path {
                    match Config::load_async(path).await {
                        Ok(cfg) => cfg,
                        Err(err) => {
                            retry_count += 1;
                            if retry_count > max_retries {
                                return Err(anyhow::anyhow!(
                                    "Failed to load config from {} after {} retries: {}",
                                    path,
                                    max_retries,
                                    err
                                ));
                            }
                            tracing::error!(
                                "Failed to load config from {} (retry {}/{}): {}. Retrying in {:?}...",
                                path,
                                retry_count,
                                max_retries,
                                err,
                                retry_interval
                            );
                            sleep(retry_interval).await;
                            continue;
                        }
                    }
                } else {
                    Config::default()
                };

                let mut state_builder = AppStateBuilder::new()
                    .with_config(config.clone())
                    .with_config_metadata(next_config_path.clone(), Utc::now())
                    .with_extra_addons(extra_addons.clone());
                if cli.skip_migrate {
                    state_builder = state_builder.with_skip_migrate();
                }
                // Rolling handover runtime: created ONCE before the retry
                // loop (recreating per attempt would stack hello pingers).
                // Shared by successor (waiting/serving) and predecessor
                // (handover + window).
                state_builder.rolling = rolling.clone();

                let (app_reload_requested, app_config_path) = {
                    let state = match state_builder.build().await {
                        Ok(state) => state,
                        Err(err) => {
                            // Rolling successor waiting for the predecessor
                            // to release the ports: park on a fast retry
                            // WITHOUT burning the general retry budget (the
                            // wait is unbounded by design; hello keeps the
                            // predecessor convinced this process is ready).
                            let err_msg = format!("{err:#}");
                            if rolling.is_some()
                                && (err_msg.contains("Failed to bind")
                                    || err_msg.contains("Address already in use"))
                            {
                                if retry_count == 0 {
                                    info!(
                                        "rolling: waiting for predecessor to release the SIP ports"
                                    );
                                }
                                if retry_count % 50 == 0 && retry_count > 0 {
                                    info!(
                                        waited_s = retry_count / 5,
                                        "rolling: still waiting for the SIP ports"
                                    );
                                }
                                retry_count += 1;
                                sleep(Duration::from_millis(200)).await;
                                cached_config = Some(config);
                                continue;
                            }
                            retry_count += 1;
                            if retry_count > max_retries {
                                return Err(anyhow::anyhow!(
                                    "Failed to build app after {} retries: {}",
                                    max_retries,
                                    err
                                ));
                            }
                            tracing::error!(
                                "Failed to build app (retry {}/{}): {}. Retrying in {:?}...",
                                retry_count,
                                max_retries,
                                err,
                                retry_interval
                            );
                            sleep(retry_interval).await;
                            cached_config = Some(config);
                            continue;
                        }
                    };

                    // Rolling: wire the local dialog registry into the UDP
                    // pump (the hello pinger already runs from process
                    // start — the call below is an idempotent no-op).
                    if let Some(ref rolling) = rolling {
                        rolling.attach_sip_server(state.sip_server().inner.clone());
                        rolling.start_hello_pinger();
                    }

                    // Auto-create demo superuser when demo_mode is enabled.
                    // Loud warning: the credentials are public knowledge.
                    if state.config().demo_mode {
                        tracing::warn!(
                            "demo_mode is ENABLED: a superuser demo@miuda.ai with the \
                             publicly known password 'hello@miuda.ai' will be created. \
                             NEVER enable demo_mode on an internet-reachable deployment."
                        );
                        let db = state.db();
                        if let Err(e) = crate::models::user::Model::upsert_super_user(
                            db,
                            "demo@miuda.ai",
                            "demo@miuda.ai",
                            "hello@miuda.ai",
                        )
                        .await
                        {
                            tracing::error!("Failed to create demo superuser: {}", e);
                        } else {
                            info!("Ensured demo superuser: demo@miuda.ai");
                        }
                    }

                    // [graceful_shutdown].enabled_at_startup: boot straight into
                    // the draining hold (maintenance mode). The process answers
                    // 500/503 to everything out-of-dialog and takes no traffic
                    // until restarted without the flag.
                    if state.config().start_draining_at_startup() {
                        crate::shutdown::initiate();
                        info!(
                            "booting in drain mode ([graceful_shutdown].enabled_at_startup = true): \
                             new calls/registrations rejected until restart"
                        );
                    }

                    info!("starting rustpbx on {}", state.config().http_addr);
                    let router = create_router(state.clone());
                    let mut app_future = Box::pin(await_app_with_file_log_reporting(
                        crate::app::run(state.clone(), router.clone()),
                        file_log_errors.as_ref(),
                        &mut file_log_tick,
                        &mut previously_sampled_log_drops,
                    ));

                    #[cfg(unix)]
                    let mut sigterm_stream = {
                        use tokio::signal::unix::{SignalKind, signal};
                        signal(SignalKind::terminate())
                            .expect("failed to install signal handler")
                    };

                    let mut reload_requested = false;
                    let mut app_exit_err = None;

                    #[cfg(unix)]
                    {
                        tokio::select! {
                            result = &mut app_future => {
                                if let Err(err) = result {
                                    app_exit_err = Some(err);
                                } else {
                                    reload_requested = state.reload_requested.load(Ordering::Relaxed);
                                }
                            }
                            _ = tokio::signal::ctrl_c() => {
                                info!("received CTRL+C, initiating graceful drain");
                                // Detach the drain: running it inline would
                                // freeze app_future — once one select arm
                                // completes the losers stop being POLLED,
                                // and app::run owns the SIP endpoint event
                                // loop. A frozen endpoint cannot process the
                                // BYEs the drain predicate waits for, so the
                                // drain would never complete (masked in
                                // practice by docker's SIGKILL).
                                let drainer = {
                                    let state = state.clone();
                                    tokio::spawn(async move { drain_and_stop(&state).await })
                                };
                                let _ = (&mut app_future).await;
                                let _ = drainer.await;
                            }
                            _ = sigterm_stream.recv() => {
                                if let Some(ref rolling) = rolling {
                                    info!("received SIGTERM — rolling handover path");
                                    // Same freeze hazard as CTRL+C, doubly so
                                    // for rolling: the handover spans the
                                    // whole drain window and its traffic
                                    // (relayed BYEs, established TCP/WS
                                    // requests) needs a live endpoint.
                                    let handover = {
                                        let rolling = rolling.clone();
                                        let state = state.clone();
                                        let router = router.clone();
                                        tokio::spawn(async move {
                                            rolling.handle_termination(&state, router).await
                                        })
                                    };
                                    let _ = (&mut app_future).await;
                                    let _ = handover.await;
                                    // The successor's stream-listener repair may
                                    // request a rebuild (it cancels the token to
                                    // get here) — surface it to the loop below.
                                    reload_requested = reload_requested
                                        || state.reload_requested.load(Ordering::Relaxed);
                                } else {
                                    info!("received SIGTERM, initiating graceful drain");
                                    let drainer = {
                                        let state = state.clone();
                                        tokio::spawn(async move { drain_and_stop(&state).await })
                                    };
                                    let _ = (&mut app_future).await;
                                    let _ = drainer.await;
                                }
                            }
                        }
                    }

                    #[cfg(not(unix))]
                    {
                        tokio::select! {
                            result = &mut app_future => {
                                if let Err(err) = result {
                                    app_exit_err = Some(err);
                                } else {
                                    reload_requested = state.reload_requested.load(Ordering::Relaxed);
                                }
                            }
                            _ = tokio::signal::ctrl_c() => {
                                info!("received CTRL+C, initiating graceful drain");
                                let drainer = {
                                    let state = state.clone();
                                    tokio::spawn(async move { drain_and_stop(&state).await })
                                };
                                let _ = (&mut app_future).await;
                                let _ = drainer.await;
                            }
                        }
                    }

                    if let Some(err) = app_exit_err {
                        retry_count += 1;
                        if retry_count > max_retries {
                            return Err(anyhow::anyhow!(
                                "Application failed after {} retries: {}",
                                max_retries,
                                err
                            ));
                        }
                        tracing::error!(
                            "Application error (retry {}/{}): {}. Retrying in {:?}...",
                            retry_count,
                            max_retries,
                            err,
                            retry_interval
                        );
                        sleep(retry_interval).await;
                        cached_config = Some(config);
                        continue;
                    }
                    (reload_requested, state.config_path.clone())
                };

                if app_reload_requested {
                    // Resolve the SIP ports from the config on disk (the in-memory
                    // cache is only populated on build failures). These are the
                    // listeners the OLD app still holds while it drains.
                    let (bind_ip, ports) = match &next_config_path {
                        Some(path) => match Config::load_async(path).await {
                            Ok(cfg) => (cfg.proxy.addr.clone(), cfg.proxy.all_udp_ports()),
                            Err(_) => (String::new(), Vec::new()),
                        },
                        None => (String::new(), Vec::new()),
                    };
                    info!("Reload requested; restarting with updated configuration");
                    next_config_path = app_config_path;
                    cached_config = None;
                    retry_count = 0;

                    // Wait for the OLD app's SIP listeners to actually release their
                    // ports before rebuilding. A fixed grace sleep raced with the
                    // graceful drain (which waits for active calls), making the new
                    // bind fail with "Address already in use" for up to the whole
                    // retry budget.
                    //
                    // Probe the CONFIGURED bind address, not the wildcard: on macOS
                    // bind(("0.0.0.0", p)) can succeed while 127.0.0.1:p is still
                    // held by the draining app, so a wildcard-only probe reports
                    // "free" too early and the rebuild then burns its whole retry
                    // budget against the old listener and exits rc=1.
                    let wait_start = std::time::Instant::now();
                    loop {
                        let probe_targets: Vec<(String, u16)> = {
                            let mut t: Vec<(String, u16)> =
                                ports.iter().map(|p| (bind_ip.clone(), *p)).collect();
                            t.extend(ports.iter().map(|p| ("0.0.0.0".to_string(), *p)));
                            t
                        };
                        let free = probe_targets.is_empty()
                            || probe_targets.iter().all(|(ip, p)| {
                                match std::net::UdpSocket::bind((ip.as_str(), *p)) {
                                    Ok(_) => true,
                                    Err(_) => false,
                                }
                            });
                        if free {
                            break;
                        }
                        if wait_start.elapsed() > std::time::Duration::from_secs(10) {
                            // The listeners were released (see app::run), but a
                            // lingering holder keeps the OS socket bound — in
                            // practice a leaked task still holding a leg's
                            // transport clone after calls ran in this
                            // generation. That holder never releases, so a
                            // long wait only stretches the outage: exit early
                            // and let the supervisor restart the process (the
                            // fresh generation binds without stale holders).
                            eprintln!(
                                "reload: SIP ports {:?} still bound after 10s (lingering transport holder) — exiting for a clean supervisor restart",
                                ports
                            );
                            use std::io::Write as _;
                            let _ = std::io::stdout().flush();
                            let _ = std::io::stderr().flush();
                            std::process::exit(0);
                        }
                        debug!(
                            "reload: waiting for SIP ports {:?} to be released ({:?} elapsed)",
                            ports,
                            wait_start.elapsed()
                        );
                        sleep(Duration::from_millis(500)).await;
                    }
                    continue;
                }

                break;
            }

            if let Some(ref errors) = file_log_errors {
                report_file_log_drops(errors, &mut previously_sampled_log_drops);
            }
            Ok(())
        })?;

        drop(sip_runtime);

        eprintln!("Shutting down media runtime ...");
        media_runtime.shutdown_timeout(std::time::Duration::from_secs(10));

        Ok(())
    }
}

async fn dump_ddl(
    database_url: &str,
    extra_addons: &Arc<Vec<Arc<dyn Addon>>>,
) -> anyhow::Result<()> {
    use sea_orm::{ConnectionTrait, Statement};

    let db = crate::models::create_db(database_url, None).await?;

    // Run every compiled-in addon's migrations via the registry (no per-addon imports).
    let registry =
        crate::addons::registry::AddonRegistry::with_extra_addons(extra_addons.as_ref().clone());
    if let Err(e) = registry.run_migrations(&db).await {
        eprintln!("[dump_ddl] addon migration warning: {e}");
    }

    let backend = db.get_database_backend();

    let show_tables_sql = match backend {
        sea_orm::DbBackend::MySql => "SHOW TABLES".to_string(),
        sea_orm::DbBackend::Sqlite => "SELECT name FROM sqlite_master WHERE type='table' \
             AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '_sqlx_%'"
            .to_string(),
        sea_orm::DbBackend::Postgres => {
            "SELECT tablename FROM pg_catalog.pg_tables WHERE schemaname='public'".to_string()
        }
        _ => return Ok(()),
    };

    let rows = db
        .query_all_raw(Statement::from_string(backend.clone(), show_tables_sql))
        .await?;

    let mut tables: Vec<String> = Vec::new();
    for row in &rows {
        let name: String = row.try_get_by_index(0usize)?;
        tables.push(name);
    }
    tables.sort();

    for table in &tables {
        let (ddl_sql, ddl_idx) = match backend {
            sea_orm::DbBackend::MySql => (format!("SHOW CREATE TABLE `{}`", table), 1usize),
            sea_orm::DbBackend::Sqlite => (
                format!(
                    "SELECT sql FROM sqlite_master WHERE type='table' AND name='{}'",
                    table
                ),
                0usize,
            ),
            sea_orm::DbBackend::Postgres => {
                println!("-- TABLE: {} (not supported)", table);
                continue;
            }
            _ => continue,
        };

        let result = db
            .query_one_raw(Statement::from_string(backend.clone(), ddl_sql))
            .await?;

        if let Some(row) = result {
            let ddl: String = row.try_get_by_index(ddl_idx)?;
            if !ddl.is_empty() {
                println!("{};\n", ddl);
            }
        }
    }

    Ok(())
}

