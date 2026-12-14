//! Runtime log-level control.
//!
//! One builder ([`filter_for`]) produces the filter both at start-up and on
//! every later change, so a level means the same thing wherever it is
//! applied: the operator's directives first, then the default suppression of
//! noisy third-party crates for every target the directives did not name. A
//! target the operator named is left alone — a later directive would
//! override their explicit per-target level.
//!
//! Two kinds of level are kept apart:
//!
//! - the **configured** level — what the configuration (or `RUST_LOG`) asks
//!   for;
//! - a **temporary** level — raised for a diagnostic session and restored to
//!   the configured level after a while, unless another change superseded it.

use chrono::{DateTime, Utc};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tracing::Subscriber;
use tracing_subscriber::{EnvFilter, Layer};

type SharedFilter = Arc<parking_lot::Mutex<EnvFilter>>;

/// Crates whose logs are noise at the configured level.
const NOISY_TARGETS: [&str; 5] = ["hyper_util", "rustls", "sqlx", "rsipstack", "reqwest"];
/// `rustrtc` is pinned to `info` rather than `warn`: its DEBUG lifecycle noise
/// is silenced while its INFO media milestones (first inbound RTP/RTCP,
/// both-directions confirmed) still surface.
const RTP_TARGET: &str = "rustrtc";

/// The directives a configuration without `log_level` starts with.
pub const DEFAULT_DIRECTIVES: &str = "info";

/// A [`Layer`] that delegates to an [`EnvFilter`] which can be swapped at
/// runtime via [`FilterHandle`]. Implements `Layer<S>` for *any* subscriber
/// `S`, so it can be placed anywhere in a layered subscriber stack.
pub struct ReloadableFilterLayer {
    inner: SharedFilter,
}

/// Handle for modifying the filter inside a [`ReloadableFilterLayer`] at
/// runtime without restarting the subscriber.
#[derive(Clone)]
pub struct FilterHandle {
    inner: SharedFilter,
}

impl ReloadableFilterLayer {
    pub fn new(filter: EnvFilter) -> (Self, FilterHandle) {
        let inner = Arc::new(parking_lot::Mutex::new(filter));
        (
            ReloadableFilterLayer {
                inner: inner.clone(),
            },
            FilterHandle { inner },
        )
    }
}

impl FilterHandle {
    pub fn modify(&self, f: impl FnOnce(&mut EnvFilter)) {
        let mut guard = self.inner.lock();
        f(&mut *guard);
        // Cache rebuilding re-enters this layer; release the filter lock first.
        drop(guard);
        tracing::callsite::rebuild_interest_cache();
    }
}

impl<S> Layer<S> for ReloadableFilterLayer
where
    S: Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn enabled(
        &self,
        metadata: &tracing::Metadata<'_>,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        self.inner.lock().enabled(metadata, ctx)
    }
}

/// A log level: the filter directives, and whether the default suppression of
/// noisy third-party crates is layered on top of the targets they did not
/// name. The suppression is off only for an explicit `RUST_LOG` override at
/// start-up, whose author is assumed to mean exactly what they wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LevelSpec {
    /// `EnvFilter` directives, e.g. `"info"` or `"debug,sqlx=warn"`.
    pub directives: String,
    pub suppress_unnamed: bool,
}

impl LevelSpec {
    /// The level a configuration asks for (`None` = the default directives).
    pub fn configured(directives: Option<&str>) -> Self {
        Self {
            directives: directives.unwrap_or(DEFAULT_DIRECTIVES).to_string(),
            suppress_unnamed: true,
        }
    }

    /// Raw directives without adding default noisy-crate suppressions (used
    /// for an explicit `RUST_LOG` environment override at start-up).
    pub fn raw(directives: impl Into<String>) -> Self {
        Self {
            directives: directives.into(),
            suppress_unnamed: false,
        }
    }
}

/// Runtime snapshot of the active and configured log levels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogLevelStatus {
    /// Filter directives currently in force.
    pub active: String,
    /// Configured directives (what a temporary override reverts to).
    pub configured: String,
    /// `true` while a temporary override is in force.
    pub temporary: bool,
    /// When the temporary override reverts automatically (RFC 3339), if active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

