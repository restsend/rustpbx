use anyhow::Result;
use chrono::Utc;
use clap::{Parser, Subcommand};
use dotenvy::dotenv;
use rustpbx::{
    app::{AppStateBuilder, create_router},
    config::Config,
    handler::middleware::request_log::AccessLogEventFormat,
    log_reload, preflight, version,
};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::time::{Duration, sleep};
use tracing::{debug, info, warn};
use tracing_subscriber::{
    EnvFilter, fmt::time::LocalTime, layer::SubscriberExt, util::SubscriberInitExt,
};

/// Signal-triggered graceful shutdown: enter drain mode (REGISTER/CANCEL
/// keep passing, other out-of-dialog requests rejected, OPTIONS/health
/// report 500 — the in-front load balancer stops routing here within one
/// probe), evict idle WS/WSS connections so their clients re-home onto the
/// surviving nodes, wait for active calls to finish (hanging them up
/// through their sessions if the cap is reached, so CDRs complete), then
/// cancel the runtime token.
///
/// Same behaviour as AMI `POST /shutdown`: `docker stop` /
/// `systemctl stop` and the HTTP endpoint are interchangeable. The drain
/// timeout comes from `[graceful_shutdown].drain_timeout_secs`
/// (default 300s, 0 = wait forever).
async fn drain_and_stop(state: &rustpbx::app::AppState) {
    let timeout = state.config().graceful_shutdown_timeout();
    rustpbx::shutdown::drain_and_stop(state, timeout).await;
}

