//! Periodic re-ingestion ("replay") of the overflow CDR archive.
//!
//! [`LocalFileOverflowHandler`](super::LocalFileOverflowHandler) writes one
//! JSON file per record the primary pipeline could not persist (channel
//! full/closed, save failure after retries, shutdown drain). Without a
//! consumer those files are a dead-end archive; this worker feeds them back
//! into `rustpbx_call_records` once the database recovers.
//!
//! Correctness contracts:
//! - **Insert-if-absent, never overwrite**
//!   ([`insert_call_record_if_absent`](super::database)): the file is the
//!   save-failure snapshot and lacks later write-backs (recording_url,
//!   trace); a pre-existing row wins.
//! - **At-least-once per file, at-most-once per row**: a file is consumed
//!   (deleted) only after the insert is durably acknowledged or proven
//!   redundant; a crash between insert and delete re-replays harmlessly.
//! - **Node-local**: the archive directory is per-node disk, so multi-node
//!   clusters need no coordination and duplicate replays of the same
//!   carried call converge on the unique call_id.
//!
//! Files on disk are the plaintext wire format (the archive stays
//! parseable by hand); the cipher seals them at insert time, exactly like
//! the live save path.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use sea_orm::DatabaseConnection;
use tokio::time::MissedTickBehavior;
use tracing::{debug, info, warn};

use super::database::insert_call_record_if_absent;
use super::CallRecord;

/// Files younger than this are skipped: the writer creates the file and
/// fills it immediately (µs), so this only keeps a crash between create and
/// write from being read as a document, and defers the tail of a burst.
const MIN_FILE_AGE_SECS: u64 = 60;

pub struct FallbackReplayWorker {
    root: PathBuf,
    db: DatabaseConnection,
    cipher: Arc<dyn rustpbx_crypto::FieldCipher>,
    interval: Duration,
    batch: usize,
}

impl FallbackReplayWorker {
    pub fn new(
        root: PathBuf,
        db: DatabaseConnection,
        cipher: Arc<dyn rustpbx_crypto::FieldCipher>,
        interval: Duration,
        batch: usize,
    ) -> Self {
        Self {
            root,
            db,
            cipher,
            interval,
            batch: batch.max(1),
        }
    }