fn normalize_directives(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Returns `true` if `directives` already names `target` (either directly or as
/// a module prefix like `rustrtc::peer_connection`).
fn directives_name_target(directives: &str, target: &str) -> bool {
    directives.split(',').any(|part| {
        let head = part.trim().split(['=', '[']).next().unwrap_or("").trim();
        head == target
            || head
                .strip_prefix(target)
                .is_some_and(|rest| rest.starts_with("::"))
    })
}

/// Build the filter for a level. Empty or invalid directives are an error.
pub fn filter_for(spec: &LevelSpec) -> Result<EnvFilter, String> {
    let trimmed = spec.directives.trim();
    if trimmed.is_empty() {
        return Err("Invalid log level: must not be empty".to_string());
    }
    let mut filter: EnvFilter = trimmed
        .parse()
        .map_err(|e| format!("Invalid log level: {e}"))?;
    if spec.suppress_unnamed {
        for target in NOISY_TARGETS {
            if !directives_name_target(trimmed, target)
                && let Ok(directive) = format!("{target}=warn").parse()
            {
                filter = filter.add_directive(directive);
            }
        }
        if !directives_name_target(trimmed, RTP_TARGET)
            && let Ok(directive) = format!("{RTP_TARGET}=info").parse()
        {
            filter = filter.add_directive(directive);
        }
    }
    Ok(filter)
}

/// Check that a level's directives are valid, without applying them.
pub fn validate_level(level: &str) -> Result<(), String> {
    filter_for(&LevelSpec::configured(Some(level))).map(|_| ())
}

/// Build the start-up `(LevelSpec, EnvFilter)` pair, honoring `RUST_LOG` when
/// set and valid, and otherwise falling back to `config_level` (or `"info"`).
/// Invalid `config_level` values warn to stderr and fall back to the default
/// so a typo in the file never prevents startup.
pub fn startup_filter(config_level: Option<&str>) -> (LevelSpec, EnvFilter) {
    if let Ok(raw) = std::env::var(EnvFilter::DEFAULT_ENV)
        && let Some(trimmed) = normalize_directives(Some(&raw))
    {
        let spec = LevelSpec::raw(trimmed);
        if let Ok(filter) = filter_for(&spec) {
            return (spec, filter);
        }
    }

    let normalized = normalize_directives(config_level);
    let spec = LevelSpec::configured(normalized.as_deref());
    match filter_for(&spec) {
        Ok(filter) => (spec, filter),
        Err(err) => {
            eprintln!(
                "Warning: invalid log_level '{}': {}; falling back to '{}'",
                spec.directives, err, DEFAULT_DIRECTIVES
            );
            let fallback = LevelSpec::configured(None);
            let filter = filter_for(&fallback).expect("default log directives are valid");
            (fallback, filter)
        }
    }
}

struct LogLevelState {
    persistent: LevelSpec,
    /// Last normalized `config.log_level` observed from the configuration file.
    file_log_level: Option<String>,
    /// Active temporary override, if any (`None` = `persistent` is in force).
    current: Option<LevelSpec>,
    expires_at: Option<DateTime<Utc>>,
    /// Bumped on every transition so a racing revert timer knows it was superseded.
    generation: u64,
    /// Handle to cancel the pending temporary auto-revert task immediately.
    revert_abort: Option<tokio::task::AbortHandle>,
}

impl LogLevelState {
    fn new() -> Self {
        Self {
            persistent: LevelSpec::configured(None),
            file_log_level: None,
            current: None,
            expires_at: None,
            generation: 0,
            revert_abort: None,
        }
    }

    fn cancel_revert(&mut self) {
        if let Some(abort) = self.revert_abort.take() {
            abort.abort();
        }
    }

    fn status(&self) -> LogLevelStatus {
        let active = self
            .current
            .as_ref()
            .unwrap_or(&self.persistent)
            .directives
            .clone();
        LogLevelStatus {
            active,
            configured: self.persistent.directives.clone(),
            temporary: self.current.is_some(),
            expires_at: self.expires_at.map(|ts| ts.to_rfc3339()),
        }
    }
}

// Infrastructure static: process-wide tracing subscriber filter handle.
static LOG_FILTER_HANDLE: parking_lot::Mutex<Option<FilterHandle>> = parking_lot::Mutex::new(None);
// Infrastructure static: process-wide log-level state & auto-revert timer slot.
static LOG_LEVEL_STATE: std::sync::OnceLock<parking_lot::Mutex<LogLevelState>> =
    std::sync::OnceLock::new();

fn state() -> &'static parking_lot::Mutex<LogLevelState> {
    LOG_LEVEL_STATE.get_or_init(|| parking_lot::Mutex::new(LogLevelState::new()))
}

fn current_handle() -> Result<FilterHandle, String> {
    LOG_FILTER_HANDLE
        .lock()
        .clone()
        .ok_or_else(|| "log filter handle not initialized".to_string())
}

pub fn set_log_filter_handle(handle: FilterHandle) {
    *LOG_FILTER_HANDLE.lock() = Some(handle);
}

/// Record the start-up level and the file's `log_level` without re-applying
/// the filter (already installed on the subscriber).
pub fn init_level_state(initial_spec: LevelSpec, config_log_level: Option<&str>) {
    let mut guard = state().lock();
    guard.cancel_revert();
    guard.generation = guard.generation.wrapping_add(1);
    guard.persistent = initial_spec;
    guard.file_log_level = normalize_directives(config_log_level);
    guard.current = None;
    guard.expires_at = None;
}

pub fn persistent_level() -> LevelSpec {
    state().lock().persistent.clone()
}

/// The level in force right now.
pub fn current_level() -> LevelSpec {
    let guard = state().lock();
    guard
        .current
        .clone()
        .unwrap_or_else(|| guard.persistent.clone())
}

/// `true` while a temporary level is in force.
pub fn temporary_level_active() -> bool {
    state().lock().current.is_some()
}

/// Snapshot of the active and configured log levels.
pub fn status() -> LogLevelStatus {
    state().lock().status()
}

/// `true` once the tracing subscriber's reloadable filter handle has been
/// installed (false in unit tests that do not initialize the global subscriber).
pub fn is_initialized() -> bool {
    LOG_FILTER_HANDLE.lock().is_some()
}

/// Apply a runtime log level and remember it as the persistent level that any
/// temporary override reverts to. Ends any active temporary override.
pub fn apply_log_level(level: &str) -> Result<(), String> {
    let trimmed = level.trim();
    let spec = LevelSpec::configured(Some(trimmed));
    let filter = filter_for(&spec)?;
    let handle = current_handle()?;
    handle.modify(|f| *f = filter);
    let mut guard = state().lock();
    guard.cancel_revert();
    guard.generation = guard.generation.wrapping_add(1);
    guard.persistent = spec;
    guard.current = None;
    guard.expires_at = None;
    Ok(())
}

/// Synchronize the live log level with `config.log_level` read from disk.
///
/// - Validates non-empty directives fail-closed before changing state.
/// - Returns `Ok(false)` without touching the live filter when `config.log_level`
///   has not changed since the last load — preserving both a start-up `RUST_LOG`
///   override and any active temporary diagnostic level.
/// - Returns `Ok(true)` when `config.log_level` changed and the live filter
///   handle was updated (or `Ok(false)` when no filter handle is installed,
///   e.g. in unit tests).
pub fn sync_configured_log_level(config_level: Option<&str>) -> Result<bool, String> {
    let normalized = normalize_directives(config_level);
    let spec = LevelSpec::configured(normalized.as_deref());
    let filter = filter_for(&spec)?;

    let changed = {
        let guard = state().lock();
        guard.file_log_level != normalized
    };
    if !changed {
        return Ok(false);
    }

    let handle = LOG_FILTER_HANDLE.lock().clone();
    if let Some(handle) = handle {
        handle.modify(|f| *f = filter);
        let mut guard = state().lock();
        guard.cancel_revert();
        guard.generation = guard.generation.wrapping_add(1);
        guard.persistent = spec;
        guard.file_log_level = normalized;
        guard.current = None;
        guard.expires_at = None;
        Ok(true)
    } else {
        let mut guard = state().lock();
        guard.cancel_revert();
        guard.generation = guard.generation.wrapping_add(1);
        guard.persistent = spec;
        guard.file_log_level = normalized;
        guard.current = None;
        guard.expires_at = None;
        Ok(false)
    }
}

fn revert_if_generation(expected_generation: u64) {
    let persistent = {
        let mut guard = state().lock();
        if guard.generation != expected_generation {
            return;
        }
        guard.revert_abort = None;
        guard.persistent.clone()
    };

    let filter = match filter_for(&persistent) {
        Ok(f) => f,
        Err(error) => {
            tracing::warn!(%error, "temporary log level could not be reverted");
            return;
        }
    };
    let handle = match current_handle() {
        Ok(h) => h,
        Err(error) => {
            tracing::warn!(%error, "temporary log level could not be reverted");
            return;
        }
    };

    // Re-check generation after preparing filter/handle so we never overwrite a
    // concurrent change that landed in the gap.
    let should_apply = {
        let mut guard = state().lock();
        if guard.generation != expected_generation {
            false
        } else {
            guard.generation = guard.generation.wrapping_add(1);
            guard.current = None;
            guard.expires_at = None;
            true
        }
    };

    if should_apply {
        handle.modify(|f| *f = filter);
        tracing::info!(
            level = %persistent.directives,
            "Temporary log level expired; restored configured level"
        );
    }
}

/// Raise — or lower — the level for a while. After `revert_after` the
/// configured level is restored, unless another change superseded it in the
/// meantime.
pub fn apply_temporary_log_level(
    level: &str,
    revert_after: Duration,
) -> Result<LogLevelStatus, String> {
    if revert_after.is_zero() {
        return Err("revert duration must be greater than zero".to_string());
    }
    let trimmed = level.trim();
    let spec = LevelSpec::configured(Some(trimmed));
    let filter = filter_for(&spec)?;
    let handle = current_handle()?;
    let expires_at = Utc::now()
        + chrono::Duration::from_std(revert_after)
            .map_err(|_| "revert duration out of range".to_string())?;

    let (generation, snapshot) = {
        let mut guard = state().lock();
        guard.cancel_revert();
        guard.generation = guard.generation.wrapping_add(1);
        let generation = guard.generation;
        guard.current = Some(spec);
        guard.expires_at = Some(expires_at);
        (generation, guard.status())
    };

    handle.modify(|f| *f = filter);

    let join = crate::utils::spawn(async move {
        tokio::time::sleep(revert_after).await;
        revert_if_generation(generation);
    });
    let abort = join.abort_handle();

    let mut guard = state().lock();
    if guard.generation == generation {
        guard.revert_abort = Some(abort);
    } else {
        abort.abort();
    }

    Ok(snapshot)
}

/// End a temporary level now and restore the configured level.
pub fn restore_persistent_level() -> Result<LogLevelStatus, String> {
    let persistent = persistent_level();
    let filter = filter_for(&persistent)?;
    let handle = current_handle()?;
    handle.modify(|f| *f = filter);
    let mut guard = state().lock();
    guard.cancel_revert();
    guard.generation = guard.generation.wrapping_add(1);
    guard.current = None;
    guard.expires_at = None;
    Ok(guard.status())
}

/// Keep the directives currently in force and update their revert timer:
/// `Some(duration)` re-arms (or starts) an auto-revert to the configured level;
/// `None` drops the timer and promotes the current level to persistent.
pub fn retime_level_in_force(revert_after: Option<Duration>) -> Result<LogLevelStatus, String> {
    let active = current_level();
    match revert_after {
        Some(duration) => apply_temporary_log_level(&active.directives, duration),
        None => {
            apply_log_level(&active.directives)?;
            Ok(status())
        }
    }
}

#[cfg(test)]
pub(crate) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) struct TestLogFilterGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev_handle: Option<FilterHandle>,
    prev_persistent: LevelSpec,
    prev_file_log_level: Option<String>,
}