async fn finish_signal_drain<D: std::future::Future>(
    drain: D,
    app: impl std::future::Future,
) -> D::Output {
    // The app polls the SIP endpoint that handles BYE/CANCEL during the drain.
    tokio::join!(drain, app).0
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LogRotationMode {
    Never,
    Hourly,
    Daily,
}

impl LogRotationMode {
    fn from_config(value: &str) -> Self {
        match value.to_lowercase().as_str() {
            "hourly" => Self::Hourly,
            "daily" => Self::Daily,
            _ => Self::Never,
        }
    }

    fn period_key(self, now: chrono::DateTime<chrono::Local>) -> Option<String> {
        match self {
            Self::Hourly => Some(now.format("%Y-%m-%d-%H").to_string()),
            Self::Daily => Some(now.format("%Y-%m-%d").to_string()),
            Self::Never => None,
        }
    }
}

#[derive(Clone)]
struct ActiveFileRollingWriter {
    inner: Arc<parking_lot::Mutex<ActiveFileRollingWriterInner>>,
}

struct ActiveFileRollingWriterInner {
    base_path: PathBuf,
    mode: LogRotationMode,
    current_period: Option<String>,
    file: Option<File>,
}

impl ActiveFileRollingWriter {
    fn new(base_path: impl Into<PathBuf>, mode: LogRotationMode) -> io::Result<Self> {
        let mut inner = ActiveFileRollingWriterInner {
            base_path: base_path.into(),
            mode,
            current_period: None,
            file: None,
        };
        inner.ensure_ready()?;
        Ok(Self {
            inner: Arc::new(parking_lot::Mutex::new(inner)),
        })
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for ActiveFileRollingWriter {
    type Writer = ActiveFileRollingWriteGuard;

    fn make_writer(&'a self) -> Self::Writer {
        ActiveFileRollingWriteGuard {
            inner: self.inner.clone(),
        }
    }
}

struct ActiveFileRollingWriteGuard {
    inner: Arc<parking_lot::Mutex<ActiveFileRollingWriterInner>>,
}

impl ActiveFileRollingWriteGuard {
    fn from_writer(writer: ActiveFileRollingWriter) -> Self {
        Self {
            inner: writer.inner,
        }
    }
}

fn file_log_writer(
    appender: ActiveFileRollingWriter,
) -> (
    tracing_appender::non_blocking::NonBlocking,
    tracing_appender::non_blocking::WorkerGuard,
) {
    // Disk backpressure must never park media or signalling workers.
    tracing_appender::non_blocking::NonBlockingBuilder::default()
        .lossy(true)
        .finish(ActiveFileRollingWriteGuard::from_writer(appender))
}

fn report_file_log_drops(
    errors: &tracing_appender::non_blocking::ErrorCounter,
    previously_sampled: &mut usize,
) {
    let total = errors.dropped_lines();
    let dropped = total.saturating_sub(*previously_sampled);
    *previously_sampled = total;
    if dropped > 0 {
        warn!(
            event = "logging.file_queue_overflow",
            dropped_lines = dropped,
            dropped_lines_total = total,
            "File log queue overflow; records dropped to keep call processing responsive"
        );
    }
    // Use the library's cumulative count, including a warning dropped above.
    // Absolute updates also retain startup drops when the metrics recorder starts later.
    metrics::counter!("rustpbx_file_log_dropped_lines_total")
        .absolute(errors.dropped_lines() as u64);
}

async fn await_app_with_file_log_reporting<F: std::future::Future>(
    app: F,
    errors: Option<&tracing_appender::non_blocking::ErrorCounter>,
    tick: &mut tokio::time::Interval,
    previously_sampled: &mut usize,
) -> F::Output {
    tokio::pin!(app);
    loop {
        tokio::select! {
            result = &mut app => return result,
            _ = tick.tick(), if errors.is_some() => {
                if let Some(errors) = errors {
                    report_file_log_drops(errors, previously_sampled);
                }
            }
        }
    }
}

impl Write for ActiveFileRollingWriteGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut inner = self.inner.lock();
        inner.ensure_ready()?;
        if let Some(file) = inner.file.as_mut() {
            file.write(buf)
        } else {
            Err(io::Error::other("log writer is unavailable"))
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut inner = self.inner.lock();
        if let Some(file) = inner.file.as_mut() {
            file.flush()
        } else {
            Ok(())
        }
    }
}

impl ActiveFileRollingWriterInner {
    fn ensure_ready(&mut self) -> io::Result<()> {
        let now = chrono::Local::now();
        if self.mode == LogRotationMode::Never {
            if self.file.is_none() {
                self.file = Some(self.open_active_file()?);
            }
            return Ok(());
        }

        let next_period = self.mode.period_key(now).unwrap_or_default();
        let needs_rotate = self.current_period.as_deref() != Some(next_period.as_str());
        if needs_rotate {
            self.rotate(next_period)?;
        } else if self.file.is_none() {
            self.file = Some(self.open_active_file()?);
        }
        Ok(())
    }

    fn rotate(&mut self, next_period: String) -> io::Result<()> {
        if let Some(mut old_file) = self.file.take() {
            old_file.flush()?;
        }

        if let Some(ref old_period) = self.current_period
            && self.base_path.exists()
        {
            let archived = self.next_archive_path(old_period);
            fs::rename(&self.base_path, archived)?;
        }

        self.file = Some(self.open_active_file()?);
        self.current_period = Some(next_period);
        Ok(())
    }

    fn open_active_file(&self) -> io::Result<File> {
        if let Some(parent) = self.base_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.base_path)
    }

    fn next_archive_path(&self, period: &str) -> PathBuf {
        let parent = self.base_path.parent().unwrap_or_else(|| Path::new("."));
        let base_name = self
            .base_path
            .file_name()
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_else(|| String::from("rustpbx.log"));

        let mut candidate = parent.join(format!("{}.{}", base_name, period));
        if !candidate.exists() {
            return candidate;
        }

        for idx in 1..=4096 {
            candidate = parent.join(format!("{}.{}.{}", base_name, period, idx));
            if !candidate.exists() {
                return candidate;
            }
        }

        parent.join(format!("{}.{}.{}", base_name, period, 4097))
    }
}

#[derive(Parser, Debug)]
#[command(
    author,
    version = version::get_short_version(),
    about = "A versatile SIP PBX server implemented in Rust",
    long_about = version::get_version_info()
)]
struct Cli {
    /// Path to the configuration file
    #[clap(
        long,
        global = true,
        help = "Path to the configuration file (TOML format)"
    )]
    conf: Option<String>,
    #[clap(
        long,
        global = true,
        help = "Tokio console server address, e.g. /tmp/tokio-console or 127.0.0.1:5556"
    )]
    tokio_console: Option<String>,
    #[cfg(feature = "console")]
    #[clap(
        long,
        global = true,
        requires = "super_password",
        help = "Create or update a console super user before starting the server"
    )]
    super_username: Option<String>,
    #[cfg(feature = "console")]
    #[clap(
        long,
        global = true,
        requires = "super_username",
        help = "Password for the console super user"
    )]
    super_password: Option<String>,
    #[cfg(feature = "console")]
    #[clap(
        long,
        global = true,
        requires = "super_username",
        help = "Email for the console super user (defaults to username@localhost)"
    )]
    super_email: Option<String>,
    #[clap(
        long,
        global = true,
        help = "Skip running database migrations on startup"
    )]
    skip_migrate: bool,
    #[clap(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Validate configuration and exit without starting the server
    CheckConfig,
    /// Dump database DDL schema to stdout
    Dump {
        /// Database URL (overrides the config's database_url)
        #[clap(short, long)]
        database_url: Option<String>,
    },
}