    /// Startup sweep first (files left behind by a crash right after an
    /// overflow write), then the periodic cadence.
    pub async fn serve(&self) {
        if self.interval.is_zero() {
            return;
        }
        info!(
            root = %self.root.display(),
            interval_secs = self.interval.as_secs(),
            batch = self.batch,
            "fallback replay worker started"
        );
        self.scan_once().await;
        let mut tick = tokio::time::interval(self.interval);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.scan_once().await;
        }
    }

    async fn scan_once(&self) {
        let Some(candidates) = self.collect_candidates().await else {
            return;
        };
        if candidates.is_empty() {
            return;
        }
        let mut replayed = 0u64;
        let mut quarantined = 0u64;
        let mut skipped_young = 0u64;
        for (path, age_secs) in candidates {
            if age_secs < MIN_FILE_AGE_SECS as f64 {
                skipped_young += 1;
                continue;
            }
            let content = match tokio::fs::read_to_string(&path).await {
                Ok(content) => content,
                Err(err) => {
                    crate::metrics::cdr::fallback_replay_failed(1, "read_error");
                    warn!(
                        path = %path.display(),
                        error = %err,
                        "fallback replay failed to read overflow file"
                    );
                    continue;
                }
            };
            let record: CallRecord = match serde_json::from_str(&content) {
                Ok(record) => record,
                // Old + unparseable is corrupt (a crash mid-write leaves an
                // empty file behind) and is quarantined for hand inspection
                // instead of being retried forever.
                Err(err) => {
                    let bad = quarantine_path(&path);
                    if let Err(rename_err) = tokio::fs::rename(&path, &bad).await {
                        warn!(
                            path = %path.display(),
                            error = %rename_err,
                            "fallback replay failed to quarantine overflow file"
                        );
                        continue;
                    }
                    quarantined += 1;
                    crate::metrics::cdr::fallback_replay_failed(1, "parse_error");
                    warn!(
                        path = %bad.display(),
                        call_id = %record_call_id_of(&content),
                        error = %err,
                        "fallback replay quarantined an unparseable overflow file"
                    );
                    continue;
                }
            };
            match insert_call_record_if_absent(&self.db, &record, self.cipher.as_ref()).await {
                Ok(inserted) => {
                    if let Err(err) = tokio::fs::remove_file(&path).await {
                        warn!(
                            path = %path.display(),
                            error = %err,
                            "fallback replay ingested the row but failed to consume the file; it will re-replay (idempotent)"
                        );
                        continue;
                    }
                    replayed += 1;
                    if inserted {
                        debug!(call_id = %record.call_id, path = %path.display(), "fallback replay ingested an overflow CDR");
                    } else {
                        debug!(call_id = %record.call_id, path = %path.display(), "fallback replay consumed an overflow CDR whose row already exists");
                    }
                }
                // The database is unavailable: every remaining file in this
                // scan would fail the same way. Stop, leave everything in
                // place, try again next tick.
                Err(err) => {
                    crate::metrics::cdr::fallback_replay_failed(1, "db_error");
                    warn!(
                        path = %path.display(),
                        error = %err,
                        "fallback replay stopped: database write failed; files kept for the next scan"
                    );
                    return;
                }
            }
        }
        if replayed > 0 || quarantined > 0 || skipped_young > 0 {
            crate::metrics::cdr::fallback_replayed(replayed);
            info!(
                root = %self.root.display(),
                replayed,
                quarantined,
                skipped_young,
                "fallback replay scan finished"
            );
        }
    }

    /// Oldest-first candidates capped at the batch size.
    async fn collect_candidates(&self) -> Option<Vec<(PathBuf, f64)>> {
        let mut files = Vec::new();
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            let mut entries = match tokio::fs::read_dir(&dir).await {
                Ok(entries) => entries,
                // No archive (yet) is the normal steady state.
                Err(_) => continue,
            };
            while let Ok(Some(entry)) = entries.next_entry().await {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let Some(age) = file_age_secs(&path).await else {
                    continue;
                };
                if name.ends_with(".json") {
                    files.push((path, age));
                }
            }
        }
        // Larger age_secs = older file (and future mtime = INFINITY).
        files.sort_by(|a, b| b.1.total_cmp(&a.1));
        files.truncate(self.batch);
        Some(files)
    }
}

fn quarantine_path(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.bad", path.display()))
}

async fn file_age_secs(path: &Path) -> Option<f64> {
    let modified = tokio::fs::metadata(path).await.ok()?.modified().ok()?;
    // A future mtime is a clock step-back, not a valid reason to wait: the
    // writer is exclusive (create_new) and the document complete, so treat
    // the file as due instead of stalling the whole replay until the wall
    // clock catches up.
    Some(match SystemTime::now().duration_since(modified) {
        Ok(age) => age.as_secs_f64(),
        Err(_) => f64::INFINITY,
    })
}

