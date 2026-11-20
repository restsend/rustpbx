use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogRotationMode {
    Never,
    Hourly,
    Daily,
}

impl LogRotationMode {
    pub fn from_config(value: &str) -> Self {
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
pub struct ActiveFileRollingWriter {
    inner: Arc<parking_lot::Mutex<ActiveFileRollingWriterInner>>,
}

struct ActiveFileRollingWriterInner {
    base_path: PathBuf,
    mode: LogRotationMode,
    current_period: Option<String>,
    file: Option<File>,
}

impl ActiveFileRollingWriter {
    pub fn new(base_path: impl Into<PathBuf>, mode: LogRotationMode) -> io::Result<Self> {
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

pub struct ActiveFileRollingWriteGuard {
    inner: Arc<parking_lot::Mutex<ActiveFileRollingWriterInner>>,
}

impl ActiveFileRollingWriteGuard {
    pub fn from_writer(writer: ActiveFileRollingWriter) -> Self {
        Self {
            inner: writer.inner,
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

/// Lossy non-blocking file-log pipeline: disk backpressure must never park
/// media or signalling workers, so overflowed records drop (counted) instead
/// of stalling producers.
pub fn file_log_writer(
    appender: ActiveFileRollingWriter,
) -> (
    tracing_appender::non_blocking::NonBlocking,
    tracing_appender::non_blocking::WorkerGuard,
) {
    tracing_appender::non_blocking::NonBlockingBuilder::default()
        .lossy(true)
        .finish(ActiveFileRollingWriteGuard::from_writer(appender))
}

/// Sample the non-blocking writer's cumulative drop counter once per tick:
/// warn on the delta and keep the metrics counter absolute (startup drops
/// predate the metrics recorder and must not be lost).
pub fn report_file_log_drops(
    errors: &tracing_appender::non_blocking::ErrorCounter,
    previously_sampled: &mut usize,
) {
    let total = errors.dropped_lines();
    let dropped = total.saturating_sub(*previously_sampled);
    *previously_sampled = total;
    if dropped > 0 {
        tracing::warn!(
            event = "logging.file_queue_overflow",
            dropped_lines = dropped,
            dropped_lines_total = total,
            "File log queue overflow; records dropped to keep call processing responsive"
        );
    }
    metrics::counter!("rustpbx_file_log_dropped_lines_total")
        .absolute(errors.dropped_lines() as u64);
}

/// Poll the app future to completion while the file-log drop reporter ticks
/// alongside it — the select keeps polling `app` even when only the tick is
/// ready, so a quiet log stream can never stall the shutdown sequence.
pub async fn await_app_with_file_log_reporting<F: std::future::Future>(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn file_log_reporting_keeps_polling_app_until_completion() {
        for logging_enabled in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let appender = ActiveFileRollingWriter::new(
                directory.path().join("main-loop.log"),
                LogRotationMode::Never,
            )
            .unwrap();
            let (writer, _guard) = file_log_writer(appender);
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
            assert_eq!(
                started.elapsed(),
                Duration::from_secs(46),
                "the app future must drive to completion; the reporter tick must never replace it"
            );
        }
    }
}
