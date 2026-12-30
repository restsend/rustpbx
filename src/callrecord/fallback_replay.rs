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
//! - **Node-local**: carried legs are archived separately. Only owner
//!   snapshots enter replay. Legacy plaintext files remain readable.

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
        for (path, _) in candidates {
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
            let record: CallRecord = match super::parse_call_record_ciphered(&content, self.cipher.as_ref()).await {
                Err(err) if !err.is::<serde_json::Error>() => {
                    warn!(path = %path.display(), %err, "CDR decode unavailable; retaining archive");
                    return;
                }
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
                Err(err) if row_rejected(&err) => {
                    // Defer this file through the existing age gate, even with
                    // batch=1. Preserve its contents for retry after repair.
                    crate::metrics::cdr::fallback_replay_failed(1, "db_error");
                    let deferred = async {
                        let file = tokio::fs::File::open(&path).await?;
                        file.into_std().await.set_modified(SystemTime::now())
                    }.await;
                    warn!(call_id = %record.call_id, path = %path.display(), %err, ?deferred,
                        "CDR rejected by database; retaining file and continuing replay");
                }
                // Connection, schema and lock failures still stop this scan.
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
        if replayed > 0 || quarantined > 0 {
            crate::metrics::cdr::fallback_replayed(replayed);
            info!(
                root = %self.root.display(),
                replayed,
                quarantined,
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
                if name.ends_with(".json") && age >= MIN_FILE_AGE_SECS as f64 {
                    files.push((path, age));
                }
            }
        }
        files.sort_by(|a, b| b.1.total_cmp(&a.1));
        files.truncate(self.batch);
        Some(files)
    }
}