/// Best-effort call id for the quarantine log line: the record may not
/// parse, but the file name carries the sanitized id.
fn record_call_id_of(content: &str) -> String {
    serde_json::from_str::<serde_json::Value>(content)
        .ok()
        .and_then(|value| value.get("callId").and_then(|id| id.as_str()).map(String::from))
        .unwrap_or_else(|| "-".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::callrecord::format_call_record;
    use chrono::TimeZone;
    use rustpbx_models::call_record::{Column as CallRecordColumn, Entity as CallRecordEntity};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use rustpbx_crypto::IdentityCipher;
    use std::io::Write;

    async fn replay_db() -> (tempfile::TempDir, DatabaseConnection) {
        let db = crate::callrecord::tests::in_memory_db().await;
        crate::callrecord::create_call_record_table(&db, "rustpbx_call_records")
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        (dir, db)
    }

    fn worker_for(dir: &tempfile::TempDir, db: &DatabaseConnection) -> FallbackReplayWorker {
        FallbackReplayWorker::new(
            dir.path().to_path_buf(),
            db.clone(),
            Arc::new(IdentityCipher),
            Duration::from_secs(300),
            200,
        )
    }

    fn sample_record(call_id: &str) -> CallRecord {
        let start = chrono::Utc.with_ymd_and_hms(2026, 12, 23, 10, 0, 0).unwrap();
        CallRecord {
            call_id: call_id.to_string(),
            session_id: Some(call_id.to_string()),
            start_time: start,
            end_time: start + chrono::Duration::seconds(42),
            caller: "1001".to_string(),
            callee: "+8613800138000".to_string(),
            status_code: 200,
            details: crate::callrecord::CallDetails {
                direction: "inbound".to_string(),
                status: "completed".to_string(),
                from_number: Some("1001".to_string()),
                to_number: Some("+8613800138000".to_string()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Write an overflow archive file with an mtime `age_secs` in the past.
    fn write_overflow_file(dir: &Path, call_id: &str, age_secs: u64) -> PathBuf {
        let date_dir = dir.join("20261223");
        std::fs::create_dir_all(&date_dir).unwrap();
        let path = date_dir.join(format!("{call_id}.json"));
        let content = format_call_record(&sample_record(call_id)).unwrap();
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        drop(file);
        backdate(&path, age_secs);
        path
    }

    fn backdate(path: &Path, age_secs: u64) {
        let mtime = SystemTime::now() - Duration::from_secs(age_secs);
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(mtime)).unwrap();
    }

    async fn row_recording_url(db: &DatabaseConnection, call_id: &str) -> Option<String> {
        CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq(call_id))
            .one(db)
            .await
            .unwrap()
            .map(|row| row.recording_url)
            .flatten()
    }

    #[tokio::test]
    async fn old_overflow_files_are_replayed_and_consumed() {
        let (dir, db) = replay_db().await;
        let worker = worker_for(&dir, &db);
        let p1 = write_overflow_file(dir.path(), "replay-1", 120);
        let p2 = write_overflow_file(dir.path(), "replay-2", 90);

        worker.scan_once().await;

        assert!(!p1.exists() && !p2.exists(), "consumed files must be deleted");
        assert_eq!(count_rows(&db, "rustpbx_call_records").await, 2);
        let row = CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq("replay-1"))
            .one(&db)
            .await
            .unwrap()
            .expect("row written");
        assert_eq!(row.from_number.as_deref(), Some("1001"));
    }

    #[tokio::test]
    async fn replay_never_clobbers_a_newer_row() {
        let (dir, db) = replay_db().await;
        let worker = worker_for(&dir, &db);

        // The live pipeline already wrote the row, with a recording URL the
        // overflow snapshot cannot know about.
        let mut fresher = sample_record("replay-live");
        fresher.details.recording_url = Some("/recordings/live.wav".to_string());
        crate::callrecord::database::insert_call_record_if_absent(
            &db,
            &fresher,
            &IdentityCipher,
        )
        .await
        .unwrap();

        // The overflow file is the stale save-failure snapshot (no
        // recording_url): replaying it must not erase the write-back.
        let path = write_overflow_file(dir.path(), "replay-live", 120);
        worker.scan_once().await;

        assert!(
            !path.exists(),
            "a redundant overflow file is still consumed"
        );
        assert_eq!(
            row_recording_url(&db, "replay-live").await.as_deref(),
            Some("/recordings/live.wav"),
            "replay must never overwrite a pre-existing row"
        );
        assert_eq!(count_rows(&db, "rustpbx_call_records").await, 1);
    }

    #[tokio::test]
    async fn a_database_failure_keeps_every_file_for_the_next_scan() {
        let dir = tempfile::tempdir().unwrap();
        // A database whose rows table does not exist yet: every insert fails.
        let broken = crate::callrecord::tests::in_memory_db().await;
        let worker = worker_for(&dir, &broken);
        let p1 = write_overflow_file(dir.path(), "replay-dbdown-1", 120);
        let p2 = write_overflow_file(dir.path(), "replay-dbdown-2", 120);

        worker.scan_once().await;

        assert!(p1.exists() && p2.exists(), "files survive a db outage");

        // Recovery: create the table, next scan consumes both.
        crate::callrecord::create_call_record_table(&broken, "rustpbx_call_records")
            .await
            .unwrap();
        worker.scan_once().await;
        assert!(!p1.exists() && !p2.exists());
        assert_eq!(count_rows(&broken, "rustpbx_call_records").await, 2);
    }

    #[tokio::test]
    async fn young_files_are_left_for_a_later_scan() {
        let (dir, db) = replay_db().await;
        let worker = worker_for(&dir, &db);
        // Just-written (mtime = now): below the min-age guard.
        let path = write_overflow_file(dir.path(), "replay-young", 0);

        worker.scan_once().await;

        assert!(path.exists(), "a young file must not be consumed yet");
        assert_eq!(count_rows(&db, "rustpbx_call_records").await, 0);

        backdate(&path, 120);
        worker.scan_once().await;
        assert!(!path.exists());
        assert_eq!(count_rows(&db, "rustpbx_call_records").await, 1);
    }

    #[tokio::test]
    async fn corrupt_old_files_are_quarantined_not_retried_forever() {
        let (dir, db) = replay_db().await;
        let worker = worker_for(&dir, &db);
        let date_dir = dir.path().join("20261223");
        std::fs::create_dir_all(&date_dir).unwrap();
        let path = date_dir.join("corrupt-1.json");
        std::fs::write(&path, "{ not json").unwrap();
        backdate(&path, 120);

        worker.scan_once().await;

        let bad = PathBuf::from(format!("{}.bad", path.display()));
        assert!(!path.exists(), "the corrupt file is renamed away");
        assert!(bad.exists(), "the corrupt file is quarantined");
        assert_eq!(count_rows(&db, "rustpbx_call_records").await, 0);
    }

    /// A clock step-back puts file mtimes into the future; the replay must
    /// treat them as due instead of silently stalling until the wall clock
    /// catches up.
    #[tokio::test]
    async fn future_mtime_files_are_replayed_not_stalled() {
        let (dir, db) = replay_db().await;
        let worker = worker_for(&dir, &db);
        let path = write_overflow_file(dir.path(), "replay-future", 0);
        // Push the mtime one hour into the future.
        std::fs::File::options()
            .append(true)
            .open(&path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(SystemTime::now() + Duration::from_secs(3600)),
            )
            .unwrap();

        worker.scan_once().await;

        assert!(!path.exists(), "a future-mtime file is treated as due");
        assert_eq!(count_rows(&db, "rustpbx_call_records").await, 1);
    }

    #[tokio::test]
    async fn one_scan_ingests_at_most_the_batch_size() {
        let (dir, db) = replay_db().await;
        let worker = FallbackReplayWorker::new(
            dir.path().to_path_buf(),
            db.clone(),
            Arc::new(IdentityCipher),
            Duration::from_secs(300),
            2,
        );
        let paths: Vec<PathBuf> = ["b1", "b2", "b3"]
            .iter()
            .map(|id| write_overflow_file(dir.path(), id, 120))
            .collect();

        worker.scan_once().await;

        let consumed = paths.iter().filter(|p| !p.exists()).count();
        assert_eq!(consumed, 2, "one scan is capped at the batch size");
        assert_eq!(count_rows(&db, "rustpbx_call_records").await, 2);
    }

    #[tokio::test]
    async fn oldest_files_are_replayed_first_even_when_batch_young_files_exist() {
        let (dir, db) = replay_db().await;
        let worker = FallbackReplayWorker::new(
            dir.path().to_path_buf(),
            db.clone(),
            Arc::new(IdentityCipher),
            Duration::from_secs(300),
            2,
        );
        let young1 = write_overflow_file(dir.path(), "young-1", 5);
        let young2 = write_overflow_file(dir.path(), "young-2", 5);
        let young3 = write_overflow_file(dir.path(), "young-3", 5);
        let old_100 = write_overflow_file(dir.path(), "old-100", 100);
        let old_200 = write_overflow_file(dir.path(), "old-200", 200);
        let old_300 = write_overflow_file(dir.path(), "old-300", 300);

        worker.scan_once().await;

        assert!(!old_300.exists(), "oldest ready file must be replayed first");
        assert!(!old_200.exists(), "second-oldest ready file must be replayed");
        assert!(old_100.exists(), "third-oldest waits for next tick");
        assert!(young1.exists() && young2.exists() && young3.exists());
        assert_eq!(count_rows(&db, "rustpbx_call_records").await, 2);
    }

    #[tokio::test]
    async fn a_crash_between_insert_and_delete_re_replays_harmlessly() {
        let (dir, db) = replay_db().await;
        let worker = worker_for(&dir, &db);
        let path = write_overflow_file(dir.path(), "replay-crash", 120);

        // Simulate the crash window: row inserted, file still on disk.
        let record = sample_record("replay-crash");
        crate::callrecord::database::insert_call_record_if_absent(&db, &record, &IdentityCipher)
            .await
            .unwrap();

        worker.scan_once().await;

        assert!(!path.exists(), "the redundant file is still consumed");
        assert_eq!(count_rows(&db, "rustpbx_call_records").await, 1, "no duplicate row");
    }

    async fn count_rows(db: &DatabaseConnection, table: &str) -> i64 {
        crate::callrecord::tests::count_rows(db, table).await
    }

    #[tokio::test]
    #[ignore = "requires RUSTPBX_REPLAY_TEST_DATABASE_URL"]
    async fn insert_call_record_if_absent_works_on_external_db() {
        use sea_orm_migration::MigratorTrait;

        let url = std::env::var("RUSTPBX_REPLAY_TEST_DATABASE_URL").unwrap();
        let db = sea_orm::Database::connect(&url).await.unwrap();
        crate::models::migration::Migrator::up(&db, None)
            .await
            .unwrap();

        let mut fresh = sample_record("replay-ext-1");
        fresh.details.recording_url = Some("/fresh/recording.wav".to_string());
        let first = crate::callrecord::database::insert_call_record_if_absent(
            &db,
            &fresh,
            &IdentityCipher,
        )
        .await
        .expect("first insert_call_record_if_absent failed");
        assert!(first, "first insert should report inserted=true");

        // Second insert with stale snapshot (no recording_url) must succeed
        // and must NOT overwrite the existing row.
        let stale = sample_record("replay-ext-1");
        let second = crate::callrecord::database::insert_call_record_if_absent(
            &db,
            &stale,
            &IdentityCipher,
        )
        .await
        .expect("second insert_call_record_if_absent failed");
        if db.get_database_backend() != sea_orm::DatabaseBackend::MySql {
            assert!(!second, "duplicate insert should report inserted=false");
        }

        assert_eq!(count_rows(&db, "rustpbx_call_records").await, 1);
        let row = CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq("replay-ext-1"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.recording_url.as_deref(),
            Some("/fresh/recording.wav"),
            "duplicate replay must not clobber existing row"
        );

        // Stale FK (nonexistent department_id) must be caught by SeaORM's
        // SqlErr::ForeignKeyConstraintViolation, nulled on retry, and inserted.
        let mut stale_fk = sample_record("replay-ext-stale-fk");
        stale_fk.details.department_id = Some(999_999);
        let fk_inserted = crate::callrecord::database::insert_call_record_if_absent(
            &db,
            &stale_fk,
            &IdentityCipher,
        )
        .await
        .expect("stale FK replay should retry with nulled FK and succeed");
        assert!(fk_inserted);
        let fk_row = CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq("replay-ext-stale-fk"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fk_row.department_id, None);
    }
}