#[cfg(test)]
impl TestLogFilterGuard {
    /// Install a fresh `ReloadableFilterLayer` for the duration of a test,
    /// serialized against other tests that touch the process-wide handle, and
    /// restore the previous handle and state on drop.
    pub(crate) fn install(initial: LevelSpec, file_log_level: Option<&str>) -> (Self, ReloadableFilterLayer) {
        let lock = test_lock();
        let filter = filter_for(&initial).expect("valid test initial filter");
        let (layer, handle) = ReloadableFilterLayer::new(filter);
        let prev_handle = LOG_FILTER_HANDLE.lock().replace(handle);
        let (prev_persistent, prev_file_log_level) = {
            let mut guard = state().lock();
            guard.cancel_revert();
            let prev = (guard.persistent.clone(), guard.file_log_level.clone());
            guard.generation = guard.generation.wrapping_add(1);
            guard.persistent = initial;
            guard.file_log_level = normalize_directives(file_log_level);
            guard.current = None;
            guard.expires_at = None;
            prev
        };
        (
            Self {
                _lock: lock,
                prev_handle,
                prev_persistent,
                prev_file_log_level,
            },
            layer,
        )
    }
}

#[cfg(test)]
impl Drop for TestLogFilterGuard {
    fn drop(&mut self) {
        *LOG_FILTER_HANDLE.lock() = self.prev_handle.take();
        let mut guard = state().lock();
        guard.cancel_revert();
        guard.generation = guard.generation.wrapping_add(1);
        guard.persistent = self.prev_persistent.clone();
        guard.file_log_level = self.prev_file_log_level.clone();
        guard.current = None;
        guard.expires_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Write};
    use tracing_subscriber::prelude::*;