fn main() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");
    sqlx::any::install_default_drivers();

    dotenv().ok();
    let cli = Cli::parse();

    let config_path = cli.conf.clone();
    let config = if let Some(ref path) = config_path {
        println!("Loading config from: {}", path);
        Config::load(path).expect("Failed to load config")
    } else {
        println!("Loading default config");
        Config::default()
    };

    // ---- Handle one-shot commands before starting the server ----------------
    if let Some(Commands::Dump { database_url }) = &cli.command {
        let rt = tokio::runtime::Runtime::new()?;
        // `database_url` may be stored encrypted: resolve it through the
        // decrypting async loader inside the runtime this command owns.
        rt.block_on(async {
            let url = match database_url {
                Some(url) => url.clone(),
                None => match config_path.as_deref() {
                    Some(path) => Config::load_async(path).await?.database_url.clone(),
                    None => config.database_url.clone(),
                },
            };
            dump_ddl(&url).await
        })?;
        return Ok(());
    }

    println!("Start at {}", Utc::now());
    println!("{}", version::get_version_info());

    // Node identity must be fixed before any cluster/CC code runs — it keys
    // CC presence ownership, cluster_sync dedup, the monitor merge, and the
    // log_search/callrecord "node" fields. With `[cluster].peers` configured
    // it resolves to this node's peer entry ("addr:sip_port"), identical to
    // `cluster_self_addr` and to the node string other peers report.
    rustpbx::utils::init_instance_identity(&config);

    // ---- Dual tokio runtime setup -----------------------------------------
    // SIP runtime: few threads (signalling is lightweight).
    // Media runtime: the rest of the cores — dedicated worker threads so that
    // heavy RTP forwarding does not starve SIP timer/transaction tasks.
    let sip_workers = config.proxy.sip_worker_threads.max(1);
    let media_workers = config.proxy.media_worker_threads.max(1);
    let rwi_webhook_workers = config.proxy.rwi_webhook_worker_threads.max(1);

    println!(
        "SIP workers={} Media workers={} Recorder workers={} RWI webhook workers={}",
        sip_workers, media_workers, media_workers, rwi_webhook_workers
    );

    let media_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(media_workers)
        .thread_name("media-worker")
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("Failed to build media runtime: {}", e))?;
    rustpbx::utils::set_media_runtime(media_runtime.handle().clone());
    let recorder_runtime = rustpbx::media::media_recorder::RecorderRuntime::start(media_workers)
        .map_err(|e| anyhow::anyhow!("Failed to build recorder runtime: {}", e))?;

    let rwi_webhook_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(rwi_webhook_workers)
        .thread_name("rwi-webhook")
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("Failed to build RWI webhook runtime: {}", e))?;
    rustpbx::utils::set_rwi_webhook_runtime(rwi_webhook_runtime.handle().clone());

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
        // Everything that follows is the original async main body,
        // running inside the SIP-dedicated runtime.
        // One-shot commands below need decrypted values (an encrypted
        // `database_url` cannot connect or validate): reload through the
        // async loader now that a runtime exists.
        let config = if cli.command.is_some() || cli.super_username.is_some() {
            match config_path.as_deref() {
                Some(path) => match Config::load_async(path).await {
                    Ok(cfg) => cfg,
                    Err(err) => {
                        eprintln!("Failed to load configuration '{}': {err}", path);
                        std::process::exit(1);
                    }
                },
                None => config,
            }
        } else {
            config
        };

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

        let db = rustpbx::models::create_db(&config.database_url, Some(&config.database_pool))
            .await
            .expect("Failed to create or connect to database");

        rustpbx::models::user::Model::upsert_super_user(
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

    let tokio_console_enabled = cli.tokio_console.is_some()
        || std::env::var_os("TOKIO_CONSOLE").is_some()
        || std::env::var_os("TOKIO_CONSOLE_BIND").is_some();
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
                    builder.server_addr(ServerAddr::Unix(PathBuf::from("/tmp/tokio-console")))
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
    let untracked_layer = rustpbx::untracked_tasks::UntrackedTaskLayer::default();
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
    let mut previously_sampled_log_drops = 0;

    // Route panics (including tokio worker threads) into tracing while keeping
    // the default stderr output. Must be installed after the subscriber is set.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        prev_hook(info);
        tracing_panic::panic_hook(info);
    }));

    // The sync Config::load above cannot decrypt [cipher.http] values (no
    // async runtime yet): its values would boot as envelope strings and
    // break TURN credential minting, S3/sipflow uploads and console session
    // signing until the first reload. The server loop must therefore go
    // through Config::load_async on EVERY boot, including the first one;
    // the sync config only served the one-shot CLI commands and the
    // pre-loop setup above (identity, worker counts, logging, database).
    let mut cached_config = None;
    let mut next_config_path = config_path.clone();
    let mut retry_count = 0;
    let max_retries = 10;
    let retry_interval = Duration::from_secs(5);
    // Effective `[cipher.http]` of the running app; drives the reload
    // transition policy below.
    let mut active_cipher_section: Option<rustpbx_crypto::http::CipherHttpConfig> = None;

    loop {
        let mut config = if let Some(cfg) = cached_config.take() {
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

        // Cipher reload policy: every boot (including a reload boot) rebuilds
        // the app, and the rebuilt app owns a fresh cipher runtime built from
        // this config — enabling/retargeting is adopted simply by loading the
        // new section. Disabling a running cipher is refused by restoring the
        // previous section into the config: identity decoding would orphan
        // every stored envelope (one-way door, restart instead).
        let new_cipher_section = config.cipher.as_ref().and_then(|c| c.http.clone());
        if rustpbx_crypto::reload::reload_decision(
            active_cipher_section.as_ref(),
            new_cipher_section.as_ref(),
        ) == rustpbx_crypto::reload::ReloadDecision::Retain
        {
            tracing::error!(
                "[cipher.http] cannot be disabled via reload; \
                 keeping the previous cipher (restart required to disable)"
            );
            // Keep the freshly loaded masking / marker rules; only the
            // http endpoint is pinned to the previously effective one.
            config.cipher = rustpbx::config::CipherConfig::retaining_active_http(
                active_cipher_section.as_ref(),
                config.cipher.take(),
            );
        } else {
            active_cipher_section = new_cipher_section;
        }

        let mut state_builder = AppStateBuilder::new()
            .with_config(config.clone())
            .with_config_metadata(next_config_path.clone(), Utc::now());
        if cli.skip_migrate {
            state_builder = state_builder.with_skip_migrate();
        }

        let (app_reload_requested, app_config_path) = {
            let state = match state_builder.build().await {
                Ok(state) => state,
                Err(err) => {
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

            // Auto-create demo superuser when demo_mode is enabled
            if state.config().demo_mode {
                let db = state.db();
                if let Err(e) = rustpbx::models::user::Model::upsert_super_user(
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
                rustpbx::shutdown::enter_maintenance();
                info!(
                    "booting in drain mode ([graceful_shutdown].enabled_at_startup = true): \
                     new calls rejected (REGISTER/CANCEL pass), WS upgrades refused until restart"
                );
            }

            info!("starting rustpbx on {}", state.config().http_addr);
            let router = create_router(state.clone());
            let mut app_future = Box::pin(await_app_with_file_log_reporting(
                rustpbx::app::run(state.clone(), router),
                file_log_errors.as_ref(),
                &mut file_log_tick,
                &mut previously_sampled_log_drops,
            ));

            #[cfg(unix)]
            let mut sigterm_stream = {
                use tokio::signal::unix::{SignalKind, signal};
                signal(SignalKind::terminate()).expect("failed to install signal handler")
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
                        finish_signal_drain(drain_and_stop(&state), app_future).await;
                    }
                    _ = sigterm_stream.recv() => {
                        info!("received SIGTERM, initiating graceful drain");
                        finish_signal_drain(drain_and_stop(&state), app_future).await;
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
                        finish_signal_drain(drain_and_stop(&state), app_future).await;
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
                    let mut t: Vec<(String, u16)> = ports.iter().map(|p| (bind_ip.clone(), *p)).collect();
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
                if wait_start.elapsed() > std::time::Duration::from_secs(120) {
                    warn!(
                        "reload: SIP ports {:?} still bound after 120s; rebuilding anyway",
                        ports
                    );
                    break;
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
    })?; // end of sip_runtime.block_on

    drop(sip_runtime);

    eprintln!("Shutting down media runtime ...");
    media_runtime.shutdown_timeout(std::time::Duration::from_secs(10));
    if !recorder_runtime.shutdown(std::time::Duration::from_secs(10)) {
        eprintln!("Timed out draining recording tasks during shutdown");
    }

    Ok(())
}

async fn dump_ddl(database_url: &str) -> anyhow::Result<()> {
    use sea_orm::{ConnectionTrait, Statement};

    let db = rustpbx::models::create_db(database_url, None).await?;

    // Run every compiled-in addon's migrations via the registry (no per-addon imports).
    let registry = rustpbx::addons::registry::AddonRegistry::new();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn signal_drain_allows_app_to_finish_a_call_before_timeout() {
        use rustpbx::shutdown::{DrainOutcome, wait_until_drained};

        let active = std::cell::Cell::new(true);
        let app = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            active.set(false);
        };
        let drain = wait_until_drained(|| !active.get(), Some(Duration::from_secs(5)));
        assert_eq!(finish_signal_drain(drain, app).await, DrainOutcome::Drained);
    }

    #[tokio::test(start_paused = true)]
    async fn file_log_reporting_keeps_polling_app_until_completion() {
        for logging_enabled in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let appender = ActiveFileRollingWriter::new(
                directory.path().join("main-loop.log"),
                LogRotationMode::Never,
            )
            .unwrap();
            let (writer, guard) = file_log_writer(appender);
            let errors = writer.error_counter();
            let mut tick = tokio::time::interval(Duration::from_secs(15));
            let mut previously_sampled = 0;
            let started = tokio::time::Instant::now();
            let result = await_app_with_file_log_reporting(
                async {
                    tokio::time::sleep(Duration::from_secs(46)).await;
                    Err::<(), _>("app exit result")
                },
                logging_enabled.then_some(&errors),
                &mut tick,
                &mut previously_sampled,
            )
            .await;
            assert_eq!(result, Err("app exit result"));
            assert_eq!(started.elapsed(), Duration::from_secs(46));
            drop(writer);
            drop(guard);
        }
    }

    #[test]
    fn file_log_queue_saturation_keeps_runtime_responsive_and_counts_drops() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("saturated.log");
        let appender = ActiveFileRollingWriter::new(&path, LogRotationMode::Never).unwrap();
        let inner = appender.inner.clone();
        let blocked = inner.lock();
        let (mut writer, guard) = file_log_writer(appender);
        let errors = writer.error_counter();
        let count = tracing_appender::non_blocking::DEFAULT_BUFFERED_LINES_LIMIT + 1000;
        let (heartbeat_tx, heartbeat_rx) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let logging = tokio::spawn(async move {
                    for index in 0..count {
                        writer
                            .write_all(
                                format!(
                                    "session_id=queue-test-session event={index} content=complete\n"
                                )
                                .as_bytes(),
                            )
                            .unwrap();
                    }
                });
                tokio::time::sleep(Duration::from_millis(10)).await;
                heartbeat_tx.send(()).unwrap();
                logging.await.unwrap();
            });
        });
        let responsive = heartbeat_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        drop(blocked);
        producer.join().unwrap();
        drop(guard);
        assert!(
            responsive,
            "log queue saturation must not stall the Tokio runtime"
        );
        let dropped = errors.dropped_lines();
        assert!(
            dropped > 0,
            "saturation must be counted rather than blocking"
        );
        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = content.lines().collect();
        assert_eq!(
            lines.len() + dropped,
            count,
            "every record must be written or counted as dropped"
        );
        let mut previous = None;
        for line in lines {
            let index: usize = line
                .split("event=")
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap();
            assert!(previous.is_none_or(|last| index > last));
            previous = Some(index);
            assert_eq!(
                line,
                format!("session_id=queue-test-session event={index} content=complete")
            );
        }

        let report_path = directory.path().join("overflow-report.log");
        let report_file = File::create(&report_path).unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || report_file.try_clone().unwrap())
            .finish();
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        tracing::subscriber::with_default(subscriber, || {
            metrics::with_local_recorder(&recorder, || {
                let mut previously_sampled = 0;
                report_file_log_drops(&errors, &mut previously_sampled);
                report_file_log_drops(&errors, &mut previously_sampled);
            });
        });
        let reports = fs::read_to_string(report_path).unwrap();
        assert_eq!(
            reports.lines().count(),
            1,
            "unchanged totals must not repeat warnings"
        );
        assert!(reports.contains("logging.file_queue_overflow"));
        assert!(reports.contains(&format!("dropped_lines={dropped}")));
        assert!(reports.contains(&format!("dropped_lines_total={dropped}")));
        let values = snapshotter.snapshot().into_vec();
        let (_, _, _, value) = values
            .iter()
            .find(|(key, _, _, _)| key.key().name() == "rustpbx_file_log_dropped_lines_total")
            .expect("dropped records must be visible to the metrics recorder");
        assert_eq!(
            value,
            &metrics_util::debugging::DebugValue::Counter(dropped as u64)
        );
    }

    #[test]
    fn file_log_queue_flushes_complete_records_without_overload() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("normal.log");
        let appender = ActiveFileRollingWriter::new(&path, LogRotationMode::Never).unwrap();
        let inner = appender.inner.clone();
        let blocked = inner.lock();
        let (mut writer, guard) = file_log_writer(appender);
        let errors = writer.error_counter();
        let mut expected = String::new();
        for index in 0..100 {
            let record = format!("session_id=normal-test-session event={index} content=complete\n");
            writer.write_all(record.as_bytes()).unwrap();
            expected.push_str(&record);
        }
        assert_eq!(errors.dropped_lines(), 0);
        drop(blocked);
        drop(writer);
        drop(guard);
        assert_eq!(fs::read_to_string(path).unwrap(), expected);
    }
}