/// Only isolate data and constraint errors. A generic database failure
/// must not turn into a full batch of retries against an unhealthy pool.
fn row_rejected(error: &anyhow::Error) -> bool {
    use sea_orm::{DbErr, RuntimeErr::SqlxError};
    let Some(DbErr::Exec(SqlxError(err)) | DbErr::Query(SqlxError(err))) =
        error.downcast_ref::<DbErr>()
    else {
        return false;
    };
    let Some(db) = err.as_database_error() else {
        return false;
    };
    if let Some(mysql) = db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return matches!(
            mysql.number(),
            1048 | 1062 | 1264 | 1292 | 1366 | 1406 | 1452 | 1644 | 3819
        );
    }
    db.code().is_some_and(|code| {
        if db.try_downcast_ref::<sqlx::sqlite::SqliteError>().is_some() {
            return code
                .parse::<i32>()
                .is_ok_and(|n| matches!(n & 0xff, 18 | 19 | 20));
        }
        code.starts_with("22") || code.starts_with("23")
    })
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
    async fn replay_respects_row_ownership_and_disjoint_episodes() {
        use crate::callrecord::{CallRecordOverflowHandler, CdrRowOwner, LocalFileOverflowHandler};
        let (dir, db) = replay_db().await;
        let sink = LocalFileOverflowHandler::new(dir.path().to_owned());
        let worker = worker_for(&dir, &db);
        let mut peer = sample_record("carried");
        peer.extensions.insert(CdrRowOwner(false));
        sink.on_overflow(peer);
        let first = sample_record("reused");
        let mut later = first.clone();
        later.start_time += chrono::Duration::hours(1);
        later.end_time += chrono::Duration::hours(1);
        for record in [first, later.clone(), later] {
            sink.on_overflow(record);
        }
        for file in std::fs::read_dir(dir.path().join("20261223")).unwrap() {
            backdate(&file.unwrap().path(), 120);
        }
        worker.scan_once().await;
        let rows = CallRecordEntity::find().all(&db).await.unwrap();
        let ids: Vec<_> = rows.iter().map(|row| row.call_id.as_str()).collect();
        assert!(
            ids.len() == 2
                && ids.contains(&"reused")
                && ids.iter().any(|id| id.starts_with("cdr-")),
            "{ids:?}"
        );
    }

    #[tokio::test]
    async fn replay_uses_the_configured_file_cipher() {
        let (dir, db) = replay_db().await;
        let cipher = Arc::new(crate::callrecord::tests::RoundTripCipher);
        let manager = crate::callrecord::CallRecordManagerBuilder::new()
            .with_main_db(db.clone())
            .with_cipher(cipher.clone())
            .with_config(crate::config::CallRecordConfig {
                fallback_dir: Some(dir.path().display().to_string()),
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let sink = manager.overflow.unwrap();
        sink.on_overflow(sample_record("sealed"));
        sink.flush();
        let path = dir.path().join("20261223/sealed.json");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&raw).unwrap()["caller"],
            "e1.cdr.1001"
        );
        backdate(&path, 120);
        let mut worker = worker_for(&dir, &db);
        worker.cipher = cipher;
        worker.scan_once().await;
        let row = CallRecordEntity::find().one(&db).await.unwrap().unwrap();
        assert_eq!(row.from_number.as_deref(), Some("e1.cdr.1001"));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn replay_fail_closed_does_not_spill_plaintext() {
        let (dir, db) = replay_db().await;
        let manager = crate::callrecord::CallRecordManagerBuilder::new()
            .with_main_db(db)
            .with_cipher(Arc::new(rustpbx_crypto::WritePolicyCipher::new(
                Arc::new(crate::callrecord::tests::FailingCipher),
                rustpbx_crypto::OnEncodeError::FailClosed,
            )))
            .with_config(crate::config::CallRecordConfig {
                fallback_dir: Some(dir.path().display().to_string()),
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let sink = manager.overflow.unwrap();
        sink.on_overflow(sample_record("failed"));
        sink.flush();
        assert!(!dir.path().join("20261223/failed.json").exists());
    }

    #[tokio::test]
    async fn recovery_one_bad_row_does_not_block_a_single_slot_batch() {
        use sea_orm::ConnectionTrait;
        let (dir, db) = replay_db().await;
        db.execute_unprepared(
            "CREATE TRIGGER reject_one BEFORE INSERT ON rustpbx_call_records
             WHEN NEW.call_id='bad' BEGIN SELECT RAISE(ABORT,'bad row'); END",
        )
        .await
        .unwrap();
        let bad = write_overflow_file(dir.path(), "bad", 500);
        let good = write_overflow_file(dir.path(), "good", 200);
        let mut worker = worker_for(&dir, &db);
        worker.batch = 1;
        for _ in 0..3 {
            worker.scan_once().await;
        }
        assert!(bad.exists());
        assert!(!good.exists(), "valid CDR still blocked after three passes");
        db.execute_unprepared("DROP TRIGGER reject_one")
            .await
            .unwrap();
        backdate(&bad, 120);
        worker.scan_once().await;
        assert!(!bad.exists());
        assert_eq!(count_rows(&db, "rustpbx_call_records").await, 2);
    }

    async fn replay_app(dir: &Path, local: bool) -> crate::app::AppState {
        let mut config: crate::config::Config = toml::from_str(
            r#"
            database_url = "sqlite::memory:"
            [callrecord]
            type = "database"
            fallback_replay_interval_secs = 1
            [proxy]
            addr = "127.0.0.1"
        "#,
        )
        .unwrap();
        let cdr = config.callrecord.as_mut().unwrap();
        cdr.fallback_dir = Some(dir.display().to_string());
        if local {
            cdr.storage = crate::config::CallRecordStorageConfig::Local {
                root: dir.join("primary").display().to_string(),
            };
        }
        crate::app::AppStateBuilder::new()
            .with_config(config)
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn replay_leaves_custom_storage_archives_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_overflow_file(dir.path(), "custom", 120);
        let app = replay_app(dir.path(), true).await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        app.token().cancel();
        assert!(path.exists());
        assert_eq!(count_rows(app.db(), "rustpbx_call_records").await, 0);
    }

    #[tokio::test]
    async fn replay_stops_with_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let first = write_overflow_file(dir.path(), "first", 120);
        let app = replay_app(dir.path(), false).await;
        tokio::time::timeout(Duration::from_secs(4), async {
            while first.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        app.token().cancel();
        let next = write_overflow_file(dir.path(), "next", 120);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(next.exists());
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

        let fresh = write_overflow_file(dir.path(), "young", 0);
        let oldest = write_overflow_file(dir.path(), "oldest", 900);
        worker.scan_once().await;
        assert!(fresh.exists());
        assert!(!oldest.exists());
        let consumed = paths.iter().filter(|p| !p.exists()).count();
        assert_eq!(consumed + 1, 2, "one scan is capped at the batch size");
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
}
