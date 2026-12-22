//! Shared poll loop for scheduled report maintenance jobs.
//!
//! Both the core daily CDR rollup and the CC hourly stats calibration use
//! this driver:
//! - the `[reporting].enabled` gate is re-read on every poll (hot toggle);
//! - the job runs at most once per `run_interval` while enabled;
//! - cancellation wakes the loop immediately and aborts an in-flight job
//!   future so shutdown never waits for the next poll/tick boundary.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::report::gate::ReportingGate;

pub async fn run_periodic_report_job<F, Fut>(
    label: &'static str,
    gate: Arc<ReportingGate>,
    cancel: CancellationToken,
    poll_interval: Duration,
    run_interval: Duration,
    mut job: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<usize>>,
{
    let mut poll = tokio::time::interval(poll_interval);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_run: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = poll.tick() => {}
        }
        let enabled = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            enabled = gate.is_enabled() => enabled,
        };
        if !enabled {
            continue;
        }
        if let Some(previous) = last_run
            && previous.elapsed() < run_interval
        {
            continue;
        }
        last_run = Some(tokio::time::Instant::now());

        let running = job();
        tokio::pin!(running);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            result = &mut running => match result {
                Ok(rows) => tracing::debug!(job = label, rows, "scheduled report job completed"),
                Err(error) => tracing::warn!(job = label, error = %error, "scheduled report job failed"),
            },
        }
    }
    tracing::info!(job = label, "scheduled report job stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    async fn wait_for_count(count: &AtomicUsize, minimum: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while count.load(Ordering::SeqCst) < minimum {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("scheduled job did not run in time");
    }

    #[tokio::test]
    async fn hot_toggle_starts_and_stops_jobs_without_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[reporting]\nenabled = false\n").unwrap();

        let gate = Arc::new(ReportingGate::new(
            true,
            Some(path.to_string_lossy().into_owned()),
        ));
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));
        let job_count = count.clone();
        let handle = tokio::spawn(run_periodic_report_job(
            "test_job",
            gate,
            cancel.clone(),
            Duration::from_millis(10),
            Duration::from_millis(5),
            move || {
                job_count.fetch_add(1, Ordering::SeqCst);
                async { Ok(1) }
            },
        ));

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            count.load(Ordering::SeqCst),
            0,
            "disabled gate must skip the job"
        );

        std::fs::write(&path, "[reporting]\nenabled = true\n").unwrap();
        wait_for_count(&count, 1).await;

        std::fs::write(&path, "[reporting]\nenabled = false\n").unwrap();
        // Let the poll observe the switch, then make sure no further runs occur.
        tokio::time::sleep(Duration::from_millis(60)).await;
        let stopped_at = count.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            count.load(Ordering::SeqCst),
            stopped_at,
            "disabled gate must stop further runs"
        );

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("scheduler did not stop on cancellation")
            .unwrap();
    }

    #[tokio::test]
    async fn cancellation_stops_an_in_flight_job_promptly() {
        let gate = Arc::new(ReportingGate::new(true, None));
        let cancel = CancellationToken::new();
        let started = Arc::new(tokio::sync::Notify::new());
        let job_started = started.clone();
        let handle = tokio::spawn(run_periodic_report_job(
            "slow_job",
            gate,
            cancel.clone(),
            Duration::from_millis(10),
            Duration::from_millis(10),
            move || {
                let job_started = job_started.clone();
                async move {
                    job_started.notify_one();
                    std::future::pending::<()>().await;
                    Ok(0)
                }
            },
        ));

        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("job never started");
        let before = Instant::now();
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("in-flight job was not cancelled")
            .unwrap();
        assert!(before.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn cancellation_stops_idle_poll_loop_immediately() {
        let gate = Arc::new(ReportingGate::new(false, None));
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));
        let job_count = count.clone();
        let handle = tokio::spawn(run_periodic_report_job(
            "idle_job",
            gate,
            cancel.clone(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
            move || {
                job_count.fetch_add(1, Ordering::SeqCst);
                async { Ok(0) }
            },
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("idle scheduler did not stop on cancellation")
            .unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }
}
