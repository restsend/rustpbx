//! Live `[reporting]` switch for scheduled report jobs.
//!
//! The scheduler poll loops call [`ReportingGate::is_enabled`] on every tick.
//! When the process was started with a `config.toml` path, the file is
//! re-read so toggling `reporting.enabled` takes effect without restarting
//! the node. A missing/unreadable/invalid file keeps the last known value.

use parking_lot::Mutex;

use crate::config::ReportingConfig;

#[derive(Debug, Clone, serde::Deserialize)]
struct ReportingFile {
    #[serde(default)]
    reporting: ReportingConfig,
}

#[derive(Debug)]
struct GateState {
    enabled: bool,
    last_error: Option<String>,
}

/// Hot-reloadable `[reporting].enabled` read by the scheduled report tasks.
#[derive(Debug)]
pub struct ReportingGate {
    config_path: Option<String>,
    state: Mutex<GateState>,
}

impl ReportingGate {
    pub fn new(initial_enabled: bool, config_path: Option<String>) -> Self {
        Self {
            config_path,
            state: Mutex::new(GateState {
                enabled: initial_enabled,
                last_error: None,
            }),
        }
    }

    /// Last known value without touching the filesystem.
    pub fn current(&self) -> bool {
        self.state.lock().enabled
    }

    /// Read the live value from `config.toml` (when configured for this
    /// process). Errors keep the previous value and log once per distinct
    /// error so a poll loop cannot spam the log.
    pub async fn is_enabled(&self) -> bool {
        let Some(path) = self.config_path.as_deref() else {
            return self.current();
        };
        let contents = match tokio::fs::read_to_string(path).await {
            Ok(contents) => contents,
            Err(error) => {
                self.note_error(format!("read {path}: {error}"));
                return self.current();
            }
        };
        let parsed: ReportingFile = match toml::from_str(&contents) {
            Ok(parsed) => parsed,
            Err(error) => {
                // TOML's Display includes the source line, which may contain credentials.
                self.note_error(format!("parse {path}: invalid TOML at {:?}", error.span()));
                return self.current();
            }
        };

        let enabled = parsed.reporting.enabled;
        let mut state = self.state.lock();
        state.last_error = None;
        if state.enabled != enabled {
            tracing::info!(
                config_path = %path,
                previous = state.enabled,
                enabled,
                "reporting scheduled jobs switched"
            );
            state.enabled = enabled;
        }
        enabled
    }

    fn note_error(&self, message: String) {
        let mut state = self.state.lock();
        if state.last_error.as_deref() != Some(message.as_str()) {
            tracing::warn!(error = %message, "reporting config refresh failed; keeping previous value");
            state.last_error = Some(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_path_keeps_initial_value() {
        assert!(ReportingGate::new(true, None).is_enabled().await);
        assert!(!ReportingGate::new(false, None).is_enabled().await);
    }

    #[tokio::test]
    async fn file_toggle_is_live_without_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[reporting]\nenabled = false\n").unwrap();
        let gate = ReportingGate::new(true, Some(path.to_string_lossy().into_owned()));

        assert!(!gate.is_enabled().await);
        assert!(!gate.current());

        std::fs::write(&path, "[reporting]\nenabled = true\n").unwrap();
        assert!(gate.is_enabled().await);
        assert!(gate.current());

        // Absent section returns to the default (disabled).
        std::fs::write(&path, "[proxy]\naddr = \"127.0.0.1\"\n").unwrap();
        assert!(!gate.is_enabled().await);
    }

    #[tokio::test]
    async fn malformed_file_keeps_last_good_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[reporting]\nenabled = false\n").unwrap();
        let gate = ReportingGate::new(true, Some(path.to_string_lossy().into_owned()));
        assert!(!gate.is_enabled().await);

        std::fs::write(&path, "password = 'synthetic-secret' !").unwrap();
        assert!(!gate.is_enabled().await, "invalid TOML keeps last value");
        assert!(!gate.current());

        assert!(
            !gate
                .state
                .lock()
                .last_error
                .as_deref()
                .unwrap()
                .contains("synthetic-secret")
        );
        std::fs::remove_file(&path).unwrap();
        assert!(!gate.is_enabled().await, "missing file keeps last value");

        std::fs::write(&path, "[reporting]\nenabled = true\n").unwrap();
        assert!(gate.is_enabled().await);
    }
}