    #[derive(Clone)]
    struct LogBuffer(Arc<parking_lot::Mutex<Vec<u8>>>);

    impl LogBuffer {
        fn new() -> Self {
            Self(Arc::new(parking_lot::Mutex::new(Vec::new())))
        }
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().clone()).unwrap()
        }
        fn clear(&self) {
            self.0.lock().clear();
        }
    }

    impl Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn media_diagnostic() {
        tracing::debug!(target: "rustrtc::peer_connection", "media handshake diagnostic");
    }

    fn rustrtc_root_debug() {
        tracing::debug!(target: "rustrtc", "rustrtc root debug");
    }

    fn rsipstack_debug() {
        tracing::debug!(target: "rsipstack::transport", "sip wire noise");
    }

    fn reqwest_debug() {
        tracing::debug!(target: "reqwest::connect", "http client noise");
    }

    fn sqlx_debug() {
        tracing::debug!(target: "sqlx::query", "sqlx query trace");
    }

    fn app_debug() {
        tracing::debug!(target: "rustpbx::proxy", "proxy debug line");
    }

    fn build_subscriber(
        layer: ReloadableFilterLayer,
        output: &LogBuffer,
    ) -> impl tracing::Subscriber + Send + Sync {
        let writer = output.clone();
        tracing_subscriber::registry().with(layer).with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .without_time()
                .with_writer(move || writer.clone()),
        )
    }

    #[test]
    fn log_level_reload_enables_and_disables_an_existing_diagnostic_callsite() {
        let (_guard, layer) = TestLogFilterGuard::install(LevelSpec::configured(None), None);
        let output = LogBuffer::new();
        let subscriber = build_subscriber(layer, &output);
        tracing::subscriber::with_default(subscriber, || {
            media_diagnostic();
            assert!(output.text().is_empty());
            apply_log_level("info,rustrtc::peer_connection=debug").unwrap();
            media_diagnostic();
            let enabled = output.text();
            assert!(enabled.contains("media handshake diagnostic"), "{enabled}");
            apply_log_level("info").unwrap();
            media_diagnostic();
            assert_eq!(output.text(), enabled);
        });
    }

    #[test]
    fn hot_reload_matches_startup_suppression_and_respects_named_targets() {
        let (_guard, layer) = TestLogFilterGuard::install(LevelSpec::configured(None), None);
        let output = LogBuffer::new();
        let subscriber = build_subscriber(layer, &output);
        tracing::subscriber::with_default(subscriber, || {
            // Raising to `debug` enables app debug while suppressing all 5 noisy
            // third-party crates (including rsipstack & reqwest) and pinning rustrtc=info.
            apply_log_level("debug").unwrap();
            app_debug();
            rsipstack_debug();
            reqwest_debug();
            sqlx_debug();
            rustrtc_root_debug();
            let text = output.text();
            assert!(text.contains("proxy debug line"), "{text}");
            assert!(!text.contains("sip wire noise"), "{text}");
            assert!(!text.contains("http client noise"), "{text}");
            assert!(!text.contains("sqlx query trace"), "{text}");
            assert!(!text.contains("rustrtc root debug"), "{text}");

            // Explicitly naming `rustrtc=debug` or `sqlx=debug` must NOT be
            // overwritten by the default suppressions.
            output.clear();
            apply_log_level("info,rustrtc=debug,sqlx=debug").unwrap();
            rustrtc_root_debug();
            sqlx_debug();
            rsipstack_debug();
            let text = output.text();
            assert!(text.contains("rustrtc root debug"), "{text}");
            assert!(text.contains("sqlx query trace"), "{text}");
            assert!(!text.contains("sip wire noise"), "{text}");
        });
    }

    #[test]
    fn empty_and_invalid_levels_are_rejected_without_changing_active_level() {
        let (_guard, layer) = TestLogFilterGuard::install(LevelSpec::configured(None), None);
        let output = LogBuffer::new();
        let subscriber = build_subscriber(layer, &output);
        tracing::subscriber::with_default(subscriber, || {
            apply_log_level("debug").unwrap();
            assert!(apply_log_level("").is_err());
            assert!(apply_log_level("   ").is_err());
            assert!(validate_level("info,foo[unclosed").is_err());
            assert_eq!(current_level().directives, "debug");
            app_debug();
            assert!(output.text().contains("proxy debug line"));
        });
    }

    #[test]
    fn sync_from_config_skips_unchanged_and_preserves_rust_log_or_temporary_level() {
        // Start with raw RUST_LOG="debug" while config.toml has log_level = None.
        let (_guard, _layer) = TestLogFilterGuard::install(LevelSpec::raw("debug"), None);
        assert_eq!(persistent_level(), LevelSpec::raw("debug"));

        // Reloading config.toml where log_level is still None leaves RUST_LOG untouched.
        assert_eq!(sync_configured_log_level(None).unwrap(), false);
        assert_eq!(persistent_level(), LevelSpec::raw("debug"));

        // Changing config.toml to log_level = Some("warn") takes effect.
        assert_eq!(sync_configured_log_level(Some("warn")).unwrap(), true);
        assert_eq!(persistent_level(), LevelSpec::configured(Some("warn")));

        // Clearing config.toml back to None restores default "info".
        assert_eq!(sync_configured_log_level(None).unwrap(), true);
        assert_eq!(persistent_level(), LevelSpec::configured(None));
    }

    #[tokio::test]
    async fn temporary_level_reverts_automatically_and_can_be_superseded_or_restored() {
        let (_guard, layer) = TestLogFilterGuard::install(LevelSpec::configured(None), None);
        let output = LogBuffer::new();
        let subscriber = build_subscriber(layer, &output);
        let _sub_guard = tracing::subscriber::set_default(subscriber);

        // 1. Temporary level enables debug, then auto-reverts to configured "info".
        let st = apply_temporary_log_level("debug", Duration::from_millis(40)).unwrap();
        assert!(st.temporary);
        assert_eq!(st.active, "debug");
        assert_eq!(st.configured, "info");
        assert!(st.expires_at.is_some());

        app_debug();
        assert!(output.text().contains("proxy debug line"));

        // Poll for auto-revert using short intervals (no >=100ms sleeps).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while temporary_level_active() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "temporary log level did not auto-revert"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(status().active, "info");
        assert!(!status().temporary);
        output.clear();
        app_debug();
        assert!(output.text().is_empty());

        // 2. Manual restore ends a long temporary override immediately.
        let st = apply_temporary_log_level("debug", Duration::from_secs(300)).unwrap();
        assert!(st.temporary);
        let restored = restore_persistent_level().unwrap();
        assert!(!restored.temporary);
        assert_eq!(restored.active, "info");
        assert!(restored.expires_at.is_none());

        // 3. A newer persistent apply supersedes a pending temporary override.
        apply_temporary_log_level("trace", Duration::from_millis(40)).unwrap();
        apply_log_level("warn").unwrap();
        // Wait past the old 40ms timer to prove it does NOT revert to "info".
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(status().active, "warn");
        assert_eq!(status().configured, "warn");
        assert!(!status().temporary);

        // 4. An unrelated config reload (same file log_level) does not clobber a
        //    temporary override.
        let st = apply_temporary_log_level("debug", Duration::from_secs(300)).unwrap();
        assert!(st.temporary);
        assert_eq!(sync_configured_log_level(None).unwrap(), false);
        assert!(temporary_level_active());
        assert_eq!(status().active, "debug");
        restore_persistent_level().unwrap();
    }
}
