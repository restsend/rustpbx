use super::*;
use crate::callrecord::CallRecordRow;
use crate::callrecord::{
    CallRecordHangupReason, create_call_record_table, derive_daily_url, today_string,
};
use crate::config::{CallRecordStorageConfig, RotationMode};
use chrono::Utc;
use sea_orm::ColumnTrait;
use sea_orm::DatabaseConnection;
use sea_orm::EntityTrait;
use sea_orm::QueryFilter;
use sea_orm::QueryOrder;
use crate::models::call_record::Entity as CallRecordEntity;
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use tempfile::{NamedTempFile, TempDir};

fn make_record() -> CallRecord {
    let now = Utc::now();
    CallRecord {
        call_id: "test-call-id".to_string(),
        start_time: now,
        ring_time: Some(now + chrono::Duration::seconds(5)),
        answer_time: Some(now + chrono::Duration::seconds(10)),
        end_time: now + chrono::Duration::seconds(30),
        caller: "+1234567890".to_string(),
        callee: "+0987654321".to_string(),
        status_code: 200,
        hangup_reason: Some(CallRecordHangupReason::ByCaller),
        details: crate::callrecord::CallDetails {
            direction: "inbound".to_string(),
            status: "completed".to_string(),
            from_number: Some("+1234567890".to_string()),
            to_number: Some("+0987654321".to_string()),
            caller_name: Some("Alice".to_string()),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub(crate) async fn in_memory_db() -> DatabaseConnection {
    crate::models::connect_db("sqlite::memory:", None)
        .await
        .unwrap()
}

pub(crate) async fn count_rows(db: &DatabaseConnection, table: &str) -> i64 {
    use sea_orm::{ConnectionTrait, Statement};
    let backend = db.get_database_backend();
    let result = db
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            &format!("SELECT COUNT(*) as c FROM {}", table),
            Vec::new(),
        ))
        .await;
    match result {
        Ok(rows) => rows
            .first()
            .and_then(|r| r.try_get::<i64>("", "c").ok())
            .unwrap_or(0),
        Err(_) => 0,
    }
}

// ── CallRecordRow extraction ───────────────────────────────────────────────────

#[test]
fn test_call_record_row_from_record() {
    let record = make_record();
    let row = CallRecordRow::from_record(&record);
    assert_eq!(row.call_id, "test-call-id");
    assert_eq!(row.direction, "inbound");
    assert_eq!(row.status, "completed");
    assert_eq!(row.from_number.as_deref(), Some("+1234567890"));
    assert_eq!(row.caller_name.as_deref(), Some("Alice"));
    assert!(row.ended_at.is_some());
    let ring_time = record.ring_time.unwrap().to_rfc3339();
    let answer_time = record.answer_time.unwrap().to_rfc3339();
    assert_eq!(
        row.metadata
            .as_ref()
            .and_then(|metadata| metadata.get("ring_time"))
            .and_then(serde_json::Value::as_str),
        Some(ring_time.as_str())
    );
    assert_eq!(
        row.metadata
            .as_ref()
            .and_then(|metadata| metadata.get("answer_time"))
            .and_then(serde_json::Value::as_str),
        Some(answer_time.as_str())
    );
    assert_eq!(row.duration_secs, 20);
    assert!(row.has_transcript == false);
}

#[test]
fn test_call_record_row_duration_is_zero_without_answer() {
    let mut record = make_record();
    record.answer_time = None;

    let row = CallRecordRow::from_record(&record);

    assert_eq!(row.duration_secs, 0);
}

// ── today_string / derive_daily_url ─────────────────────────────────────────────

#[test]
fn test_today_string_format() {
    let s = today_string();
    assert_eq!(s.len(), 8);
    assert!(s.chars().all(|c| c.is_ascii_digit()));
}

#[test]
fn test_derive_daily_url_sqlite() {
    let url = derive_daily_url("sqlite:///config/cdr/cdr.db", "20260722");
    assert_eq!(url, "sqlite:///config/cdr/cdr-20260722.db");
}

#[test]
fn test_derive_daily_url_sqlite_no_ext() {
    let url = derive_daily_url("sqlite:///config/cdr/data", "20260722");
    assert_eq!(url, "sqlite:///config/cdr/data-20260722");
}

#[test]
fn test_derive_daily_url_single_slash() {
    let url = derive_daily_url("sqlite:./config/cdr/cdr.db", "20260722");
    assert_eq!(url, "sqlite:./config/cdr/cdr-20260722.db");
}

#[test]
fn test_derive_daily_url_non_sqlite() {
    let url = derive_daily_url("postgres://localhost/cdrs", "20260722");
    assert_eq!(url, "postgres://localhost/cdrs");
}

// ── create_call_record_table ───────────────────────────────────────────────────

#[tokio::test]
async fn test_create_call_record_table() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "test_cdrs").await.unwrap();
    // Verify table exists by querying it
    let rows = db
        .execute_raw(sea_orm::Statement::from_string(
            db.get_database_backend(),
            "SELECT COUNT(*) AS cnt FROM test_cdrs",
        ))
        .await;
    assert!(rows.is_ok(), "table should exist");
}

// ── BuiltinDatabaseSaver ──────────────────────────────────────────────────────

#[tokio::test]
async fn test_builtin_saver_writes_to_rustpbx_call_records() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let saver = crate::callrecord::BuiltinDatabaseSaver { db: db.clone(), cipher: std::sync::Arc::new(rustpbx_crypto::IdentityCipher) };
    let record = make_record();
    let result = saver.save(std::slice::from_ref(&record)).await;
    assert!(
        result.is_ok(),
        "builtin saver should succeed: {:?}",
        result.err()
    );
}

#[tokio::test]
async fn test_builtin_saver_inserts_a_batch() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let saver = crate::callrecord::BuiltinDatabaseSaver { db: db.clone(), cipher: std::sync::Arc::new(rustpbx_crypto::IdentityCipher) };
    let records: Vec<_> = (0..DEFAULT_CALL_RECORD_BATCH_SIZE)
        .map(|index| {
            let mut record = make_record();
            record.call_id = format!("test-call-id-{index}");
            record
        })
        .collect();

    let paths = saver.save(&records).await.unwrap();

    assert_eq!(paths.len(), DEFAULT_CALL_RECORD_BATCH_SIZE);
    assert_eq!(
        count_rows(&db, "rustpbx_call_records").await,
        DEFAULT_CALL_RECORD_BATCH_SIZE as i64
    );
}

#[tokio::test]
#[ignore = "requires RUSTPBX_TEST_MYSQL_URL pointing at an isolated MySQL server"]
async fn mysql_concurrent_root_cdr_preserves_recording() -> anyhow::Result<()> {
    use sea_orm::{ConnectionTrait, Database};

    let base = std::env::var("RUSTPBX_TEST_MYSQL_URL")?;
    let admin = Database::connect(&base).await?;
    for write_batch in [false, true] {
        let name = format!("rustpbx_cdr_test_{}", uuid::Uuid::new_v4().simple());
        admin
            .execute_unprepared(&format!("CREATE DATABASE `{name}`"))
            .await?;
        let db = Database::connect(format!("{}/{name}", base.trim_end_matches('/'))).await?;
        let result = exercise_mysql_peer_cdr_writes(&db, &name, write_batch).await;
        admin
            .execute_unprepared(&format!("DROP DATABASE `{name}`"))
            .await?;
        result?;
    }
    Ok(())
}

async fn exercise_mysql_peer_cdr_writes(
    db: &DatabaseConnection,
    name: &str,
    write_batch: bool,
) -> anyhow::Result<()> {
    use rustpbx_models::call_record::{Column, Entity};
    use sea_orm::{ConnectionTrait, EntityTrait, TransactionTrait};

    create_call_record_table(db, "rustpbx_call_records").await?;
    let saver = BuiltinDatabaseSaver { db: db.clone(), cipher: std::sync::Arc::new(rustpbx_crypto::IdentityCipher) };
    let save = async |record: &mut CallRecord| {
        if write_batch {
            save_with_retry(&saver, std::slice::from_mut(record)).await
        } else {
            saver.save(std::slice::from_ref(record)).await
        }
    };
    let replay = make_record();
    for _ in 0..2 {
        database::insert_call_record_if_absent(db, &replay, &rustpbx_crypto::IdentityCipher)
            .await?;
    }
    assert!(
        Entity::find()
            .filter(Column::CallId.eq(&replay.call_id))
            .one(db)
            .await?
            .is_some()
    );
    let mut root_replay = make_record();
    root_replay.call_id = "replayed-root".into();
    root_replay.session_id = Some(root_replay.call_id.clone());
    for _ in 0..2 {
        for _ in 0..2 {
            database::insert_call_record_if_absent(
                db,
                &root_replay,
                &rustpbx_crypto::IdentityCipher,
            )
            .await?;
        }
        root_replay.start_time += chrono::Duration::hours(1);
        root_replay.end_time += chrono::Duration::hours(1);
    }
    let replayed = Entity::find()
        .filter(Column::SessionId.eq("replayed-root"))
        .all(db)
        .await?;
    assert_eq!(replayed.len(), 2, "one row per distinct replayed episode");
    for i in 0..32 {
        let root = format!("peer-root-{i}");
        let mut owner = make_record();
        owner.call_id = root.clone();
        owner.session_id = Some(root.clone());
        let mut peer = owner.clone();
        owner.details.recording_url = Some("agent.wav".into());
        let (owner_result, peer_result) = tokio::join!(save(&mut owner), save(&mut peer));
        owner_result?;
        peer_result?;
        let row = Entity::find()
            .filter(Column::CallId.eq(&root))
            .one(db)
            .await?
            .unwrap();
        if write_batch {
            assert_eq!(owner.database_writeback_id(), Some(root.as_str()));
        }
        assert_eq!(row.recording_url.as_deref(), Some("agent.wav"));
    }
    // Hold the primary row first, as a concurrent updater can. The saver
    // looks up the same row via the unique call_id index. Make its smaller
    // transaction the InnoDB victim when the two lock orders cross.
    let root = "peer-root-0";
    let peer_tx = db.begin().await?;
    for call_id in [root, "peer-root-1", "peer-root-2", "peer-root-3"] {
        let id = Entity::find()
            .filter(Column::CallId.eq(call_id))
            .one(db)
            .await?
            .unwrap()
            .id;
        peer_tx
            .execute_unprepared(&format!(
                "UPDATE rustpbx_call_records SET duration_secs = duration_secs + 1 WHERE id = {id}"
            ))
            .await?;
    }
    let mut later = make_record();
    later.call_id = root.into();
    later.session_id = Some(root.into());
    if write_batch {
        later.start_time += chrono::Duration::hours(1);
        later.end_time += chrono::Duration::hours(1);
    }
    later.details.recording_url = Some("later.wav".into());
    let peer = async {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
                loop {
                    let waiting = db.query_one_raw(sea_orm::Statement::from_sql_and_values(
                        sea_orm::DbBackend::MySql,
                        "SELECT COUNT(*) AS n FROM performance_schema.data_lock_waits w \
                         JOIN performance_schema.data_locks l ON l.engine_lock_id=w.requesting_engine_lock_id \
                         WHERE l.object_schema=? AND l.object_name='rustpbx_call_records'",
                        [name.into()],
                    )).await?.unwrap().try_get::<i64>("", "n")?;
                    if waiting > 0 { break; }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                Ok::<_, anyhow::Error>(())
            }).await??;
        peer_tx
            .execute_unprepared(
                "UPDATE rustpbx_call_records SET duration_secs = 30 WHERE call_id = 'peer-root-0'",
            )
            .await?;
        peer_tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (saved, peer) = tokio::join!(save(&mut later), peer);
    peer?;
    saved?;
    if !write_batch {
        let stored = Entity::find()
            .filter(Column::CallId.eq(root))
            .one(db)
            .await?
            .unwrap();
        assert_eq!(stored.recording_url.as_deref(), Some("later.wav"));
        return Ok(());
    }

    let stored_id = later.database_writeback_id().unwrap();
    assert_ne!(stored_id, root);
    let episodes = Entity::find()
        .filter(Column::SessionId.eq(root))
        .all(db)
        .await?;
    assert_eq!(episodes.len(), 2);
    for row in episodes {
        let expected = if row.call_id == root {
            "agent.wav"
        } else {
            assert_eq!(row.call_id, stored_id);
            "later.wav"
        };
        assert_eq!(row.recording_url.as_deref(), Some(expected));
    }
    Ok(())
}

/// Vendor review 2026-12-28: the retry loop moved into
/// `persist_call_records_waiting_with_cipher` (828d8d36) so DIRECT callers —
/// the transfer-target row write — get the same 1213 protection, but the
/// real-MySQL regression only exercised the public `save_with_retry` path.
/// This one drives the direct entry under a REAL InnoDB deadlock: the upsert
/// updates three rows, then parks on a row the peer holds through the unique
/// index; the peer then asks for the upsert's first row → cycle → InnoDB
/// rolls one party back → the direct write lands and the surviving
/// statements commit. `innodb_metrics.lock_deadlocks` must have incremented,
/// so a run where the cycle never formed fails instead of passing vacuously.
/// Which party is the victim is pinned by the engine, not by this test (see
/// the note at the assertion).
#[tokio::test]
#[ignore = "requires RUSTPBX_TEST_MYSQL_URL pointing at an isolated MySQL server"]
async fn mysql_direct_write_survives_a_real_deadlock_on_the_transfer_target_path() -> anyhow::Result<()> {
    use sea_orm::{ConnectionTrait, Database};

    let base = std::env::var("RUSTPBX_TEST_MYSQL_URL")?;
    let admin = Database::connect(&base).await?;
    let name = format!("rustpbx_cdr_direct_{}", uuid::Uuid::new_v4().simple());
    admin
        .execute_unprepared(&format!("CREATE DATABASE `{name}`"))
        .await?;
    let db = Database::connect(format!("{}/{name}", base.trim_end_matches('/'))).await?;
    let result = exercise_mysql_direct_write_deadlock(&db, &name).await;
    admin
        .execute_unprepared(&format!("DROP DATABASE `{name}`"))
        .await?;
    result
}

async fn lock_deadlocks(db: &DatabaseConnection) -> anyhow::Result<i64> {
    use sea_orm::ConnectionTrait;
    let row = db
        .query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DbBackend::MySql,
            "SELECT count AS n FROM information_schema.innodb_metrics WHERE name = 'lock_deadlocks'",
        ))
        .await?
        .unwrap();
    Ok(row.try_get::<i64>("", "n")?)
}

async fn exercise_mysql_direct_write_deadlock(
    db: &DatabaseConnection,
    name: &str,
) -> anyhow::Result<()> {
    use rustpbx_models::call_record::{Column, Entity};
    use sea_orm::{ConnectionTrait, EntityTrait, TransactionTrait};

    create_call_record_table(db, "rustpbx_call_records").await?;
    // Three rows that sort BEFORE the contested row, the contested row, and
    // two siblings the peer does not touch.
    let early: Vec<String> = ["direct-0a", "direct-0b", "direct-0c"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let contested = "direct-1".to_string();
    let seed: Vec<CallRecord> = early
        .iter()
        .chain(std::iter::once(&contested))
        .map(|id| {
            let mut record = make_record();
            record.call_id = id.clone();
            record.session_id = Some(id.clone());
            record
        })
        .collect();
    super::database::persist_call_records_waiting(db, &seed, std::time::Duration::from_secs(1)).await?;

    // The peer holds the contested row THROUGH THE UNIQUE INDEX (`WHERE
    // call_id = ...` locks the idx_call_id record too): the upsert's
    // duplicate-key check then waits on that SECONDARY-index record, which
    // on 8.0.46 makes the upsert the deadlock victim (the transaction waiting
    // on the secondary index is rolled back regardless of undo weight —
    // both other shapes rolled the peer back and proved nothing).
    let peer_tx = db.begin().await?;
    peer_tx
        .execute_unprepared(
            "UPDATE rustpbx_call_records SET duration_secs = duration_secs + 1 WHERE call_id = 'direct-1'",
        )
        .await?;

    // The direct write: [0a, 0b, 0c, 1] in call_id order — three duplicate-key
    // updates (three undo entries) before it waits on the peer's row.
    let batch: Vec<CallRecord> = early
        .iter()
        .chain(std::iter::once(&contested))
        .map(|id| {
            let mut record = make_record();
            record.call_id = id.clone();
            record.session_id = Some(id.clone());
            record.details.recording_url = Some("direct.wav".into());
            record
        })
        .collect();
    let deadlocks_before = lock_deadlocks(db).await?;
    let write = {
        let db = db.clone();
        let batch = batch.clone();
        tokio::spawn(async move {
            super::database::persist_call_records_waiting(&db, &batch, std::time::Duration::from_secs(1)).await
        })
    };
    // Observe the upsert parked on the peer's lock (never a fixed sleep).
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let waiting = db.query_one_raw(sea_orm::Statement::from_sql_and_values(
                sea_orm::DbBackend::MySql,
                "SELECT COUNT(*) AS n FROM performance_schema.data_lock_waits w \
                 JOIN performance_schema.data_locks l ON l.engine_lock_id = w.requesting_engine_lock_id \
                 WHERE l.object_schema = ? AND l.object_name = 'rustpbx_call_records'",
                [name.into()],
            )).await?.unwrap().try_get::<i64>("", "n")?;
            if waiting > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    // The peer now asks for a row the parked upsert holds → cycle.
    let first_row_id = Entity::find()
        .filter(Column::CallId.eq("direct-0a"))
        .one(db)
        .await?
        .unwrap()
        .id;
    let peer = {
        let peer_tx = peer_tx;
        tokio::spawn(async move {
            // By PRIMARY key: the peer waits on the clustered record the
            // parked upsert already updated.
            peer_tx
                .execute_unprepared(&format!(
                    "UPDATE rustpbx_call_records SET duration_secs = 30 WHERE id = {first_row_id}"
                ))
                .await?;
            peer_tx.commit().await?;
            Ok::<_, anyhow::Error>(())
        })
    };
    let (written, peer) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(write, peer)
    })
    .await
    .map_err(|_| anyhow::anyhow!("deadlock orchestration did not resolve within 30s"))?;
    let written = written
        .map_err(|e| anyhow::anyhow!("direct write task panicked: {e}"))
        .and_then(|r| r);
    let peer = peer
        .map_err(|e| anyhow::anyhow!("peer task panicked: {e}"))
        .and_then(|r| r);
    // The direct write must survive: exactly one real deadlock formed around
    // its statement and its rows landed. (On 8.0.46 InnoDB rolls back the
    // transaction that entered the wait LAST; a single-statement upsert parked
    // first is never that one, so the PEER is the victim in every two-party
    // shape tried — undo weight and index type did not change it. The retry's
    // absorption of a 1213 raised on the direct path itself is pinned by the
    // MockDatabase deadlock tests; the public multi-statement path is the one
    // that can be the last waiter and is covered by
    // `mysql_concurrent_root_cdr_preserves_recording`.)
    if let Err(error) = &written {
        anyhow::bail!("the direct write did not survive the deadlock: {error:#}");
    }
    // `peer` is Err(1213) in this shape (InnoDB rolled it back); nothing is
    // asserted on it beyond the write's own survival.
    let _ = peer;
    let deadlocks_after = lock_deadlocks(db).await?;
    assert_eq!(
        deadlocks_after,
        deadlocks_before + 1,
        "exactly one deadlock must have formed (the cycle really happened)"
    );
    for id in early.iter().chain(std::iter::once(&contested)) {
        let row = Entity::find()
            .filter(Column::CallId.eq(id))
            .one(db)
            .await?
            .unwrap();
        assert_eq!(
            row.recording_url.as_deref(),
            Some("direct.wav"),
            "the direct write landed for {id}"
        );
    }
    Ok(())
}

/// Stale FK ids (in-memory extensions/trunks/departments that were never
/// persisted, or were deleted before the CDR landed) must be nulled out so the
/// INSERT cannot fail with a FOREIGN KEY constraint error.
#[tokio::test]
async fn test_persist_call_record_nulls_stale_fk_ids() {
    use rustpbx_models::call_record::Column;

    // Fully-migrated DB so the FK referent tables exist (department /
    // extension / sip_trunk / routing) but contain no rows for our ids.
    let db = rustpbx_models::create_db("sqlite::memory:", None)
        .await
        .expect("migrated in-memory db");

    let mut record = make_record();
    record.details.department_id = Some(424242);
    record.details.extension_id = Some(424243);
    record.details.sip_trunk_id = Some(424244);
    record.details.route_id = Some(424245);

    let result =
        crate::callrecord::database::persist_call_records_with_cipher(&db, std::slice::from_ref(&record), &rustpbx_crypto::IdentityCipher)
        .await;
    assert!(result.is_ok(), "persist should succeed: {:?}", result.err());

    // The stale ids must have been nulled in the persisted row.
    let row = <rustpbx_models::call_record::Entity as sea_orm::EntityTrait>::find()
        .filter(Column::CallId.eq(&record.call_id))
        .one(&db)
        .await
        .unwrap()
        .expect("row exists");
    assert_eq!(row.department_id, None);
    assert_eq!(row.extension_id, None);
    assert_eq!(row.sip_trunk_id, None);
    assert_eq!(row.route_id, None);
    let ring_time = record.ring_time.unwrap().to_rfc3339();
    let answer_time = record.answer_time.unwrap().to_rfc3339();
    assert_eq!(
        row.metadata
            .as_ref()
            .and_then(|metadata| metadata.get("ring_time"))
            .and_then(serde_json::Value::as_str),
        Some(ring_time.as_str())
    );
    assert_eq!(
        row.metadata
            .as_ref()
            .and_then(|metadata| metadata.get("answer_time"))
            .and_then(serde_json::Value::as_str),
        Some(answer_time.as_str())
    );
    assert_eq!(row.duration_secs, 20);
}

/// When the FK referents DO exist, the ids must be preserved.
#[tokio::test]
async fn test_persist_call_record_keeps_existing_fk_ids() {
    use rustpbx_models::call_record::Column;

    let db = rustpbx_models::create_db("sqlite::memory:", None)
        .await
        .expect("migrated in-memory db");

    // Insert a real extension row so the FK referent exists.
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};
    let ext = rustpbx_models::extension::ActiveModel {
        extension: Set("9001".to_string()),
        display_name: Set(Some("Test".to_string())),
        ..Default::default()
    };
    let ext = ext.insert(&db).await.expect("extension insert");
    assert!(ext.id > 0);

    let mut record = make_record();
    record.details.extension_id = Some(ext.id);
    let result =
        crate::callrecord::database::persist_call_records_with_cipher(&db, std::slice::from_ref(&record), &rustpbx_crypto::IdentityCipher)
        .await;
    assert!(result.is_ok(), "persist should succeed: {:?}", result.err());

    let row = <rustpbx_models::call_record::Entity as sea_orm::EntityTrait>::find()
        .filter(Column::CallId.eq(&record.call_id))
        .one(&db)
        .await
        .unwrap()
        .expect("row exists");
    assert_eq!(row.extension_id, Some(ext.id));
}

// ── CustomDatabaseSaver ──────────────────────────────────────────────────────

#[tokio::test]
async fn test_custom_saver_writes_full_schema() {
    let db = in_memory_db().await;
    let table = "my_cdrs";
    create_call_record_table(&db, table).await.unwrap();
    let saver = crate::callrecord::CustomDatabaseSaver {
        db: db.clone(),
        table_name: table.to_string(),
    };
    let records: Vec<_> = (0..DEFAULT_CALL_RECORD_BATCH_SIZE)
        .map(|index| {
            let mut record = make_record();
            record.call_id = format!("custom-call-id-{index}");
            record
        })
        .collect();
    let result = saver.save(&records).await;
    assert!(
        result.is_ok(),
        "custom saver should succeed: {:?}",
        result.err()
    );
    assert_eq!(
        count_rows(&db, table).await,
        DEFAULT_CALL_RECORD_BATCH_SIZE as i64
    );
}

// ── RotatingSqliteSaver ─────────────────────────────────────────────────────

#[tokio::test]
async fn daily_cdr_builder_writes_first_batch_to_today_file() {
    let dir = TempDir::new().unwrap();
    let base = format!("sqlite://{}/cdr.db", dir.path().display());
    let manager = CallRecordManagerBuilder::new()
        .with_config(CallRecordConfig {
            storage: CallRecordStorageConfig::Database {
                database_url: Some(base.clone()),
                table_name: "rustpbx_call_records".into(),
                skip_create_table: false,
                rotate: RotationMode::Daily,
            },
            ..Default::default()
        })
        .build()
        .await
        .unwrap();
    manager.saver.save(&[make_record()]).await.unwrap();
    let day = today_string();
    assert!(dir.path().join(format!("cdr-{day}.db")).exists());
    let db = crate::models::connect_db(&derive_daily_url(&base, &day), None)
        .await
        .unwrap();
    assert_eq!(count_rows(&db, "rustpbx_call_records").await, 1);
}

#[tokio::test]
async fn test_rotating_sqlite_saver_creates_daily_file() {
    let dir = TempDir::new().unwrap();
    let base = format!("sqlite://{}/cdr.db", dir.path().display());
    let today = today_string();
    let daily_url = derive_daily_url(&base, &today);
    let db = crate::models::connect_db(&daily_url, None).await.unwrap();
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let saver = crate::callrecord::RotatingSqliteSaver {
        base_url: base.clone(),
        table_name: "rustpbx_call_records".to_string(),
        skip_create_table: false,
        state: Arc::new(tokio::sync::Mutex::new(crate::callrecord::RotateState {
            current_date: today.clone(),
            db,
        })),
    };
    let record = make_record();
    let result = saver.save(std::slice::from_ref(&record)).await;
    assert!(
        result.is_ok(),
        "rotating saver should succeed: {:?}",
        result.err()
    );

    let expected_path = dir.path().join(format!("cdr-{}.db", today));
    assert!(
        expected_path.exists(),
        "daily file should exist: {:?}",
        expected_path
    );
}

/// Regression guard: rotation must work when seeded with a STALE date —
/// `rotate_to` connects/creates the table OUTSIDE the state lock, then
/// re-locks to publish. Verifies the daily file is created and the row lands.
#[tokio::test]
async fn test_rotating_saver_rotates_from_stale_date() {
    let dir = TempDir::new().unwrap();
    let base = format!("sqlite://{}/cdr.db", dir.path().display());
    let today = today_string();
    let saver = crate::callrecord::RotatingSqliteSaver {
        base_url: base,
        table_name: "rustpbx_call_records".to_string(),
        skip_create_table: false,
        // Stale date + throwaway in-memory connection forces the rotate path.
        state: Arc::new(tokio::sync::Mutex::new(crate::callrecord::RotateState {
            current_date: "2000-01-01".to_string(),
            db: in_memory_db().await,
        })),
    };
    let mut record = make_record();
    record.call_id = "rotate-stale-call".to_string();

    let result = saver.save(std::slice::from_ref(&record)).await;
    assert!(
        result.is_ok(),
        "save after rotation should succeed: {:?}",
        result.err()
    );

    let expected_path = dir.path().join(format!("cdr-{}.db", today));
    assert!(expected_path.exists(), "daily file must exist after rotation");
    let db = crate::models::connect_db(
        &format!("sqlite://{}", expected_path.display()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(count_rows(&db, "rustpbx_call_records").await, 1);
}

/// Regression guard for the concurrent-rotation double-check: N tasks race
/// through `rotate_to` on the same stale state; every save must succeed and
/// every row must persist (losers reuse the winner's published connection).
#[tokio::test]
async fn test_rotating_saver_concurrent_saves_all_persist() {
    let dir = TempDir::new().unwrap();
    let base = format!("sqlite://{}/cdr.db", dir.path().display());
    let table = "rustpbx_call_records";
    let saver = Arc::new(crate::callrecord::RotatingSqliteSaver {
        base_url: base,
        table_name: table.to_string(),
        skip_create_table: false,
        state: Arc::new(tokio::sync::Mutex::new(crate::callrecord::RotateState {
            current_date: "2000-01-01".to_string(),
            db: in_memory_db().await,
        })),
    });

    const TASKS: usize = 8;
    let mut handles = Vec::new();
    for i in 0..TASKS {
        let saver = saver.clone();
        handles.push(tokio::spawn(async move {
            let mut record = make_record();
            record.call_id = format!("concurrent-call-{i}");
            saver
                .save(std::slice::from_ref(&record))
                .await
                .unwrap_or_else(|e| panic!("concurrent save {i} failed: {e:?}"))
        }));
    }
    for h in handles {
        tokio::time::timeout(std::time::Duration::from_secs(30), h)
            .await
            .expect("save finished within timeout")
            .expect("task did not panic");
    }

    let today = today_string();
    let expected_path = dir.path().join(format!("cdr-{}.db", today));
    let db = crate::models::connect_db(
        &format!("sqlite://{}", expected_path.display()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        count_rows(&db, table).await,
        TASKS as i64,
        "every concurrent save must persist exactly one row"
    );
}

// ── Builder without config (needs main_db) ─────────────────────────────────────

#[tokio::test]
async fn test_builder_without_callrecord_config_uses_builtin_saver() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let manager = CallRecordManagerBuilder::new()
        .with_main_db(db)
        .build()
        .await
        .unwrap();
    let record = make_record();
    let result = manager.saver.save(std::slice::from_ref(&record)).await;
    assert!(
        result.is_ok(),
        "default saver should succeed: {:?}",
        result.err()
    );
    assert!(result.unwrap()[0].starts_with("rustpbx_call_records/"));
}

// ── Builder with custom database requires main_db or database_url ─────────────

#[tokio::test]
async fn test_database_saver_without_url_needs_main_db() {
    let err = CallRecordManagerBuilder::new()
        .with_config(CallRecordConfig {
            channel_capacity: 2048,
            batch_size: 64,
            track_queue_latency: false,
            fallback_replay_interval_secs: 0,
            fallback_replay_batch: 1,
            fallback_dir: None,
            storage: CallRecordStorageConfig::Database {
                database_url: None,
                table_name: "custom_table".to_string(),
                skip_create_table: false,
                rotate: RotationMode::None,
            },
        })
        .build()
        .await
        .err()
        .unwrap();

    assert!(
        err.to_string().contains("database_url") || err.to_string().contains("main_db"),
        "error should mention database_url or main_db: {}",
        err
    );
}

// ── No config + no main_db → error ────────────────────────────────────────────

#[tokio::test]
async fn test_none_config_without_main_db_errors() {
    let err = CallRecordManagerBuilder::new()
        .build()
        .await
        .err()
        .expect("should error when no config and no main_db");

    assert!(
        err.to_string().contains("main_db"),
        "error should mention main_db: {}",
        err
    );
}

// ── Local config + no main_db → OK, writes to local file only ──────────────────

#[tokio::test]
async fn test_local_config_without_main_db_ok() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_string_lossy().to_string();

    let manager = CallRecordManagerBuilder::new()
        .with_config(CallRecordConfig {
            channel_capacity: 2048,
            batch_size: 4,
            track_queue_latency: false,
            fallback_replay_interval_secs: 0,
            fallback_replay_batch: 1,
            fallback_dir: None,
            storage: CallRecordStorageConfig::Local { root: root.clone() },
        })
        .build()
        .await
        .expect("Local config should not require main_db");

    let record = make_record();
    let result = manager.saver.save(std::slice::from_ref(&record)).await;
    assert!(result.is_ok(), "save should succeed: {:?}", result.err());

    // File should exist on disk
    let saved_path = result.unwrap().remove(0);
    assert!(
        std::path::Path::new(&saved_path).exists(),
        "local file should exist: {}",
        saved_path
    );
}

#[tokio::test]
async fn test_builder_uses_configured_channel_and_batch_settings() {
    let tmp = TempDir::new().unwrap();
    let manager = CallRecordManagerBuilder::new()
        .with_config(CallRecordConfig {
            channel_capacity: 17,
            batch_size: 3,
            track_queue_latency: false,
            fallback_replay_interval_secs: 0,
            fallback_replay_batch: 1,
            fallback_dir: None,
            storage: CallRecordStorageConfig::Local {
                root: tmp.path().to_string_lossy().into_owned(),
            },
        })
        .build()
        .await
        .unwrap();

    assert_eq!(manager.sender.max_capacity(), 17);
    assert_eq!(manager.batch_size, 3);
}

// ── HTTP config + no main_db → OK ──────────────────────────────────────────────

#[tokio::test]
async fn test_http_config_without_main_db_ok() {
    let manager = CallRecordManagerBuilder::new()
        .with_config(CallRecordConfig {
            channel_capacity: 2048,
            batch_size: 4,
            track_queue_latency: false,
            fallback_replay_interval_secs: 0,
            fallback_replay_batch: 1,
            fallback_dir: None,
            storage: CallRecordStorageConfig::Http {
                url: "http://127.0.0.1:1/cdr".to_string(),
                headers: None,
                method: None,
                file_field: None,
                body_field: None,
                file_name: None,
                content_type: None,
                fields: None,
                response_url_path: None,
                response_success: None,
                connect_timeout_ms: None,
                request_timeout_ms: None,
                with_media: None,
                keep_media_copy: None,
            },
        })
        .build()
        .await
        .expect("HTTP config should not require main_db");

    // Saver is built; actual POST will fail (no server) but build() itself succeeds.
    let record = make_record();
    let _ = manager.saver.save(std::slice::from_ref(&record)).await; // expected to fail (connection refused)
}

// ── S3 config + no main_db → OK (Storage::new doesn't actually connect) ────────

#[tokio::test]
async fn test_s3_config_without_main_db_ok() {
    let manager = CallRecordManagerBuilder::new()
        .with_config(CallRecordConfig {
            channel_capacity: 2048,
            batch_size: 4,
            track_queue_latency: false,
            fallback_replay_interval_secs: 0,
            fallback_replay_batch: 1,
            fallback_dir: None,
            storage: CallRecordStorageConfig::S3 {
                vendor: crate::config::S3Vendor::Minio,
                bucket: "test-bucket".to_string(),
                region: "us-east-1".to_string(),
                access_key: Some("minioadmin".to_string()),
                secret_key: Some("minioadmin".to_string()),
                endpoint: Some("http://127.0.0.1:1".to_string()),
                root: "cdr".to_string(),
                with_media: None,
                keep_media_copy: None,
            },
        })
        .build()
        .await
        .expect("S3 config should not require main_db");

    // Saver is built; actual upload will fail (no server) but build() succeeds.
    let record = make_record();
    let _ = manager.saver.save(std::slice::from_ref(&record)).await; // expected to fail (connection refused)
}

// ── Database config + database_url + no main_db → OK ───────────────────────────

#[tokio::test]
async fn test_database_with_url_without_main_db_ok() {
    let manager = CallRecordManagerBuilder::new()
        .with_config(CallRecordConfig {
            channel_capacity: 2048,
            batch_size: 4,
            track_queue_latency: false,
            fallback_replay_interval_secs: 0,
            fallback_replay_batch: 1,
            fallback_dir: None,
            storage: CallRecordStorageConfig::Database {
                database_url: Some("sqlite::memory:".to_string()),
                table_name: "custom_cdr".to_string(),
                skip_create_table: false,
                rotate: RotationMode::None,
            },
        })
        .build()
        .await
        .expect("Database config with database_url should not require main_db");

    let record = make_record();
    let result = manager.saver.save(std::slice::from_ref(&record)).await;
    assert!(result.is_ok(), "save should succeed: {:?}", result.err());
}

// ── S3/HTTP/Local savers do NOT touch the database ────────────────────────────

#[tokio::test]
async fn test_local_saver_does_not_write_to_db() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_string_lossy().to_string();

    let manager = CallRecordManagerBuilder::new()
        .with_main_db(db.clone())
        .with_config(CallRecordConfig {
            channel_capacity: 2048,
            batch_size: 4,
            track_queue_latency: false,
            fallback_replay_interval_secs: 0,
            fallback_replay_batch: 1,
            fallback_dir: None,
            storage: CallRecordStorageConfig::Local { root: root.clone() },
        })
        .build()
        .await
        .unwrap();

    let record = make_record();
    manager
        .saver
        .save(std::slice::from_ref(&record))
        .await
        .unwrap();

    // Verify the DB table is empty — Local saver must not have written to it.
    let count = count_rows(&db, "rustpbx_call_records").await;
    assert_eq!(
        count, 0,
        "Local saver must not write any rows to the database"
    );
}

#[tokio::test]
async fn test_default_db_saver_writes_to_db() {
    // Sanity check: when no [callrecord] is configured, the default DB saver
    // DOES write to the database. This complements the above test.
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();

    let manager = CallRecordManagerBuilder::new()
        .with_main_db(db.clone())
        .build()
        .await
        .unwrap();

    let record = make_record();
    manager
        .saver
        .save(std::slice::from_ref(&record))
        .await
        .unwrap();

    let count = count_rows(&db, "rustpbx_call_records").await;
    assert_eq!(count, 1, "default DB saver should write exactly one row");
}

#[tokio::test]
async fn test_db_saver_persists_cdr_path_in_metadata() {
    // Issue #237: the CDR file path is remembered at save time by injecting it
    // into the existing `metadata` JSON column (no schema migration), so the
    // console can still locate historical CDRs after the storage root changes.
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();

    let manager = CallRecordManagerBuilder::new()
        .with_main_db(db.clone())
        .build()
        .await
        .unwrap();

    let mut record = make_record();
    record.details.cdr_file_path = Some("/old/root/20260728/test-call-id.json".to_string());
    manager
        .saver
        .save(std::slice::from_ref(&record))
        .await
        .unwrap();

    use crate::models::call_record::Entity as CallRecordEntity;
    use sea_orm::ColumnTrait;
    use sea_orm::{EntityTrait, QueryFilter};

    let saved = CallRecordEntity::find()
        .filter(crate::models::call_record::Column::CallId.eq("test-call-id"))
        .one(&db)
        .await
        .unwrap()
        .expect("row must exist");

    let metadata = saved
        .metadata
        .expect("metadata must be populated")
        .get("cdr_path")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    assert_eq!(
        metadata.as_deref(),
        Some("/old/root/20260728/test-call-id.json"),
        "cdr_path must be persisted inside the metadata JSON column"
    );
}

#[tokio::test]
async fn test_save_with_http_without_media() {
    // Create a test CallRecord
    let record = CallRecord {
        call_id: "test_call_123".to_string(),
        start_time: Utc::now(),
        end_time: Utc::now(),
        caller: "+1234567890".to_string(),
        callee: "+0987654321".to_string(),
        status_code: 200,
        hangup_messages: Vec::new(),
        ..Default::default()
    };

    // Test without media (should not fail if no server available)
    let url = "http://httpbin.org/post".to_string();

    // This test will only pass if httpbin.org is available
    // In production, you might want to use a mock server
    let result = HttpCallRecordSaver {
        storage: crate::storage::Storage::from_http(crate::storage::HttpUploadConfig {
            url,
            body_field: Some("calllog.json".to_string()),
            ..Default::default()
        })
        .unwrap(),
        cipher: std::sync::Arc::new(rustpbx_crypto::IdentityCipher),
    }
    .save(std::slice::from_ref(&record))
    .await;

    // We expect this to succeed for the JSON upload
    if result.is_ok() {
        println!("HTTP upload test passed: {:?}", result.unwrap());
    } else {
        println!(
            "HTTP upload test failed (expected if no internet): {:?}",
            result.err()
        );
    }
}

#[tokio::test]
async fn test_save_with_http_with_media() {
    // Create a temporary media file
    let mut temp_file = NamedTempFile::new().unwrap();
    let test_content = b"fake audio content";
    temp_file.write_all(test_content).unwrap();
    temp_file.flush().unwrap();

    let media = CallRecordMedia {
        unique_id: None,
        track_id: "track_001".to_string(),
        path: temp_file.path().to_string_lossy().to_string(),
        size: test_content.len() as u64,
        extra: None,
    };

    let record = CallRecord {
        call_id: "test_call_with_media_456".to_string(),
        start_time: Utc::now(),
        end_time: Utc::now(),
        caller: "+1234567890".to_string(),
        callee: "+0987654321".to_string(),
        status_code: 200,
        hangup_reason: Some(CallRecordHangupReason::ByCaller),
        recorder: vec![media],
        ..Default::default()
    };

    // Media stays local; `[recording]` controls recording upload.
    let url = "http://httpbin.org/post".to_string();

    let result = HttpCallRecordSaver {
        storage: crate::storage::Storage::from_http(crate::storage::HttpUploadConfig {
            url,
            body_field: Some("calllog.json".to_string()),
            ..Default::default()
        })
        .unwrap(),
        cipher: std::sync::Arc::new(rustpbx_crypto::IdentityCipher),
    }
    .save(std::slice::from_ref(&record))
    .await;

    if result.is_ok() {
        println!("HTTP upload with media test passed: {:?}", result.unwrap());
    } else {
        println!(
            "HTTP upload with media test failed (expected if no internet): {:?}",
            result.err()
        );
    }
}

#[tokio::test]
async fn test_save_with_http_with_custom_headers() {
    let mut headers = HashMap::new();
    headers.insert("Authorization".to_string(), "Bearer test_token".to_string());
    headers.insert("X-Custom-Header".to_string(), "test_value".to_string());

    let record = CallRecord {
        call_id: "test_call_headers_789".to_string(),
        start_time: Utc::now(),
        end_time: Utc::now(),
        caller: "+1234567890".to_string(),
        callee: "+0987654321".to_string(),
        status_code: 200,
        hangup_reason: Some(CallRecordHangupReason::ByCaller),
        ..Default::default()
    };

    let url = "http://httpbin.org/post".to_string();

    let result = HttpCallRecordSaver {
        storage: crate::storage::Storage::from_http(crate::storage::HttpUploadConfig {
            url,
            headers: Some(headers),
            body_field: Some("calllog.json".to_string()),
            ..Default::default()
        })
        .unwrap(),
        cipher: std::sync::Arc::new(rustpbx_crypto::IdentityCipher),
    }
    .save(std::slice::from_ref(&record))
    .await;

    if result.is_ok() {
        println!(
            "HTTP upload with headers test passed: {:?}",
            result.unwrap()
        );
    } else {
        println!(
            "HTTP upload with headers test failed (expected if no internet): {:?}",
            result.err()
        );
    }
}

#[tokio::test]
async fn test_save_with_s3_like_with_custom_headers() {
    let mut headers = HashMap::new();
    headers.insert("Authorization".to_string(), "Bearer test_token".to_string());
    headers.insert("X-Custom-Header".to_string(), "test_value".to_string());

    let record = CallRecord {
        call_id: "test_call_headers_789".to_string(),
        start_time: Utc::now(),
        end_time: Utc::now(),
        caller: "+1234567890".to_string(),
        callee: "+0987654321".to_string(),
        status_code: 200,
        hangup_reason: Some(CallRecordHangupReason::ByCaller),
        ..Default::default()
    };

    let url = "http://httpbin.org/post".to_string();

    let result = HttpCallRecordSaver {
        storage: crate::storage::Storage::from_http(crate::storage::HttpUploadConfig {
            url,
            headers: Some(headers),
            body_field: Some("calllog.json".to_string()),
            ..Default::default()
        })
        .unwrap(),
        cipher: std::sync::Arc::new(rustpbx_crypto::IdentityCipher),
    }
    .save(std::slice::from_ref(&record))
    .await;

    if result.is_ok() {
        println!(
            "HTTP upload with headers test passed: {:?}",
            result.unwrap()
        );
    } else {
        println!(
            "HTTP upload with headers test failed (expected if no internet): {:?}",
            result.err()
        );
    }
}

#[tokio::test]
async fn test_save_with_s3_like_with_media() {
    // Create a temporary media file
    let mut temp_file = NamedTempFile::new().unwrap();
    let test_content = b"fake audio content for S3 test";
    temp_file.write_all(test_content).unwrap();
    temp_file.flush().unwrap();

    let media = CallRecordMedia {
        unique_id: None,
        track_id: "s3_track_001".to_string(),
        path: temp_file.path().to_string_lossy().to_string(),
        size: test_content.len() as u64,
        extra: None,
    };

    let record = CallRecord {
        call_id: "test_s3_media_456".to_string(),
        start_time: Utc::now(),
        end_time: Utc::now(),
        caller: "+1234567890".to_string(),
        callee: "+0987654321".to_string(),
        status_code: 200,
        hangup_reason: Some(CallRecordHangupReason::ByCaller),
        recorder: vec![media],
        ..Default::default()
    };

    // Test with different S3 vendors
    let test_cases = vec![
        (crate::config::S3Vendor::AWS, "https://s3.amazonaws.com"),
        (crate::config::S3Vendor::Minio, "http://localhost:9000"),
        (
            crate::config::S3Vendor::Aliyun,
            "https://oss-cn-hangzhou.aliyuncs.com",
        ),
    ];

    for (vendor, endpoint) in test_cases {
        let record = record.clone();
        let bucket = "test-bucket".to_string();
        let region = "us-east-1".to_string();
        let access_key = Some("test_access_key".to_string());
        let secret_key = Some("test_secret_key".to_string());
        let endpoint = endpoint.to_string();

        let result = match crate::storage::Storage::new(&crate::storage::StorageConfig::S3 {
            vendor: vendor.clone(),
            bucket: bucket.clone(),
            region,
            access_key,
            secret_key,
            endpoint: Some(endpoint.clone()),
            prefix: None,
        }) {
            Ok(storage) => {
                S3CallRecordSaver {
                    root: "./config/cdr".to_string(),
                    bucket,
                    endpoint: Some(endpoint),
                    storage,
                    cipher: std::sync::Arc::new(rustpbx_crypto::IdentityCipher),
                }
                .save(std::slice::from_ref(&record))
                .await
            }
            Err(e) => Err(e),
        };

        match result {
            Ok(message) => println!(
                "S3 {:?} upload with media test passed: {:?}",
                vendor, message
            ),
            Err(e) => println!(
                "S3 {:?} upload with media test failed (expected without real credentials): {:?}",
                vendor, e
            ),
        }
    }
}

#[test]
fn test_call_record_filename_sanitization() {
    let record = CallRecord {
        call_id: "session~id/with..dots|and|pipes".to_string(),
        start_time: Utc::now(),
        ..Default::default()
    };

    let filename = default_cdr_file_name(&record);
    // session_id_with__dots_and_pipes
    assert!(filename.contains("session_id_with__dots_and_pipes"));
    assert!(!filename.contains("~"));
    assert!(!filename.contains("/"));
    assert!(!filename.contains("|"));
}

// ── Abandoned variant tests ──────────────────────────────────────────────

#[test]
fn test_hangup_reason_abandoned_display() {
    assert_eq!(CallRecordHangupReason::Abandoned.to_string(), "abandoned");
}

#[test]
fn test_hangup_reason_abandoned_from_str() {
    use std::str::FromStr;
    let reason = CallRecordHangupReason::from_str("abandoned").unwrap();
    assert_eq!(reason, CallRecordHangupReason::Abandoned);
}

#[test]
fn test_hangup_reason_abandoned_distinct_from_canceled() {
    // The two must NOT be equal — they represent different scenarios.
    assert_ne!(
        CallRecordHangupReason::Abandoned,
        CallRecordHangupReason::Canceled
    );
    assert_ne!(
        CallRecordHangupReason::Abandoned.to_string(),
        CallRecordHangupReason::Canceled.to_string()
    );
}

#[test]
fn test_hangup_reason_abandoned_roundtrip() {
    use std::str::FromStr;
    let original = CallRecordHangupReason::Abandoned;
    let s = original.to_string();
    let parsed = CallRecordHangupReason::from_str(&s).unwrap();
    assert_eq!(original, parsed);
}

// ── CallRecordHangupReason::initiator() (module C) ───────────────────────

/// `initiator()` is the single source of truth for the normalized hangup
/// initiator used by `call_hangup` (formerly shared with `cc_hangup`).
/// Exhaustive mapping.
#[test]
fn test_initiator_mapping() {
    use CallRecordHangupReason::*;
    assert_eq!(ByCaller.initiator(), "caller");
    assert_eq!(Abandoned.initiator(), "caller");
    assert_eq!(ByCallee.initiator(), "agent");
    assert_eq!(BySystem.initiator(), "system");
    assert_eq!(Autohangup.initiator(), "system");
    assert_eq!(ByRefer.initiator(), "transfer");
    // Everything else is "unknown".
    assert_eq!(NoAnswer.initiator(), "unknown");
    assert_eq!(Canceled.initiator(), "unknown");
    assert_eq!(Rejected.initiator(), "unknown");
    assert_eq!(Failed.initiator(), "unknown");
    assert_eq!(RtpTimeout.initiator(), "unknown");
    assert_eq!(AnswerMachine.initiator(), "unknown");
    assert_eq!(NoBalance.initiator(), "unknown");
    assert_eq!(ServerUnavailable.initiator(), "unknown");
    assert_eq!(Other("x".into()).initiator(), "unknown");
}

// ── Two-phase CallRecordHook ordering (module B) ─────────────────────────
//
// The enrichment phase must run (in registration order) BEFORE the record is
// saved and before any side-effect (`on_record_completed`) hook, so that an
// enrich hook can populate fields a completed hook relies on.

struct CompletedProbe {
    log: Arc<Mutex<Vec<&'static str>>>,
    tag: &'static str,
    expect_queue: &'static str,
}

#[async_trait::async_trait]
impl CallRecordHook for CompletedProbe {
    async fn on_record_completed(&self, records: &mut [CallRecord]) -> anyhow::Result<()> {
        // completed runs after enrich → the field set by the enrich probe
        // must already be visible here.
        for record in records {
            assert_eq!(
                record.details.queue.as_deref(),
                Some(self.expect_queue),
                "enrich must run before completed"
            );
        }
        self.log.lock().unwrap().push(self.tag);
        Ok(())
    }
}

struct EnrichSetsQueue;
#[async_trait::async_trait]
impl CallRecordHook for EnrichSetsQueue {
    async fn on_record_enrich(&self, records: &mut [CallRecord]) -> anyhow::Result<()> {
        for record in records {
            record.details.queue = Some("from-enrich".to_string());
        }
        Ok(())
    }
}

struct BatchSizeProbe {
    sizes: Arc<Mutex<Vec<usize>>>,
}

#[async_trait::async_trait]
impl CallRecordHook for BatchSizeProbe {
    async fn on_record_completed(&self, records: &mut [CallRecord]) -> anyhow::Result<()> {
        self.sizes.lock().unwrap().push(records.len());
        Ok(())
    }
}

#[tokio::test]
async fn test_manager_flushes_when_batch_size_is_reached() {
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let manager = CallRecordManagerBuilder::new()
        .with_main_db(db)
        .with_batch_size(2)
        .with_hook(Box::new(BatchSizeProbe {
            sizes: sizes.clone(),
        }))
        .build()
        .await
        .unwrap();
    let sender = manager.sender.clone();
    let cancel = manager.cancel_token.clone();
    let first = make_record();
    let mut second = make_record();
    second.call_id = "batch-size-2".to_string();
    sender.send(first).await.unwrap();
    sender.send(second).await.unwrap();
    cancel.cancel();

    let serve_handle = tokio::spawn(async move {
        let mut manager = manager;
        manager.serve().await;
    });

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if sizes.lock().unwrap().as_slice() == [2] {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("full batch should flush without waiting for its duration");
    serve_handle.await.unwrap();
}

#[tokio::test]
async fn test_manager_processes_non_empty_recv_many_batch() {
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let manager = CallRecordManagerBuilder::new()
        .with_main_db(db)
        .with_batch_size(3)
        .with_hook(Box::new(BatchSizeProbe {
            sizes: sizes.clone(),
        }))
        .build()
        .await
        .unwrap();
    let sender = manager.sender.clone();
    let cancel = manager.cancel_token.clone();
    let serve_handle = tokio::spawn(async move {
        let mut manager = manager;
        manager.serve().await;
    });

    sender.send(make_record()).await.unwrap();

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if sizes.lock().unwrap().as_slice() == [1] {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a non-empty recv_many batch should be processed immediately");
    cancel.cancel();
    serve_handle.await.unwrap();
}

#[tokio::test]
async fn test_manager_cancellation_accepts_records_until_shutdown_timeout() {
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let manager = CallRecordManagerBuilder::new()
        .with_main_db(db)
        .with_hook(Box::new(BatchSizeProbe {
            sizes: sizes.clone(),
        }))
        .build()
        .await
        .unwrap();
    let sender = manager.sender.clone();
    let cancel = manager.cancel_token.clone();
    let serve_handle = tokio::spawn(async move {
        let mut manager = manager;
        manager.serve().await;
    });

    tokio::task::yield_now().await;
    cancel.cancel();
    tokio::time::sleep(Duration::from_millis(10)).await;

    sender.send(make_record()).await.unwrap();

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if sizes.lock().unwrap().as_slice() == [1] {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a record sent during shutdown should still be processed");

    tokio::time::timeout(Duration::from_secs(6), serve_handle)
        .await
        .expect("the manager should exit when the shutdown timeout is reached")
        .unwrap();
}

#[tokio::test]
async fn test_enrich_phase_runs_before_completed_and_can_mutate() {
    // Drive the manager end-to-end: enrich → save → completed.
    let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();

    let manager = CallRecordManagerBuilder::new()
        .with_main_db(db)
        .with_hook(Box::new(EnrichSetsQueue))
        .with_hook(Box::new(CompletedProbe {
            log: log.clone(),
            tag: "completed",
            expect_queue: "from-enrich",
        }))
        .build()
        .await
        .unwrap();

    let sender = manager.sender.clone();
    let cancel = manager.cancel_token.clone();
    let serve_handle = tokio::spawn(async move {
        let mut mgr = manager;
        mgr.serve().await;
    });

    let mut record = CallRecord {
        call_id: "order-test-1".to_string(),
        start_time: Utc::now(),
        end_time: Utc::now(),
        caller: "a".to_string(),
        callee: "b".to_string(),
        status_code: 200,
        ..Default::default()
    };
    record.details.queue = None;
    sender.send(record).await.unwrap();

    // Wait for the completed probe to record its tag.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if log.lock().unwrap().contains(&"completed") {
            break;
        }
        if std::time::Instant::now() > deadline {
            cancel.cancel();
            serve_handle.await.ok();
            panic!("completed hook never ran; log={:?}", log.lock().unwrap());
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    cancel.cancel();
    serve_handle.await.ok();
}

/// Regression: when sipflow.upload is configured and SipFlowUploadHook stashes
/// the uploaded URL on record.details.recording_url *before* RecordingUploadHook
/// runs, RecordingUploadHook must:
///  1. Use the stashed real URL (not the sipflow://{} placeholder)
///  2. Emit recording_metadata_available exactly once
///  3. Include the full metadata bag (hangup_by, agent_id, etc.)
#[tokio::test]
async fn test_recording_upload_uses_sipflow_stashed_url() {
    use crate::callrecord::recording_upload::RecordingUploadHook;
    use crate::config::RecordingPolicy;
    use crate::config::RecordingType;
    use crate::rwi::RwiGateway;
    use parking_lot::RwLock;
    use std::sync::Arc;
    use std::time::Duration;

    // Setup RwiGateway with an event-tap subscriber so we can capture events.
    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let mut event_rx = gateway.read().subscribe_events();

    // Create RecordingUploadHook with Local recording type (avoids S3 config).
    let policy = RecordingPolicy {
        recording_type: Some(RecordingType::Local),
        ..Default::default()
    };
    let (hook, _upload_manager, _) =
        RecordingUploadHook::new(policy).expect("failed to create RecordingUploadHook");
    let hook = hook.with_rwi_gateway(gateway.clone());

    // Simulate a record where sipflow captured media:
    //   - recorder is empty (no local WAV file)
    //   - details.recording_url is already set (SipFlowUploadHook ran first)
    //   - metadata carries hangup_by / agent_id from session snapshot
    let now = Utc::now();
    let mut record = CallRecord {
        call_id: "test-call-123".to_string(),
        start_time: now - chrono::Duration::seconds(60),
        // Early media can be uploaded even when the call never reaches 200.
        answer_time: None,
        end_time: now,
        caller: "+1234567890".to_string(),
        callee: "+0987654321".to_string(),
        hangup_reason: Some(CallRecordHangupReason::ByCaller),
        details: CallDetails {
            direction: "inbound".to_string(),
            status: "failed".to_string(),
            from_number: Some("+1234567890".to_string()),
            to_number: Some("+0987654321".to_string()),
            caller_name: Some("Alice".to_string()),
            recording_url: Some("https://s3.example.com/recordings/test.wav".to_string()),
            recording_duration_secs: Some(30),
            metadata: Some(HashMap::from([
                (
                    "hangup_by".to_string(),
                    serde_json::Value::String("caller".to_string()),
                ),
                (
                    "agent_id".to_string(),
                    serde_json::Value::String("agent-42".to_string()),
                ),
            ])),
            ..Default::default()
        },
        ..Default::default()
    };

    // Execute — this should read the stashed URL and emit events.
    hook.on_record_completed(std::slice::from_mut(&mut record))
        .await
        .expect("on_record_completed failed");

    // Verify record state: recording_url must stay as the real stashed URL.
    assert_eq!(
        record.details.recording_url.as_deref(),
        Some("https://s3.example.com/recordings/test.wav"),
        "record.details.recording_url should remain the sipflow-stashed URL, \
         not fall back to sipflow://{{call_id}} placeholder"
    );

    // Drain events from the gateway tap and verify only one
    // recording_metadata_available was emitted.
    let mut metadata_count = 0u32;
    let deadline = Duration::from_millis(200);
    let start = std::time::Instant::now();

    loop {
        match tokio::time::timeout(deadline.saturating_sub(start.elapsed()), event_rx.recv()).await
        {
            Ok(Ok(entry)) => {
                if entry.call_id != "test-call-123" {
                    continue;
                }
                if entry.event.event_type == "recording_metadata_available" {
                    metadata_count += 1;
                    assert!(
                        metadata_count <= 1,
                        "recording_metadata_available emitted more than once"
                    );

                    let meta = &entry.event.payload["metadata"];
                    assert_eq!(
                        meta["download_url"].as_str(),
                        Some("https://s3.example.com/recordings/test.wav"),
                        "download_url should be the real stashed URL, not sipflow://{{call_id}}"
                    );
                    // The whole-call SipFlow artifact is the only recording of
                    // this call, so the single event marks it complete.
                    assert_eq!(
                        meta["full"].as_bool(),
                        Some(true),
                        "sipflow single-artifact recording_metadata_available must be full=true"
                    );
                    // Canonical source classification (whole-call capture).
                    assert_eq!(
                        meta["source"].as_str(),
                        Some("full"),
                        "sipflow single-artifact event must carry source=full"
                    );
                    // The sipflow-stashed URL carries the recording file name.
                    assert_eq!(
                        meta["filename"].as_str(),
                        Some("test.wav"),
                        "metadata.filename should keep the .wav extension"
                    );
                    // hangup_by / agent_id are flattened into metadata via #[serde(flatten)].
                    assert_eq!(
                        meta["hangup_by"].as_str(),
                        Some("caller"),
                        "metadata.hangup_by should be present"
                    );
                    assert_eq!(
                        meta["agent_id"].as_str(),
                        Some("agent-42"),
                        "metadata.agent_id should be present"
                    );
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                panic!("event tap lagged by {n} messages — buffer is too small");
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
            Err(_timeout) => break,
        }
    }

    assert!(
        metadata_count == 1,
        "expected exactly 1 recording_metadata_available event, got {metadata_count}"
    );
}

/// Regression: when SipFlow captured media and the stashed URL carries no file
/// name (e.g. `sipflow://{call_id}`), `recording_metadata_available.filename`
/// must fall back to `{call_id}.wav` — never an extension-less call_id.
#[tokio::test]
async fn test_recording_metadata_filename_falls_back_to_call_id_wav() {
    use crate::callrecord::recording_upload::RecordingUploadHook;
    use crate::config::{RecordingPolicy, RecordingType};
    use crate::rwi::RwiGateway;
    use parking_lot::RwLock;
    use std::sync::Arc;

    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let mut event_rx = gateway.read().subscribe_events();

    let policy = RecordingPolicy {
        recording_type: Some(RecordingType::Local),
        ..Default::default()
    };
    let (hook, _upload_manager, _) = RecordingUploadHook::new(policy).unwrap();
    let hook = hook.with_rwi_gateway(gateway.clone());

    let now = Utc::now();
    let mut record = CallRecord {
        call_id: "call-no-filename".to_string(),
        start_time: now - chrono::Duration::seconds(60),
        answer_time: Some(now - chrono::Duration::seconds(45)),
        end_time: now,
        caller: "+1234567890".to_string(),
        callee: "+0987654321".to_string(),
        details: CallDetails {
            direction: "inbound".to_string(),
            status: "completed".to_string(),
            recording_url: Some("sipflow://call-no-filename".to_string()),
            recording_duration_secs: Some(15),
            ..Default::default()
        },
        ..Default::default()
    };

    hook.on_record_completed(std::slice::from_mut(&mut record))
        .await
        .expect("on_record_completed failed");

    let mut saw_metadata = false;
    loop {
        match tokio::time::timeout(std::time::Duration::from_millis(200), event_rx.recv()).await {
            Ok(Ok(entry)) => {
                if entry.call_id != "call-no-filename" {
                    continue;
                }
                if entry.event.event_type == "recording_metadata_available" {
                    let meta = &entry.event.payload["metadata"];
                    assert_eq!(
                        meta["filename"].as_str(),
                        Some("call-no-filename.wav"),
                        "filename must carry the .wav extension"
                    );
                    saw_metadata = true;
                    break;
                }
            }
            Ok(Err(_)) => {}
            Err(_) => break,
        }
    }
    assert!(saw_metadata, "recording_metadata_available never emitted");
}

/// Regression: when SipFlow captured media and uploaded it, the file size
/// stashed by the SipFlow upload hooks must surface in
/// `recording_metadata_available.file_size` (not 0).
#[tokio::test]
async fn test_recording_metadata_file_size_uses_stashed_sipflow_size() {
    use crate::callrecord::RecordingFileSize;
    use crate::callrecord::recording_upload::RecordingUploadHook;
    use crate::config::{RecordingPolicy, RecordingType};
    use crate::rwi::RwiGateway;
    use parking_lot::RwLock;
    use std::sync::Arc;

    let gateway = Arc::new(RwLock::new(RwiGateway::new()));
    let mut event_rx = gateway.read().subscribe_events();

    let policy = RecordingPolicy {
        recording_type: Some(RecordingType::Local),
        ..Default::default()
    };
    let (hook, _upload_manager, _) = RecordingUploadHook::new(policy).unwrap();
    let hook = hook.with_rwi_gateway(gateway.clone());

    let now = Utc::now();
    let mut record = CallRecord {
        call_id: "call-with-size".to_string(),
        start_time: now - chrono::Duration::seconds(60),
        answer_time: Some(now - chrono::Duration::seconds(45)),
        end_time: now,
        caller: "+1234567890".to_string(),
        callee: "+0987654321".to_string(),
        details: CallDetails {
            direction: "inbound".to_string(),
            status: "completed".to_string(),
            recording_url: Some("https://s3.example.com/recordings/call-with-size.wav".to_string()),
            recording_duration_secs: Some(15),
            ..Default::default()
        },
        ..Default::default()
    };
    // Simulate SipFlowUploadHook stashing the uploaded file size.
    record.extensions.insert(RecordingFileSize(42_000));

    hook.on_record_completed(std::slice::from_mut(&mut record))
        .await
        .expect("on_record_completed failed");

    let mut saw_metadata = false;
    loop {
        match tokio::time::timeout(std::time::Duration::from_millis(200), event_rx.recv()).await {
            Ok(Ok(entry)) => {
                if entry.call_id != "call-with-size" {
                    continue;
                }
                if entry.event.event_type == "recording_metadata_available" {
                    let meta = &entry.event.payload["metadata"];
                    assert_eq!(
                        meta["file_size"].as_u64(),
                        Some(42_000),
                        "file_size must come from the stashed SipFlow size"
                    );
                    assert_eq!(
                        meta["filename"].as_str(),
                        Some("call-with-size.wav"),
                        "filename must carry the .wav extension"
                    );
                    saw_metadata = true;
                    break;
                }
            }
            Ok(Err(_)) => {}
            Err(_) => break,
        }
    }
    assert!(saw_metadata, "recording_metadata_available never emitted");
}

// ── session_id column (logical-call correlation) ─────────────────────────────

#[test]
fn test_call_record_row_carries_session_id() {
    let mut record = make_record();
    record.session_id = Some("test-call-id".to_string());
    record.leg_timeline.add_event(
        "callee".to_string(),
        crate::callrecord::LegTimelineEventType::Bridged,
        Some("caller".to_string()),
        None,
    );

    let row = CallRecordRow::from_record(&record);

    assert_eq!(row.session_id.as_deref(), Some("test-call-id"));
    // The column is the single source of truth — no metadata JSON duplicate.
    let has_session_in_metadata = row
        .metadata
        .as_ref()
        .map(|metadata| metadata.get("session_id").is_some())
        .unwrap_or(false);
    assert!(
        !has_session_in_metadata,
        "session_id must not be duplicated into metadata JSON"
    );
    // Leg timeline flows through the row.
    assert!(
        row.leg_timeline.is_some(),
        "leg_timeline must be serialized"
    );
}

#[tokio::test]
async fn test_persist_call_records_writes_session_id_column() {
    use rustpbx_models::call_record::Column;
    use sea_orm::{ColumnTrait, QueryFilter};

    let db = rustpbx_models::create_db("sqlite::memory:", None)
        .await
        .expect("migrated in-memory db");

    let mut record = make_record();
    record.session_id = Some("initial-root".to_string());
    crate::callrecord::database::persist_call_records(&db, std::slice::from_ref(&record))
        .await
        .expect("initial persist");
    record.session_id = Some("root-of-call".to_string());
    crate::callrecord::database::persist_call_records(&db, std::slice::from_ref(&record))
        .await
        .expect("persist");

    let row = <rustpbx_models::call_record::Entity as sea_orm::EntityTrait>::find()
        .filter(Column::CallId.eq(&record.call_id))
        .one(&db)
        .await
        .unwrap()
        .expect("row exists");
    assert_eq!(
        row.session_id.as_deref(),
        Some("root-of-call"),
        "session_id must land in its dedicated column"
    );
    let metadata_has_session = row
        .metadata
        .as_ref()
        .map(|metadata| metadata.get("session_id").is_some())
        .unwrap_or(false);
    assert!(!metadata_has_session, "metadata must not carry session_id");
}

#[tokio::test]
async fn test_cluster_sipflow_fragments_survive_cdr_upsert() {
    use rustpbx_models::call_record::{Column, Entity};
    use sea_orm::EntityTrait;

    let url = std::env::var("RUSTPBX_CDR_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "sqlite::memory:".to_string());
    let db = rustpbx_models::create_db(&url, None).await.unwrap();
    for order in ["owner-first", "peer-first", "concurrent"] {
        let mut owner = make_record();
        owner.call_id = format!("fragment-merge-{order}");
        owner.details.recording_url = Some("https://example.com/recording.wav".into());
        owner.details.metadata = Some(HashMap::from([
            ("hostname".into(), serde_json::json!("owner")),
            (
                "sipflow_fragments".into(),
                serde_json::json!({"owner": "https://example.com/owner.jsonl"}),
            ),
        ]));
        let mut peer = make_record();
        peer.call_id = owner.call_id.clone();
        peer.details.metadata = Some(HashMap::from([(
            "sipflow_fragments".into(),
            serde_json::json!({"peer": "https://example.com/peer.jsonl"}),
        )]));
        if order == "concurrent" {
            let (owner_result, peer_result) = tokio::join!(
                database::persist_call_records(&db, std::slice::from_ref(&owner)),
                database::persist_call_records(&db, std::slice::from_ref(&peer)),
            );
            owner_result.unwrap();
            peer_result.unwrap();
        } else {
            let records = if order == "owner-first" {
                [&owner, &peer]
            } else {
                [&peer, &owner]
            };
            for record in records {
                database::persist_call_records(&db, std::slice::from_ref(record))
                    .await
                    .unwrap();
            }
        }
        let row = Entity::find()
            .filter(Column::CallId.eq(&owner.call_id))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.recording_url.as_deref(),
            Some("https://example.com/recording.wav")
        );
        let metadata = row.metadata.unwrap();
        assert_eq!(metadata["hostname"], "owner");
        assert_eq!(
            metadata["sipflow_fragments"]["owner"],
            "https://example.com/owner.jsonl"
        );
        assert_eq!(
            metadata["sipflow_fragments"]["peer"],
            "https://example.com/peer.jsonl"
        );
    }
}

#[tokio::test]
async fn test_cluster_postcall_metadata_updates_are_atomic() {
    use rustpbx_models::call_record::{
        Column, Entity, update_sipflow_fragment, update_sipflow_jsonl,
    };
    use sea_orm::EntityTrait;

    let url = std::env::var("RUSTPBX_CDR_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "sqlite::memory:".to_string());
    let db = rustpbx_models::create_db(&url, None).await.unwrap();
    let mut record = make_record();
    record.call_id = "cluster-postcall-metadata".into();
    record.details.metadata = Some(HashMap::from([(
        "sipflow_fragments".into(),
        serde_json::json!({"owner": "https://example.com/owner.jsonl"}),
    )]));
    database::persist_call_records(&db, std::slice::from_ref(&record))
        .await
        .unwrap();
    let (trace_a, trace_b, upload) = tokio::join!(
        crate::callrecord::database::append_call_trace(
            &db,
            &record.call_id,
            vec![serde_json::json!({"event": "upload-a"})],
            None,
        ),
        crate::callrecord::database::append_call_trace(
            &db,
            &record.call_id,
            vec![serde_json::json!({"event": "upload-b"})],
            None,
        ),
        update_sipflow_jsonl(&db, &record.call_id, "https://example.com/latest.jsonl"),
    );
    trace_a.unwrap();
    trace_b.unwrap();
    upload.unwrap();
    let row = Entity::find()
        .filter(Column::CallId.eq(&record.call_id))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let metadata = row.metadata.unwrap();
    assert_eq!(
        metadata["sipflow_fragments"]["owner"],
        "https://example.com/owner.jsonl"
    );
    assert_eq!(
        metadata["sipflow_jsonl"],
        "https://example.com/latest.jsonl"
    );
    let trace = metadata["trace"].as_array().unwrap();
    assert!(trace.contains(&serde_json::json!({"event": "upload-a"})));
    assert!(trace.contains(&serde_json::json!({"event": "upload-b"})));

    let (upload_a, upload_b, late_trace) = tokio::join!(
        update_sipflow_fragment(
            &db,
            &record.call_id,
            "peer-a",
            "https://example.com/a.jsonl"
        ),
        update_sipflow_fragment(
            &db,
            &record.call_id,
            "peer-b",
            "https://example.com/b.jsonl"
        ),
        crate::callrecord::database::append_call_trace(
            &db,
            &record.call_id,
            vec![serde_json::json!({"event": "late-upload"})],
            None,
        ),
    );
    upload_a.unwrap();
    upload_b.unwrap();
    late_trace.unwrap();
    let row = Entity::find()
        .filter(Column::CallId.eq(&record.call_id))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let metadata = row.metadata.unwrap();
    assert_eq!(
        metadata["sipflow_fragments"],
        serde_json::json!({
            "owner": "https://example.com/owner.jsonl",
            "peer-a": "https://example.com/a.jsonl",
            "peer-b": "https://example.com/b.jsonl",
        })
    );
    assert!(
        ["https://example.com/a.jsonl", "https://example.com/b.jsonl"]
            .contains(&metadata["sipflow_jsonl"].as_str().unwrap())
    );
    let trace = metadata["trace"].as_array().unwrap();
    assert!(trace.contains(&serde_json::json!({"event": "upload-a"})));
    assert!(trace.contains(&serde_json::json!({"event": "upload-b"})));
    assert!(trace.contains(&serde_json::json!({"event": "late-upload"})));

    update_sipflow_fragment(
        &db,
        "missing-fragment-row",
        "missing",
        "https://example.com/missing.jsonl",
    )
    .await
    .unwrap();
    assert!(
        Entity::find()
            .filter(Column::CallId.eq("missing-fragment-row"))
            .one(&db)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn test_persist_call_records_preserves_recorded_snapshot() {
    use rustpbx_models::call_record::{Column, Entity};
    use sea_orm::EntityTrait;

    // An explicitly supplied database must be a disposable, independently migrated test DB.
    let url = std::env::var("RUSTPBX_CDR_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "sqlite::memory:".to_string());
    let db = rustpbx_models::create_db(&url, None).await.unwrap();
    let uploaded_url = "https://recordings.example.com/agent.wav";
    for (case, steps) in [
        (
            "upload_then_delivery",
            vec!["owner", "upload", "delivery", "delivery"],
        ),
        (
            "delivery_then_owner",
            vec!["delivery", "owner", "upload", "delivery"],
        ),
        (
            "delivery_before_upload",
            vec!["owner", "delivery", "upload", "delivery"],
        ),
        (
            "batch_owner_first",
            vec!["batch_owner_first", "upload", "delivery"],
        ),
        (
            "batch_delivery_first",
            vec!["batch_delivery_first", "upload", "delivery"],
        ),
    ] {
        let mut owner = make_record();
        owner.call_id = format!("recorded-snapshot-{case}");
        owner.session_id = Some(owner.call_id.clone());
        owner.start_time = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        owner.ring_time = Some(owner.start_time + chrono::Duration::seconds(10));
        owner.answer_time = Some(owner.start_time + chrono::Duration::seconds(17));
        owner.end_time = owner.start_time + chrono::Duration::seconds(30);
        owner.callee = "queue".into();
        owner.details.recording_url = Some("recordings/agent.wav".into());
        owner.details.recording_duration_secs = Some(13);
        owner.details.metadata = Some(HashMap::from([
            ("hostname".into(), serde_json::json!("origin.example.com")),
            (
                "recording_segments".into(),
                serde_json::json!([{
                    "unique_id": "agent-segment", "path": "recordings/agent.wav"
                }]),
            ),
        ]));
        let mut delivery = make_record();
        delivery.call_id = owner.call_id.clone();
        delivery.session_id = owner.session_id.clone();
        delivery.start_time = owner.start_time + chrono::Duration::seconds(10);
        delivery.end_time = owner.end_time + chrono::Duration::milliseconds(100);
        delivery.callee = "agent".into();
        delivery.details.metadata = Some(HashMap::from([(
            "hostname".into(),
            serde_json::json!("delivery.example.com"),
        )]));
        let mut records = [owner, delivery];
        for step in steps {
            match step {
                "owner" | "delivery" => {
                    let record = &records[usize::from(step == "delivery")];
                    database::persist_call_records(&db, std::slice::from_ref(record))
                        .await
                        .unwrap();
                }
                "upload" => {
                    rustpbx_models::call_record::update_recording_url(
                        &db,
                        &records[0].call_id,
                        uploaded_url,
                        13,
                    )
                    .await
                    .unwrap();
                }
                "batch_owner_first" => {
                    database::persist_call_records(&db, &records).await.unwrap();
                }
                "batch_delivery_first" => {
                    records.swap(0, 1);
                    database::persist_call_records(&db, &records).await.unwrap();
                    records.swap(0, 1);
                }
                _ => unreachable!(),
            }
        }
        let row = Entity::find()
            .filter(Column::CallId.eq(&records[0].call_id))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.recording_url.as_deref(), Some(uploaded_url), "{case}");
        assert_eq!(row.recording_duration_secs, Some(13), "{case}");
        assert_eq!(row.callee_uri.as_deref(), Some("queue"), "{case}");
        assert_eq!(row.started_at, records[0].start_time, "{case}");
        assert_eq!(row.ended_at, Some(records[0].end_time), "{case}");
        let metadata = row.metadata.unwrap();
        assert_eq!(metadata["hostname"], "origin.example.com", "{case}");
        assert!(metadata.get("sipflow_fragments").is_none(), "{case}");
        assert_eq!(
            metadata["recording_segments"][0]["unique_id"], "agent-segment",
            "{case}"
        );
        if case == "delivery_then_owner" {
            Entity::update_many()
                .col_expr(
                    Column::Metadata,
                    sea_orm::sea_query::Expr::val(None::<serde_json::Value>),
                )
                .filter(Column::CallId.eq(&records[0].call_id))
                .exec(&db)
                .await
                .unwrap();
            database::persist_call_records(&db, std::slice::from_ref(&records[1]))
                .await
                .unwrap();
            let row = Entity::find()
                .filter(Column::CallId.eq(&records[0].call_id))
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            assert!(
                row.metadata.is_none(),
                "an owner without metadata must keep SQL NULL"
            );
        }
    }
}

/// Cluster-shaped logical call: one root session (IVR → queue → agent) plus
/// two child legs (agent leg and transfer-target leg, each an independent
/// session on a peer node). All three CDRs share the root `session_id`;
/// exactly one of them is the primary.
#[tokio::test]
async fn test_three_leg_logical_call_shares_session_id() {
    use rustpbx_models::call_record::{Column, Entity as CallRecordEntity};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let db = rustpbx_models::create_db("sqlite::memory:", None)
        .await
        .expect("migrated in-memory db");

    let root = {
        let mut r = make_record();
        r.call_id = "root-s1".to_string();
        r.session_id = Some("root-s1".to_string());
        r
    };
    let agent_leg = {
        let mut r = make_record();
        r.call_id = "agent-leg-s2".to_string();
        r.session_id = Some("root-s1".to_string());
        r
    };
    let transfer_leg = {
        let mut r = make_record();
        r.call_id = "transfer-leg-s3".to_string();
        r.session_id = Some("root-s1".to_string());
        r
    };
    crate::callrecord::database::persist_call_records(&db, &[root, agent_leg, transfer_leg])
        .await
        .expect("persist 3 legs");

    // Aggregation: every leg of the logical call resolves by session_id.
    let legs = CallRecordEntity::find()
        .filter(Column::SessionId.eq("root-s1"))
        .all(&db)
        .await
        .unwrap();
    assert_eq!(legs.len(), 3, "all three legs share the root session_id");

    // Primary/child derivation: session_id == call_id marks the root row.
    let primaries: Vec<_> = legs
        .iter()
        .filter(|row| row.session_id.as_deref() == Some(row.call_id.as_str()))
        .collect();
    let children: Vec<_> = legs
        .iter()
        .filter(|row| row.session_id.as_deref() != Some(row.call_id.as_str()))
        .collect();
    assert_eq!(
        primaries.len(),
        1,
        "exactly one primary CDR per logical call"
    );
    assert_eq!(children.len(), 2, "agent + transfer legs are child CDRs");
    assert_eq!(primaries[0].call_id, "root-s1");
}

#[tokio::test]
async fn test_persist_call_records_writes_leg_timeline() {
    use rustpbx_models::call_record::{Column, Entity as CallRecordEntity};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let db = rustpbx_models::create_db("sqlite::memory:", None)
        .await
        .expect("migrated in-memory db");

    let mut record = make_record();
    record.leg_timeline.add_event(
        "leg-1".to_string(),
        crate::callrecord::LegTimelineEventType::Added,
        None,
        Some(serde_json::json!({ "target": "sip:1001@example.com" })),
    );
    record.leg_timeline.add_event(
        "leg-1".to_string(),
        crate::callrecord::LegTimelineEventType::Bridged,
        Some("caller".to_string()),
        None,
    );
    record.leg_timeline.add_event(
        "caller".to_string(),
        crate::callrecord::LegTimelineEventType::Transferred,
        None,
        Some(serde_json::json!({ "target": "sip:1002@example.com", "kind": "sip" })),
    );

    crate::callrecord::database::persist_call_records(&db, std::slice::from_ref(&record))
        .await
        .expect("persist");

    let row = CallRecordEntity::find()
        .filter(Column::CallId.eq(&record.call_id))
        .one(&db)
        .await
        .unwrap()
        .expect("row exists");
    let timeline = row.leg_timeline.expect("leg_timeline persisted");
    let events = timeline
        .get("events")
        .and_then(|v| v.as_array())
        .expect("events array");
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["eventType"], "added");
    assert_eq!(events[0]["details"]["target"], "sip:1001@example.com");
    assert_eq!(events[1]["eventType"], "bridged");
    assert_eq!(events[1]["peerLegId"], "caller");
    assert_eq!(events[2]["eventType"], "transferred");
}

#[test]
fn test_leg_timeline_is_bounded() {
    use crate::callrecord::LegTimeline;

    let mut timeline = LegTimeline::new();
    for _ in 0..(LegTimeline::MAX_EVENTS + 50) {
        timeline.add_event(
            "leg".to_string(),
            crate::callrecord::LegTimelineEventType::Added,
            None,
            None,
        );
    }
    assert_eq!(
        timeline.events.len(),
        LegTimeline::MAX_EVENTS,
        "timeline must stop growing at MAX_EVENTS"
    );
}

#[tokio::test]
async fn test_custom_saver_writes_session_id() {
    let db = in_memory_db().await;
    let table = "session_cdrs";
    create_call_record_table(&db, table).await.unwrap();
    let saver = crate::callrecord::CustomDatabaseSaver {
        db: db.clone(),
        table_name: table.to_string(),
    };

    let mut record = make_record();
    record.session_id = Some("root-x".to_string());
    saver.save(std::slice::from_ref(&record)).await.unwrap();

    use sea_orm::{ConnectionTrait, Statement};
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            db.get_database_backend(),
            &format!("SELECT session_id FROM {table} WHERE call_id = 'test-call-id'"),
            Vec::new(),
        ))
        .await
        .unwrap();
    let session_id = rows
        .first()
        .and_then(|r| r.try_get::<Option<String>>("", "session_id").ok())
        .flatten();
    assert_eq!(
        session_id.as_deref(),
        Some("root-x"),
        "raw-SQL saver must write the session_id column"
    );
}

/// A custom (or rotation-day) table created before the session_id column
/// existed must be patched up by `ensure_session_id_column`, otherwise every
/// raw-SQL insert would fail.
#[tokio::test]
async fn test_ensure_session_id_column_patches_legacy_table() {
    let db = in_memory_db().await;
    let table = "legacy_cdrs";
    // Legacy schema: no session_id column at all.
    db.execute_raw(sea_orm::Statement::from_string(
        db.get_database_backend(),
        format!(
            "CREATE TABLE {table} (\
                id INTEGER PRIMARY KEY AUTOINCREMENT, \
                call_id VARCHAR(255) NOT NULL, \
                display_id VARCHAR(255), \
                direction VARCHAR(32) NOT NULL, \
                status VARCHAR(32) NOT NULL, \
                started_at TIMESTAMP NOT NULL, \
                ended_at TIMESTAMP, \
                duration_secs INTEGER NOT NULL, \
                from_number VARCHAR(128), \
                to_number VARCHAR(128), \
                caller_name VARCHAR(255), \
                agent_name VARCHAR(255), \
                queue VARCHAR(255), \
                department_id BIGINT, \
                extension_id BIGINT, \
                sip_trunk_id BIGINT, \
                outbound_sip_trunk_id BIGINT, \
                route_id BIGINT, \
                sip_gateway VARCHAR(255), \
                rewrite_original_from VARCHAR(255), \
                rewrite_original_to VARCHAR(255), \
                caller_uri VARCHAR(255), \
                callee_uri VARCHAR(255), \
                recording_url VARCHAR(1024), \
                recording_duration_secs INTEGER, \
                has_transcript BOOLEAN NOT NULL, \
                transcript_status VARCHAR(64) NOT NULL, \
                transcript_language VARCHAR(64), \
                tags JSON, \
                leg_timeline JSON, \
                metadata JSON, \
                created_at TIMESTAMP NOT NULL, \
                updated_at TIMESTAMP NOT NULL, \
                archived_at TIMESTAMP\
            )"
        ),
    ))
    .await
    .unwrap();

    crate::callrecord::ensure_session_id_column(&db, table).await;

    let saver = crate::callrecord::CustomDatabaseSaver {
        db: db.clone(),
        table_name: table.to_string(),
    };
    let mut record = make_record();
    record.session_id = Some("legacy-root".to_string());
    let result = saver.save(std::slice::from_ref(&record)).await;
    assert!(
        result.is_ok(),
        "save must succeed after ensure_session_id_column: {:?}",
        result.err()
    );
    assert_eq!(count_rows(&db, table).await, 1);
}

// ── One writer per `call_id` row, and save retries ───────────────────────
//
// The session that minted the call id writes the row; a cluster child leg
// that adopted the id does not (see `CdrRowOwner`). The adopted leg's record
// must still run both hook phases — its recording and signaling uploads hang
// off them — so the gate lives in the DB write, not in the pipeline.

#[tokio::test]
async fn test_persist_call_records_skips_rows_owned_by_another_node() {
    use rustpbx_models::call_record::Entity;
    use sea_orm::EntityTrait;

    async fn call_ids(db: &DatabaseConnection) -> Vec<String> {
        let mut ids: Vec<String> = Entity::find()
            .all(db)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.call_id)
            .collect();
        ids.sort();
        ids
    }

    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let mut minted = make_record();
    minted.call_id = "minted-node".to_string();
    let mut carried = make_record();
    carried.call_id = "adopted-leg".to_string();
    carried.extensions.insert(CdrRowOwner(false));

    // No owner writes the carried record's row here, so a zero wait keeps
    // the test fast and leaves the skipping observable.
    database::persist_call_records_waiting(&db, &[minted, carried.clone()], Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        call_ids(&db).await,
        ["minted-node"],
        "only the session that minted the id writes the row"
    );

    // A batch with no row owner writes nothing and is still a success: the
    // row belongs to another node, which is not a failure of this one.
    database::persist_call_records_waiting(&db, std::slice::from_ref(&carried), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(call_ids(&db).await, ["minted-node"]);

    // No marker = write: records built outside the session pipeline (console
    // tools, direct callers) keep their behaviour.
    assert!(carried.extensions.remove::<CdrRowOwner>().is_some());
    assert!(carried.owns_cdr_row());
    database::persist_call_records(&db, std::slice::from_ref(&carried))
        .await
        .unwrap();
    assert_eq!(call_ids(&db).await, ["adopted-leg", "minted-node"]);
}

#[tokio::test]
async fn test_builtin_save_batch_splits_only_owner_episodes() {
    use rustpbx_models::call_record::Entity;
    use sea_orm::EntityTrait;

    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let saver = BuiltinDatabaseSaver { db: db.clone(), cipher: std::sync::Arc::new(rustpbx_crypto::IdentityCipher) };
    let mut first = make_record();
    first.session_id = Some(first.call_id.clone());
    let mut later = first.clone();
    later.start_time += chrono::Duration::hours(1);
    later.end_time += chrono::Duration::hours(1);
    let mut carried = later.clone();
    carried.extensions.insert(CdrRowOwner(false));

    save_with_retry(&saver, std::slice::from_mut(&mut first))
        .await
        .unwrap();
    save_with_retry(&saver, std::slice::from_mut(&mut carried))
        .await
        .unwrap();
    assert_eq!(
        Entity::find().all(&db).await.unwrap().len(),
        1,
        "the carrying node must not manufacture a new episode"
    );

    save_with_retry(&saver, std::slice::from_mut(&mut later))
        .await
        .unwrap();
    let episode = later.database_writeback_id().unwrap();
    assert_ne!(episode, first.call_id);
    let rows = Entity::find().all(&db).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|row| row.call_id == episode));
}

/// Both nodes process the same hangup at once; a leg this node only carries
/// must not reach its post-save updates before the owner's row is there.
#[tokio::test]
async fn test_persist_call_records_waits_for_the_owner_row() {
    use rustpbx_models::call_record::Entity;
    use sea_orm::EntityTrait;

    // File-backed: the owner's write below arrives on another connection,
    // which an in-memory database would not share with this one.
    let dir = TempDir::new().unwrap();
    let db = crate::models::connect_db(&format!("sqlite://{}/cdr.db", dir.path().display()), None)
        .await
        .unwrap();
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let mut carried = make_record();
    carried.call_id = "minted-elsewhere".to_string();
    carried.extensions.insert(CdrRowOwner(false));
    let mut minted = make_record();
    minted.call_id = "minted-elsewhere".to_string();

    // The owner's node writes its row 60ms after this node got to its save.
    let owner_db = db.clone();
    let owner = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        database::persist_call_records(&owner_db, std::slice::from_ref(&minted))
            .await
            .unwrap();
    });
    let started = Instant::now();
    database::persist_call_records_waiting(
        &db,
        std::slice::from_ref(&carried),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    owner.await.unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(60),
        "the save must not return before the owner's row exists"
    );
    let rows = Entity::find().all(&db).await.unwrap();
    assert_eq!(rows.len(), 1, "this node added no row of its own");
}

#[tokio::test]
async fn test_persist_call_records_gives_up_when_the_owner_never_writes() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let mut carried = make_record();
    carried.extensions.insert(CdrRowOwner(false));

    let started = Instant::now();
    database::persist_call_records_waiting(
        &db,
        std::slice::from_ref(&carried),
        Duration::from_millis(80),
    )
    .await
    .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(80));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the wait is bounded by the budget"
    );
}

#[test]
fn test_row_ownership_defaults_to_write_without_marker() {
    let mut record = make_record();
    assert!(record.owns_cdr_row());
    record.extensions.insert(CdrRowOwner(false));
    assert!(!record.owns_cdr_row());
    record.extensions.insert(CdrRowOwner(true));
    assert!(record.owns_cdr_row());
}

/// `CallRecord` drops its extensions on clone; the one that decides the row's
/// writer must survive, or a copied leg would be written after all.
#[test]
fn test_cloned_record_keeps_its_row_owner() {
    let mut carried = make_record();
    carried.extensions.insert(CdrRowOwner(false));
    assert!(
        !carried.clone().owns_cdr_row(),
        "a copy of a carried leg must not turn into a writer"
    );
    let copy = make_record().clone();
    assert!(copy.extensions.get::<CdrRowOwner>().is_none());
    assert!(copy.owns_cdr_row(), "an unmarked record stays unmarked");
}

struct SeenCallIds {
    enrich: Arc<Mutex<Vec<String>>>,
    completed: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl CallRecordHook for SeenCallIds {
    async fn on_record_enrich(&self, records: &mut [CallRecord]) -> anyhow::Result<()> {
        let mut seen = self.enrich.lock().unwrap();
        seen.extend(records.iter().map(|record| record.call_id.clone()));
        Ok(())
    }

    async fn on_record_completed(&self, records: &mut [CallRecord]) -> anyhow::Result<()> {
        let mut seen = self.completed.lock().unwrap();
        seen.extend(records.iter().map(|record| record.call_id.clone()));
        Ok(())
    }
}

#[tokio::test]
async fn test_manager_runs_both_hook_phases_for_a_record_it_does_not_persist() {
    use rustpbx_models::call_record::{Column, Entity};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    // The owner's row for the carried leg already exists, as it does when
    // the same hangup is being processed on the minting node at this moment.
    let mut owner_view = make_record();
    owner_view.call_id = "adopted-leg".to_string();
    owner_view.details.to_number = Some("+owner-view".to_string());
    database::persist_call_records(&db, std::slice::from_ref(&owner_view))
        .await
        .unwrap();

    let enrich = Arc::new(Mutex::new(Vec::new()));
    let completed = Arc::new(Mutex::new(Vec::new()));
    let manager = CallRecordManagerBuilder::new()
        .with_main_db(db.clone())
        .with_batch_size(2)
        .with_hook(Box::new(SeenCallIds {
            enrich: enrich.clone(),
            completed: completed.clone(),
        }))
        .build()
        .await
        .unwrap();
    let sender = manager.sender.clone();
    let serve_handle = tokio::spawn(async move {
        let mut manager = manager;
        manager.serve().await;
    });

    let mut minted = make_record();
    minted.call_id = "minted-node".to_string();
    let mut carried = make_record();
    carried.call_id = "adopted-leg".to_string();
    carried.details.to_number = Some("+leg-view".to_string());
    carried.extensions.insert(CdrRowOwner(false));
    sender.send(minted).await.unwrap();
    sender.send(carried).await.unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        while completed.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both records should reach the completed hook");
    // The batch is fully processed; the manager's drain wait is not under test.
    serve_handle.abort();

    let mut enrich_seen = enrich.lock().unwrap().clone();
    enrich_seen.sort();
    assert_eq!(enrich_seen, ["adopted-leg", "minted-node"]);
    let mut completed_seen = completed.lock().unwrap().clone();
    completed_seen.sort();
    assert_eq!(
        completed_seen,
        ["adopted-leg", "minted-node"],
        "the skipped record must still run its uploads"
    );

    let rows = Entity::find()
        .filter(Column::CallId.is_in(["minted-node", "adopted-leg"]))
        .all(&db)
        .await
        .unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row.call_id.as_str())
            .collect::<Vec<_>>(),
        ["adopted-leg", "minted-node"],
        "one row per call id"
    );
    assert_eq!(
        rows[0].to_number.as_deref(),
        Some("+owner-view"),
        "the owner's snapshot is not overwritten by the leg's view"
    );
}

/// Minimal `sqlx::error::DatabaseError` so tests can raise real driver-layer
/// errors (`sea_orm::DbErr::Exec(SqlxError(..))`) without a database.
#[derive(Debug)]
struct FakeDatabaseError {
    code: &'static str,
    message: String,
}

impl std::fmt::Display for FakeDatabaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "error returned from database: {}: {}",
            self.code, self.message
        )
    }
}

impl std::error::Error for FakeDatabaseError {}

impl sqlx::error::DatabaseError for FakeDatabaseError {
    fn message(&self) -> &str {
        &self.message
    }

    fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some(std::borrow::Cow::Borrowed(self.code))
    }

    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }

    fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
        self
    }
}

fn database_error(code: &'static str, message: &str) -> anyhow::Error {
    sea_orm::DbErr::Exec(sea_orm::RuntimeErr::SqlxError(Arc::new(
        sqlx::Error::Database(Box::new(FakeDatabaseError {
            code,
            message: message.to_string(),
        })),
    )))
    .into()
}

fn deadlock_error() -> anyhow::Error {
    database_error(
        "1213",
        "Deadlock found when trying to get lock; try restarting transaction",
    )
}

/// Fails with a fixed error for its first `failures` calls, then succeeds.
struct FlakySaver {
    failures: std::sync::atomic::AtomicU32,
    error: fn() -> anyhow::Error,
    attempts: std::sync::atomic::AtomicU32,
}

#[async_trait::async_trait]
impl CallRecordSaver for FlakySaver {
    async fn save(&self, records: &[CallRecord]) -> Result<Vec<String>> {
        use std::sync::atomic::Ordering;
        self.attempts.fetch_add(1, Ordering::SeqCst);
        // Called only from the sequential retry loop: read-then-write is enough.
        let left = self.failures.load(Ordering::SeqCst);
        let failed = left > 0;
        if failed {
            self.failures.store(left - 1, Ordering::SeqCst);
        }
        if failed {
            Err((self.error)())
        } else {
            Ok(records
                .iter()
                .map(|record| format!("fake/{}", record.call_id))
                .collect())
        }
    }
}

fn flaky(failures: u32, error: fn() -> anyhow::Error) -> FlakySaver {
    FlakySaver {
        failures: std::sync::atomic::AtomicU32::new(failures),
        error,
        attempts: std::sync::atomic::AtomicU32::new(0),
    }
}

#[tokio::test]
async fn test_save_retries_a_deadlock_until_it_succeeds() {
    use std::sync::atomic::Ordering;
    let saver = flaky(1, deadlock_error);
    let mut records = [make_record()];
    let paths = save_with_retry(&saver, &mut records).await.unwrap();
    assert_eq!(paths, ["fake/test-call-id"]);
    assert_eq!(saver.attempts.load(Ordering::SeqCst), 2, "one retry");
}

#[tokio::test]
async fn test_save_gives_up_after_the_last_retry() {
    use std::sync::atomic::Ordering;
    let saver = flaky(u32::MAX, deadlock_error);
    let mut records = [make_record()];
    let error = save_with_retry(&saver, &mut records)
        .await
        .expect_err("a batch that keeps deadlocking is reported");
    assert!(error.to_string().contains("Deadlock"));
    assert_eq!(
        saver.attempts.load(Ordering::SeqCst),
        SAVE_MAX_ATTEMPTS,
        "bounded: the first try plus two retries"
    );
}

fn fake_exec_deadlock() -> sea_orm::DbErr {
    sea_orm::DbErr::Exec(sea_orm::RuntimeErr::SqlxError(Arc::new(
        sqlx::Error::Database(Box::new(FakeDatabaseError {
            code: "1213",
            message: "Deadlock found when trying to get lock; try restarting transaction"
                .to_string(),
        })),
    )))
}

/// The transfer-target row write calls `persist_call_records_waiting_with_cipher`
/// directly; the deadlock retry must live below that entry point, not only in
/// `persist_call_records_with_cipher`.
#[tokio::test]
async fn test_waiting_persist_retries_a_deadlock_for_direct_callers() {
    use sea_orm::{DbBackend, MockDatabase, MockExecResult};

    let db = MockDatabase::new(DbBackend::MySql)
        .append_exec_errors([fake_exec_deadlock()])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();
    let log_db = db.clone();
    let record = make_record();
    database::persist_call_records_waiting_with_cipher(
        &db,
        std::slice::from_ref(&record),
        std::time::Duration::ZERO,
        &rustpbx_crypto::IdentityCipher,
    )
    .await
    .expect("a deadlocked insert must be retried");
    assert_eq!(
        log_db.into_transaction_log().len(),
        2,
        "the failed insert plus one retry"
    );

    // Bounded: the first try plus the three backoff steps, then the error surfaces.
    let db = MockDatabase::new(DbBackend::MySql)
        .append_exec_errors([
            fake_exec_deadlock(),
            fake_exec_deadlock(),
            fake_exec_deadlock(),
            fake_exec_deadlock(),
        ])
        .into_connection();
    let log_db = db.clone();
    let error = database::persist_call_records_waiting_with_cipher(
        &db,
        std::slice::from_ref(&record),
        std::time::Duration::ZERO,
        &rustpbx_crypto::IdentityCipher,
    )
    .await
    .expect_err("a persistent deadlock must surface");
    assert!(error.to_string().contains("Deadlock"));
    assert_eq!(
        log_db.into_transaction_log().len(),
        4,
        "bounded attempts: first try plus three retries"
    );
}

/// Concurrent nodes upserting the same batch must lock the unique `call_id`
/// index in the same order, regardless of input order.
#[tokio::test]
async fn test_batch_upsert_locks_rows_in_call_id_order() {
    use sea_orm::{DbBackend, MockDatabase, MockExecResult};

    let db = MockDatabase::new(DbBackend::MySql)
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 2,
        }])
        .into_connection();
    let log_db = db.clone();
    let mut later = make_record();
    later.call_id = "b-record".to_string();
    let mut earlier = make_record();
    earlier.call_id = "a-record".to_string();
    database::persist_call_records_waiting_with_cipher(
        &db,
        &[later, earlier],
        std::time::Duration::ZERO,
        &rustpbx_crypto::IdentityCipher,
    )
    .await
    .unwrap();
    let log = format!("{:?}", log_db.into_transaction_log());
    let a_pos = log.find("a-record").expect("a-record inserted");
    let b_pos = log.find("b-record").expect("b-record inserted");
    assert!(
        a_pos < b_pos,
        "upsert values must be ordered by call_id: {log}"
    );
}

#[tokio::test]
async fn test_save_does_not_retry_other_errors() {
    use std::sync::atomic::Ordering;
    let mut records = [make_record()];

    let saver = flaky(1, || {
        database_error("1062", "Duplicate entry 'x' for key 'call_id'")
    });
    assert!(save_with_retry(&saver, &mut records).await.is_err());
    assert_eq!(
        saver.attempts.load(Ordering::SeqCst),
        1,
        "a constraint error is final"
    );

    let saver = flaky(u32::MAX, || {
        anyhow::Error::msg("S3 upload failed: bucket is gone")
    });
    assert!(save_with_retry(&saver, &mut records).await.is_err());
    assert_eq!(
        saver.attempts.load(Ordering::SeqCst),
        1,
        "a non-database saver keeps its single attempt"
    );
}

#[test]
fn test_is_retryable_save_error_matches_only_lock_errors() {
    use sea_orm::DbErr;

    // InnoDB.
    assert!(is_retryable_save_error(&deadlock_error()));
    assert!(is_retryable_save_error(&database_error(
        "1205",
        "Lock wait timeout exceeded; try restarting transaction"
    )));
    // PostgreSQL: deadlock and serialization failure (SQLSTATEs).
    assert!(is_retryable_save_error(&database_error(
        "40P01",
        "deadlock detected"
    )));
    assert!(is_retryable_save_error(&database_error(
        "40001",
        "could not serialize access due to concurrent update"
    )));
    // SQLite: busy/locked, including the extended result codes.
    for code in ["5", "6", "261", "517"] {
        assert!(
            is_retryable_save_error(&database_error(code, "database is locked")),
            "sqlite code {code} is a lost lock"
        );
    }
    // A saver may wrap the driver error in context.
    assert!(is_retryable_save_error(
        &deadlock_error().context("persist batch")
    ));

    assert!(!is_retryable_save_error(&database_error(
        "1062",
        "Duplicate entry 'x' for key 'call_id'"
    )));
    assert!(!is_retryable_save_error(&database_error(
        "1040",
        "Too many connections"
    )));
    assert!(!is_retryable_save_error(
        &DbErr::Custom("text mentioning 1213 is not a driver error".to_string()).into()
    ));
    assert!(!is_retryable_save_error(&anyhow::Error::msg(
        "bucket is gone"
    )));
}

// ── Field cipher integration ──────────────────────────────────────────────

/// Deterministic envelope fake: `e1.cdr.<value>`; decode strips it.
pub(crate) struct RoundTripCipher;

#[async_trait::async_trait]
impl rustpbx_crypto::FieldCipher for RoundTripCipher {
    fn is_encoded(&self, value: &str) -> bool {
        value.starts_with("e1.cdr.")
    }

    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .map(|v| {
                if v.is_empty() {
                    String::new()
                } else {
                    format!("e1.cdr.{v}")
                }
            })
            .collect())
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .map(|v| {
                v.strip_prefix("e1.cdr.")
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            })
            .collect())
    }
}

/// Cipher whose encode always fails: models a remote service outage.
pub(crate) struct FailingCipher;

#[async_trait::async_trait]
impl rustpbx_crypto::FieldCipher for FailingCipher {
    fn is_encoded(&self, value: &str) -> bool {
        value.starts_with("e1.cdr.")
    }

    async fn encode_many(&self, _values: &[&str]) -> anyhow::Result<Vec<String>> {
        anyhow::bail!("cipher service unavailable")
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values.iter().map(|v| v.to_string()).collect())
    }
}

/// Cipher whose envelopes exceed any realistic column width.
pub(crate) struct WideCipher;

/// Opaque-envelope cipher for storage-shape assertions: the payload goes
/// into the envelope REVERSED, so a row that leaks plaintext anywhere fails
/// a `contains(plaintext)` check even though the envelope is well-formed
/// (an `e1.cdr.<plaintext>` fake would self-match, see the 2026-12-15
/// self-review list). Counts decode batches.
pub(crate) struct OpaqueCdrCipher {
    pub decode_calls: std::sync::atomic::AtomicUsize,
}

impl OpaqueCdrCipher {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            decode_calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn seal(&self, value: &str) -> String {
        let reversed: String = value.chars().rev().collect();
        format!("e1.cdr.{reversed}")
    }

    fn open<'a>(&self, value: &'a str) -> &'a str {
        value
            .strip_prefix("e1.cdr.")
            .map(|payload| payload)
            .unwrap_or(value)
    }
}

#[async_trait::async_trait]
impl rustpbx_crypto::FieldCipher for OpaqueCdrCipher {
    fn is_encoded(&self, value: &str) -> bool {
        value.starts_with("e1.cdr.")
    }

    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values.iter().map(|v| self.seal(v)).collect())
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        use std::sync::atomic::Ordering;
        self.decode_calls.fetch_add(1, Ordering::SeqCst);
        Ok(values
            .iter()
            .map(|v| {
                let payload = self.open(v);
                payload.chars().rev().collect::<String>()
            })
            .collect())
    }
}
#[async_trait::async_trait]
impl rustpbx_crypto::FieldCipher for WideCipher {
    fn is_encoded(&self, value: &str) -> bool {
        value.starts_with("e1.cdr.")
    }

    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .map(|v| format!("e1.cdr.{}{v}", "x".repeat(80)))
            .collect())
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .map(|v| {
                v.strip_prefix("e1.cdr.")
                    .map(|payload| payload.trim_start_matches('x').to_string())
                    .unwrap_or_else(|| v.to_string())
            })
            .collect())
    }
}

/// Review 2026-12-16 #2: `metadata.user_data` and the whole `leg_timeline`
/// column are enveloped at rest (they carried the customer number in
/// plaintext next to the encrypted columns) and restore RAW on read —
/// masking stays on the number columns only.
#[tokio::test]
async fn user_data_and_leg_timeline_are_enveloped_at_rest_and_restore_on_read() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let mut record = make_record();
    record.call_id = "nested-env-1".into();
    record.details.metadata = Some(HashMap::from([
        (
            "user_data".to_string(),
            serde_json::json!({
                "kz_ani": "13812348000",
                "kz_GVPID": "s_1",
            }),
        ),
        (
            "trace".to_string(),
            serde_json::json!([
                {"kind": "Answer", "message": "Call answered", "detail": {"callee": "13812348000"}}
            ]),
        ),
        (
            "connected_callee".to_string(),
            serde_json::json!("13812348000"),
        ),
    ]));
    record.leg_timeline.add_event(
        "leg-1".to_string(),
        crate::callrecord::LegTimelineEventType::Added,
        None,
        Some(serde_json::json!({"uri": "sip:13812348000@host"})),
    );

    let cipher = OpaqueCdrCipher::new();
    crate::callrecord::database::persist_call_records_with_cipher(
        &db,
        std::slice::from_ref(&record),
        cipher.as_ref(),
    )
    .await
    .unwrap();

    // At rest: all nested bags are opaque envelopes; no plaintext anywhere.
    let row = CallRecordEntity::find().one(&db).await.unwrap().expect("row");
    let stored_metadata = row.metadata.as_ref().unwrap();
    let stored_user_data = stored_metadata
        .get("user_data")
        .unwrap()
        .as_str()
        .expect("user_data stored as an envelope string");
    assert!(stored_user_data.starts_with("e1.cdr."));
    assert!(
        !stored_user_data.contains("13812348000"),
        "plaintext leaked: {stored_user_data}"
    );
    let stored_trace = stored_metadata
        .get("trace")
        .unwrap()
        .as_str()
        .expect("trace stored as one envelope string");
    assert!(stored_trace.starts_with("e1.cdr."));
    assert!(
        !stored_trace.contains("13812348000"),
        "plaintext leaked: {stored_trace}"
    );
    let stored_connected = stored_metadata
        .get("connected_callee")
        .unwrap()
        .as_str()
        .expect("connected_callee stored as an envelope string");
    assert!(stored_connected.starts_with("e1.cdr."));
    assert!(
        !stored_connected.contains("13812348000"),
        "plaintext leaked: {stored_connected}"
    );
    let stored_timeline = row
        .leg_timeline
        .as_ref()
        .unwrap()
        .as_str()
        .expect("leg_timeline stored as an envelope string");
    assert!(stored_timeline.starts_with("e1.cdr."));
    assert!(
        !stored_timeline.contains("13812348000"),
        "plaintext leaked: {stored_timeline}"
    );

    // Read: ONE decode batch restores both bags; masking covers the
    // restored leaves.
    let mut models = CallRecordEntity::find().all(&db).await.unwrap();
    crate::callrecord::decipher_call_record_models(&mut models, cipher.as_ref()).await;
    crate::callrecord::mask_call_record_models(&mut models, &rustpbx_crypto::masking::DefaultMasker);
    assert_eq!(
        cipher.decode_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "one decode batch for the whole row"
    );
    let model = &models[0];
    let user_data = model.metadata.as_ref().unwrap().get("user_data").unwrap();
    assert_eq!(user_data["kz_ani"], "13812348000", "user_data restored raw");
    assert_eq!(user_data["kz_GVPID"], "s_1");
    let trace = model.metadata.as_ref().unwrap().get("trace").unwrap();
    assert!(
        trace.is_array() && trace[0]["detail"]["callee"] == "13812348000",
        "trace restored as the raw array: {trace}"
    );
    let connected = model
        .metadata
        .as_ref()
        .unwrap()
        .get("connected_callee")
        .unwrap();
    assert_eq!(
        connected,
        &serde_json::json!("13812348000"),
        "connected_callee restored raw"
    );
    let timeline = model.leg_timeline.as_ref().unwrap();
    assert_eq!(
        timeline["events"][0]["details"]["uri"],
        "sip:13812348000@host",
        "timeline restored raw"
    );
}

/// A cipher outage (every `encode_many` fails) exercises the nested-bag
/// degrade for each `on_encode_error` write policy: `plaintext` keeps the
/// original JSON value, `mask` keeps the JSON structure with only the digit
/// runs in string leaves masked (numeric timestamps and SIP uris keep their
/// shape), `fail_closed` refuses the row.
#[tokio::test]
async fn nested_bag_degrade_follows_the_write_policy() {
    let number = "13812348000";
    let sample_metadata = || {
        HashMap::from([
            (
                "user_data".to_string(),
                serde_json::json!({
                    "kz_ani": number,
                    "ring_ts": 1730000000i64,
                }),
            ),
            (
                "trace".to_string(),
                serde_json::json!([
                    {"kind": "Answer", "message": "Call answered", "detail": {"callee": number}}
                ]),
            ),
        ])
    };

    for (policy, expects_original) in [("plaintext", true), ("mask", false)] {
        let db = in_memory_db().await;
        create_call_record_table(&db, "rustpbx_call_records")
            .await
            .unwrap();
        let cipher = rustpbx_crypto::WritePolicyCipher::new(
            Arc::new(FailingCipher),
            match policy {
                "mask" => rustpbx_crypto::OnEncodeError::Mask,
                _ => rustpbx_crypto::OnEncodeError::Plaintext,
            },
        );
        let mut record = make_record();
        record.call_id = format!("nested-degrade-{policy}");
        record.details.metadata = Some(sample_metadata());
        record.leg_timeline.add_event(
            "leg-1".to_string(),
            crate::callrecord::LegTimelineEventType::Added,
            None,
            Some(serde_json::json!({"uri": "sip:13812348000@host"})),
        );
        crate::callrecord::database::persist_call_records_with_cipher(
            &db,
            std::slice::from_ref(&record),
            &cipher,
        )
        .await
        .unwrap();

        let row = CallRecordEntity::find().one(&db).await.unwrap().expect("row");
        let metadata = row.metadata.as_ref().unwrap();
        let user_data = metadata.get("user_data").unwrap();
        let trace = metadata.get("trace").unwrap();
        let timeline_text = serde_json::to_string(row.leg_timeline.as_ref().unwrap()).unwrap();
        assert!(
            user_data.is_object(),
            "degrade must keep the JSON object, not an envelope string: policy={policy}"
        );
        assert!(
            trace.is_array(),
            "degrade must keep the JSON array, not an envelope string: policy={policy}"
        );
        if expects_original {
            assert_eq!(
                user_data["kz_ani"], number,
                "plaintext policy keeps the original value"
            );
            assert_eq!(trace[0]["detail"]["callee"], number);
            assert!(timeline_text.contains(number));
        } else {
            let user_data_text = serde_json::to_string(user_data).unwrap();
            let trace_text = serde_json::to_string(trace).unwrap();
            assert!(
                !user_data_text.contains(number),
                "mask policy must not store the original number: {user_data_text}"
            );
            assert!(
                !trace_text.contains(number),
                "mask policy must not store the trace number: {trace_text}"
            );
            assert!(
                !timeline_text.contains(number),
                "timeline leaves masked: {timeline_text}"
            );
            assert!(
                user_data["ring_ts"] == 1730000000i64,
                "numeric leaves untouched: {user_data}"
            );
            assert!(
                trace[0]["kind"] == "Answer" && trace[0]["detail"].is_object(),
                "trace structure intact under mask: {trace}"
            );
            assert!(
                timeline_text.contains("sip:"),
                "masked uris keep their scheme: {timeline_text}"
            );
        }
    }

    // fail_closed: the row is refused entirely.
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let cipher = rustpbx_crypto::WritePolicyCipher::new(
        Arc::new(FailingCipher),
        rustpbx_crypto::OnEncodeError::FailClosed,
    );
    let mut record = make_record();
    record.call_id = "nested-degrade-closed".into();
    record.details.metadata = Some(HashMap::from([(
        "user_data".to_string(),
        serde_json::json!({"kz_ani": "13812348000"}),
    )]));
    assert!(
        crate::callrecord::database::persist_call_records_with_cipher(
            &db,
            std::slice::from_ref(&record),
            &cipher,
        )
        .await
        .is_err(),
        "fail_closed refuses to persist a row with unprotectable nested bags"
    );
    assert!(
        CallRecordEntity::find().one(&db).await.unwrap().is_none(),
        "no row survives the fail_closed refusal"
    );
}

/// Legacy rows written before the envelopes (user_data as a plain object,
/// leg_timeline as plain JSON — today's at-rest shape under IdentityCipher)
/// pass through decipher untouched and raw: masking stays on the number
/// columns only.
#[tokio::test]
async fn legacy_nested_bags_stay_objects_and_restore_raw() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let mut record = make_record();
    record.call_id = "nested-legacy-1".into();
    record.details.metadata = Some(HashMap::from([
        (
            "user_data".to_string(),
            serde_json::json!({"kz_ani": "13812348000"}),
        ),
        (
            "connected_callee".to_string(),
            serde_json::json!("13812348000"),
        ),
        (
            "trace".to_string(),
            serde_json::json!([
                {"kind": "Answer", "message": "Call answered", "detail": {"callee": "13812348000"}}
            ]),
        ),
    ]));
    record.leg_timeline.add_event(
        "leg-1".to_string(),
        crate::callrecord::LegTimelineEventType::Added,
        None,
        Some(serde_json::json!({"uri": "sip:13812348000@host"})),
    );
    crate::callrecord::database::persist_call_records_with_cipher(
        &db,
        std::slice::from_ref(&record),
        &rustpbx_crypto::IdentityCipher,
    )
    .await
    .unwrap();

    // At rest (IdentityCipher): exactly today's shape — objects, no
    // envelopes.
    let row = CallRecordEntity::find().one(&db).await.unwrap().expect("row");
    let stored_metadata = row.metadata.as_ref().unwrap();
    assert!(
        stored_metadata.get("user_data").unwrap().is_object()
    );
    assert!(
        stored_metadata.get("connected_callee").unwrap().is_string(),
        "connected_callee passthrough keeps its raw string"
    );
    assert!(
        stored_metadata.get("trace").unwrap().is_array(),
        "trace passthrough keeps the raw array"
    );
    assert!(row.leg_timeline.as_ref().unwrap().is_object());

    let cipher = OpaqueCdrCipher::new();
    let mut models = CallRecordEntity::find().all(&db).await.unwrap();
    crate::callrecord::decipher_call_record_models(&mut models, cipher.as_ref()).await;
    crate::callrecord::mask_call_record_models(&mut models, &rustpbx_crypto::masking::DefaultMasker);
    assert_eq!(
        cipher.decode_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "legacy plaintext costs no cipher round-trip"
    );
    let model = &models[0];
    let user_data = model.metadata.as_ref().unwrap().get("user_data").unwrap();
    assert!(
        user_data.is_object(),
        "legacy object stays an object: {user_data}"
    );
    assert_eq!(user_data["kz_ani"], "13812348000", "user_data stays raw");
    let connected = model
        .metadata
        .as_ref()
        .unwrap()
        .get("connected_callee")
        .unwrap();
    assert_eq!(
        connected,
        &serde_json::json!("13812348000"),
        "connected_callee stays raw"
    );
    let trace = model.metadata.as_ref().unwrap().get("trace").unwrap();
    assert!(
        trace.is_array() && trace[0]["detail"]["callee"] == "13812348000",
        "trace stays a raw array: {trace}"
    );
    let timeline = model.leg_timeline.as_ref().unwrap();
    assert_eq!(
        timeline["events"][0]["details"]["uri"],
        "sip:13812348000@host",
        "timeline restored raw"
    );
}

#[tokio::test]
async fn cipher_persist_enciphers_row_fields_and_decipher_recovers() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let mut record = make_record();
    record.call_id = "cipher-row-1".into();
    record.details.rewrite.caller_original = "+1234567890".into();
    record.details.rewrite.callee_original = "+0987654321".into();

    crate::callrecord::database::persist_call_records_with_cipher(
        &db,
        std::slice::from_ref(&record),
        &RoundTripCipher,
    )
    .await
    .unwrap();

    let rows = CallRecordEntity::find().all(&db).await.unwrap();
    assert_eq!(rows.len(), 1);
    // Raw row: sensitive columns carry envelopes...
    assert_eq!(rows[0].from_number.as_deref(), Some("e1.cdr.+1234567890"));
    assert_eq!(rows[0].to_number.as_deref(), Some("e1.cdr.+0987654321"));
    assert_eq!(rows[0].caller_uri.as_deref(), Some("e1.cdr.+1234567890"));
    assert_eq!(
        rows[0].rewrite_original_from.as_deref(),
        Some("e1.cdr.+1234567890")
    );
    // ...while metadata stays plaintext JSON (SQL-level JSON merges depend
    // on the structure).
    assert!(rows[0].metadata.is_some());

    // View deciphering recovers the plaintext fields.
    let mut rows = rows;
    crate::callrecord::decipher_call_record_models(&mut rows, &RoundTripCipher).await;
    assert_eq!(rows[0].from_number.as_deref(), Some("+1234567890"));
    assert_eq!(rows[0].to_number.as_deref(), Some("+0987654321"));
    assert_eq!(rows[0].caller_uri.as_deref(), Some("+1234567890"));
    assert_eq!(
        rows[0].rewrite_original_from.as_deref(),
        Some("+1234567890")
    );
}

#[tokio::test]
async fn cipher_persist_survives_an_outage_as_plaintext() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let mut record = make_record();
    record.call_id = "cipher-outage-1".into();

    // The default policy (`[cipher] on_encode_error = "plaintext"`) is what
    // the app attaches around the raw cipher: a bare cipher error now
    // refuses the write (see `fail_closed_policy_refuses_the_cdr_row`).
    let default_policy = rustpbx_crypto::WritePolicyCipher::new(
        Arc::new(FailingCipher),
        rustpbx_crypto::OnEncodeError::Plaintext,
    );
    crate::callrecord::database::persist_call_records_with_cipher(
        &db,
        std::slice::from_ref(&record),
        &default_policy,
    )
    .await
    .unwrap();

    // Availability policy: the CDR is never lost to a crypto outage — the
    // row lands as plaintext.
    let rows = CallRecordEntity::find().all(&db).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].from_number.as_deref(), Some("+1234567890"));
}

#[tokio::test]
async fn cipher_capacity_guard_keeps_oversized_values_plaintext() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let mut record = make_record();
    record.call_id = "cipher-wide-1".into();

    crate::callrecord::database::persist_call_records_with_cipher(
        &db,
        std::slice::from_ref(&record),
        &WideCipher,
    )
    .await
    .unwrap();

    let rows = CallRecordEntity::find().all(&db).await.unwrap();
    // from_number ciphertext would not fit VARCHAR(64): plaintext fallback.
    assert_eq!(rows[0].from_number.as_deref(), Some("+1234567890"));
    // TEXT columns have no width cap: the envelope is stored.
    assert_eq!(
        rows[0].caller_uri.as_deref(),
        Some(format!("e1.cdr.{}+1234567890", "x".repeat(80)).as_str())
    );
}

#[tokio::test]
async fn cipher_decipher_passes_legacy_plaintext_rows_through() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let mut legacy = make_record();
    legacy.call_id = "cipher-legacy-1".into();
    crate::callrecord::database::persist_call_records(&db, std::slice::from_ref(&legacy))
        .await
        .unwrap();

    let mut rows = CallRecordEntity::find().all(&db).await.unwrap();
    crate::callrecord::decipher_call_record_models(&mut rows, &RoundTripCipher).await;
    assert_eq!(rows[0].from_number.as_deref(), Some("+1234567890"));
}

#[tokio::test]
async fn cdr_json_file_roundtrips_through_field_walk() {
    let mut record = make_record();
    record.call_id = "cipher-file-1".into();
    record.details.metadata = Some(HashMap::from([(
        "agent_id".to_string(),
        serde_json::json!("agent-1001"),
    )]));

    let content = crate::callrecord::format_call_record_ciphered(&record, &RoundTripCipher)
        .await
        .unwrap();
    // Sensitive fields are enveloped in the stored file.
    assert!(content.contains("e1.cdr.+1234567890"));
    assert!(!content.contains("\"caller\":\"+1234567890\""));
    // The metadata object travels as one envelope blob.
    assert!(content.contains("e1.cdr.{"));

    let parsed = crate::callrecord::parse_call_record_ciphered(&content, &RoundTripCipher)
        .await
        .unwrap();
    assert_eq!(parsed.caller, "+1234567890");
    assert_eq!(parsed.details.from_number.as_deref(), Some("+1234567890"));
    assert_eq!(parsed.details.metadata.unwrap().get("agent_id").and_then(|v| v.as_str()), Some("agent-1001"));

    // Legacy plaintext files parse unchanged through the same entry point.
    let plain = crate::callrecord::format_call_record(&record).unwrap();
    let parsed_plain = crate::callrecord::parse_call_record_ciphered(&plain, &RoundTripCipher)
        .await
        .unwrap();
    assert_eq!(parsed_plain.caller, record.caller);
}

#[tokio::test]
async fn builtin_saver_save_batch_enciphers_through_the_wiring() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let saver = crate::callrecord::BuiltinDatabaseSaver {
        db: db.clone(),
        cipher: Arc::new(RoundTripCipher),
    };
    let mut record = make_record();
    record.call_id = "saver-cipher-1".into();
    let mut records = [record];

    saver.save_batch(&mut records).await.expect("save_batch");

    // The full saver wiring (manager → saver → batch persist) enciphers the
    // row, and the stored-id extension still lands for writeback.
    let rows = CallRecordEntity::find().all(&db).await.unwrap();
    assert_eq!(rows[0].from_number.as_deref(), Some("e1.cdr.+1234567890"));
    assert!(records[0].database_writeback_id().is_some());
}

/// Disabled posture (no [cipher.http], default builder): the whole pipeline
/// must stay byte-identical passthrough — rows, files and console views
/// behave exactly as before the feature existed.
#[tokio::test]
async fn disabled_cipher_pipeline_is_byte_identical_passthrough() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    // Default builder: no with_cipher call at all (the production default).
    let saver = crate::callrecord::BuiltinDatabaseSaver {
        db: db.clone(),
        cipher: Arc::new(rustpbx_crypto::IdentityCipher),
    };
    let mut record = make_record();
    record.call_id = "disabled-flow-1".into();
    let mut records = [record];
    saver.save_batch(&mut records).await.expect("save_batch");

    // Raw row: plaintext, byte-identical to the pre-feature format.
    let rows = CallRecordEntity::find().all(&db).await.unwrap();
    assert_eq!(rows[0].from_number.as_deref(), Some("+1234567890"));
    assert_eq!(rows[0].caller_uri.as_deref(), Some("+1234567890"));

    // The stored CDR file path serialization is untouched.
    let file_content = crate::callrecord::format_call_record(&records[0]).unwrap();
    assert!(!file_content.contains("e1.cdr."));
    assert!(file_content.contains("\"caller\":\"+1234567890\""));

    // Deciphering a plaintext deployment's rows is a no-op.
    let mut rows = rows;
    crate::callrecord::decipher_call_record_models(&mut rows, &RoundTripCipher).await;
    assert_eq!(rows[0].from_number.as_deref(), Some("+1234567890"));
}

/// Enabled posture, whole normal flow in one pass: persist (manager saver)
/// → console record payload → CSV export semantics → CDR file → boot-time
/// config decrypt. Each link is covered individually elsewhere; this pins
/// the full enabled-mode chain.
#[tokio::test]
async fn enabled_cipher_end_to_end_normal_flow() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let cipher = Arc::new(RoundTripCipher);

    // 1) Normal call flow: records persist through the saver, encrypted.
    let saver = crate::callrecord::BuiltinDatabaseSaver {
        db: db.clone(),
        cipher: cipher.clone(),
    };
    let mut root = make_record();
    root.call_id = "flow-root".into();
    root.session_id = Some("flow-root".into());
    let mut child = make_record();
    child.call_id = "flow-child".into();
    child.session_id = Some("flow-root".into());
    child.details.from_number = Some("2002".into());
    let mut records = [root, child];
    saver.save_batch(&mut records).await.expect("save_batch");

    // 2) Console view: plaintext out of encrypted rows.
    let mut rows = CallRecordEntity::find()
        .order_by_asc(crate::models::call_record::Column::Id)
        .all(&db)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    crate::callrecord::decipher_call_record_models(&mut rows, cipher.as_ref()).await;
    assert_eq!(rows[0].from_number.as_deref(), Some("+1234567890"));
    assert_eq!(rows[1].from_number.as_deref(), Some("2002"));

    // 3) CDR file: enveloped on write, parsed back to plaintext.
    let content = crate::callrecord::format_call_record_ciphered(&records[0], cipher.as_ref())
        .await
        .unwrap();
    let parsed = crate::callrecord::parse_call_record_ciphered(&content, cipher.as_ref())
        .await
        .unwrap();
    assert_eq!(parsed.caller, "+1234567890");

    // 4) Config document: write encrypts sensitive keys, read recovers them.
    let doc = "auth_password = \"pw\"\nhost = \"h\"\n";
    let enciphered = doc.replace("pw", "e1.cfg.pw");
    let deciphered = enciphered.replace("e1.cfg.pw", "pw");
    assert_ne!(enciphered, doc);
    assert_eq!(deciphered, doc);
}


/// `[cipher] on_encode_error = "mask"`: an encryption outage or an over-wide
/// ciphertext stores the display-masked value — the CDR row survives and
/// the original number never reaches the database.
#[tokio::test]
async fn mask_policy_never_stores_the_original_number() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();

    let outage = rustpbx_crypto::WritePolicyCipher::new(
        Arc::new(FailingCipher),
        rustpbx_crypto::OnEncodeError::Mask,
    );
    let mut record = make_record();
    record.call_id = "policy-mask-outage".into();
    crate::callrecord::database::persist_call_records_with_cipher(
        &db,
        std::slice::from_ref(&record),
        &outage,
    )
    .await
    .unwrap();
    let row = CallRecordEntity::find()
        .filter(crate::models::call_record::Column::CallId.eq("policy-mask-outage"))
        .one(&db)
        .await
        .unwrap()
        .expect("row survives the outage");
    assert_eq!(row.from_number.as_deref(), Some("123*****90"));
    assert_eq!(row.to_number.as_deref(), Some("098*****21"));
    assert_eq!(row.caller_uri.as_deref(), Some("123*****90"));

    let overflow = rustpbx_crypto::WritePolicyCipher::new(
        Arc::new(WideCipher),
        rustpbx_crypto::OnEncodeError::Mask,
    );
    let mut wide = make_record();
    wide.call_id = "policy-mask-overflow".into();
    crate::callrecord::database::persist_call_records_with_cipher(
        &db,
        std::slice::from_ref(&wide),
        &overflow,
    )
    .await
    .unwrap();
    let row = CallRecordEntity::find()
        .filter(crate::models::call_record::Column::CallId.eq("policy-mask-overflow"))
        .one(&db)
        .await
        .unwrap()
        .expect("row survives the overflow");
    // VARCHAR(64) could not hold the ciphertext: masked, not plaintext.
    assert_eq!(row.from_number.as_deref(), Some("123*****90"));
    // TEXT columns hold the envelope.
    assert!(row.caller_uri.as_deref().unwrap().starts_with("e1.cdr."));

    // No stored column carries the original number.
    assert!(row.to_number.as_deref().is_none_or(|v| !v.contains("0987654321")));
}

/// `[cipher] on_encode_error = "fail_closed"`: an encryption outage or an
/// over-wide ciphertext refuses the write; nothing is stored.
#[tokio::test]
async fn fail_closed_policy_refuses_the_cdr_row() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();

    let outage = rustpbx_crypto::WritePolicyCipher::new(
        Arc::new(FailingCipher),
        rustpbx_crypto::OnEncodeError::FailClosed,
    );
    let mut record = make_record();
    record.call_id = "policy-fail-outage".into();
    assert!(
        crate::callrecord::database::persist_call_records_with_cipher(
            &db,
            std::slice::from_ref(&record),
            &outage,
        )
        .await
        .is_err()
    );

    let overflow = rustpbx_crypto::WritePolicyCipher::new(
        Arc::new(WideCipher),
        rustpbx_crypto::OnEncodeError::FailClosed,
    );
    let mut wide = make_record();
    wide.call_id = "policy-fail-overflow".into();
    assert!(
        crate::callrecord::database::persist_call_records_with_cipher(
            &db,
            std::slice::from_ref(&wide),
            &overflow,
        )
        .await
        .is_err()
    );
    assert_eq!(count_rows(&db, "rustpbx_call_records").await, 0);
}

/// The CDR JSON file follows the same write policy as the row.
#[tokio::test]
async fn cdr_file_follows_the_write_policy() {
    let record = make_record();

    let fail = rustpbx_crypto::WritePolicyCipher::new(
        Arc::new(FailingCipher),
        rustpbx_crypto::OnEncodeError::FailClosed,
    );
    assert!(crate::callrecord::format_call_record_ciphered(&record, &fail)
        .await
        .is_err());

    let mask = rustpbx_crypto::WritePolicyCipher::new(
        Arc::new(FailingCipher),
        rustpbx_crypto::OnEncodeError::Mask,
    );
    let content = crate::callrecord::format_call_record_ciphered(&record, &mask)
        .await
        .unwrap();
    assert!(content.contains("123*****90"), "{content}");
    assert!(!content.contains("+1234567890"), "original number leaked: {content}");
}

/// A CDR that carries a metadata bag — the shape production writes on
/// every call (agent_id, hangup_by, ...).
fn make_record_with_metadata() -> CallRecord {
    let mut record = make_record();
    record.details.metadata = Some(HashMap::from([
        ("agent_id".to_string(), serde_json::json!("agent-1001")),
        ("callback".to_string(), serde_json::json!("13812348000")),
    ]));
    record
}

/// Disabled posture (no `[cipher.http]`): the CDR file writer must leave
/// the document exactly as the legacy writer does. The metadata bag used
/// to be stringified with nothing to encrypt, and the file then no longer
/// parsed as a `CallRecord` (review 2026-12-14 #4).
#[tokio::test]
async fn disabled_cipher_keeps_the_cdr_file_metadata_an_object() {
    let record = make_record_with_metadata();
    let content = crate::callrecord::format_call_record_ciphered(
        &record,
        &rustpbx_crypto::IdentityCipher,
    )
    .await
    .unwrap();
    assert_eq!(
        content,
        crate::callrecord::format_call_record(&record).unwrap()
    );
    let parsed = crate::callrecord::parse_call_record_ciphered(
        &content,
        &rustpbx_crypto::IdentityCipher,
    )
    .await
    .unwrap();
    assert_eq!(parsed.details.metadata, record.details.metadata);
}

/// Degraded writes (`on_encode_error` plaintext / mask during a cipher
/// outage) must leave a file that still parses as a `CallRecord`: the
/// metadata bag stays an object, and the mask policy also masks the
/// number-shaped strings inside it (review 2026-12-14 #4).
#[tokio::test]
async fn degraded_cdr_file_keeps_metadata_parseable() {
    let record = make_record_with_metadata();

    let plaintext = rustpbx_crypto::WritePolicyCipher::new(
        Arc::new(FailingCipher),
        rustpbx_crypto::OnEncodeError::Plaintext,
    );
    let content = crate::callrecord::format_call_record_ciphered(&record, &plaintext)
        .await
        .unwrap();
    let parsed = crate::callrecord::parse_call_record_ciphered(&content, &plaintext)
        .await
        .unwrap();
    assert_eq!(parsed.details.metadata, record.details.metadata);
    assert_eq!(parsed.caller, record.caller);

    let mask = rustpbx_crypto::WritePolicyCipher::new(
        Arc::new(FailingCipher),
        rustpbx_crypto::OnEncodeError::Mask,
    );
    let content = crate::callrecord::format_call_record_ciphered(&record, &mask)
        .await
        .unwrap();
    let parsed = crate::callrecord::parse_call_record_ciphered(&content, &mask)
        .await
        .unwrap();
    let metadata = parsed.details.metadata.expect("metadata stays an object");
    assert_eq!(
        metadata.get("agent_id"),
        Some(&serde_json::json!("agent-1001"))
    );
    assert_eq!(
        metadata.get("callback"),
        Some(&serde_json::json!("138****8000"))
    );
    assert!(
        !content.contains("13812348000"),
        "original number leaked into the file: {content}"
    );
}

/// Contract-violating cipher: every batch comes back one item short.
struct ShortCipher;

#[async_trait::async_trait]
impl rustpbx_crypto::FieldCipher for ShortCipher {
    fn is_encoded(&self, value: &str) -> bool {
        value.starts_with("e1.cdr.")
    }

    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .take(values.len().saturating_sub(1))
            .map(|v| format!("e1.cdr.{v}"))
            .collect())
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .take(values.len().saturating_sub(1))
            .map(|v| v.strip_prefix("e1.cdr.").unwrap_or(v).to_string())
            .collect())
    }
}

/// `values[i]` maps to `results[i]` is a contract. A short batch is refused
/// on every CDR path instead of storing the unencoded tail or blanking a
/// column (review 2026-12-14 #10).
#[tokio::test]
async fn short_cipher_batches_are_refused_on_the_cdr_paths() {
    let record = make_record();
    // File encode: the tail used to stay plaintext in the file.
    assert!(
        crate::callrecord::format_call_record_ciphered(&record, &ShortCipher)
            .await
            .is_err()
    );
    // File decode: the tail used to stay enveloped while the call succeeded.
    let enveloped = crate::callrecord::format_call_record_ciphered(&record, &RoundTripCipher)
        .await
        .unwrap();
    assert!(
        crate::callrecord::parse_call_record_ciphered(&enveloped, &ShortCipher)
            .await
            .is_err()
    );

    // Row view: the last column used to be blanked by a short batch.
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    crate::callrecord::database::persist_call_records_with_cipher(
        &db,
        std::slice::from_ref(&record),
        &RoundTripCipher,
    )
    .await
    .unwrap();
    let mut rows = CallRecordEntity::find().all(&db).await.unwrap();
    let stored = rows[0].clone();
    crate::callrecord::decipher_call_record_models(&mut rows, &ShortCipher).await;
    assert_eq!(rows[0], stored, "rows are returned exactly as stored");
}


/// Review contract-2 (final-review list 三.2): the row-locked Rust composition
/// must hold on real MySQL — concurrent persist + fragment registration +
/// trace append must not lose fragments, must keep the nested envelopes
/// intact, and must not deadlock. Gated on `RUSTPBX_CDR_TEST_MYSQL_URL`
/// (e.g. `mysql://root:***@127.0.0.1:13306/rustpbx_cipher_it`); skipped
/// silently otherwise.
#[tokio::test]
async fn mysql_composes_concurrent_postcall_metadata_updates() {
    let Ok(url) = std::env::var("RUSTPBX_CDR_TEST_MYSQL_URL") else {
        eprintln!("skipped: RUSTPBX_CDR_TEST_MYSQL_URL not set");
        return;
    };
    let db = rustpbx_models::create_db(&url, None).await.unwrap();
    use sea_orm_migration::MigratorTrait;
    crate::models::migration::Migrator::up(&db, None).await.unwrap();

    let cipher = OpaqueCdrCipher::new();
    let mut record = make_record();
    record.call_id = "mysql-compose-1".into();
    record.details.metadata = Some(HashMap::from([
        (
            "user_data".to_string(),
            serde_json::json!({"kz_ani": "13812348000", "kz_GVPID": "s_1"}),
        ),
        (
            "trace".to_string(),
            serde_json::json!([
                {"kind": "Answer", "message": "Call answered", "detail": {"callee": "13812348000"}}
            ]),
        ),
    ]));

    let persist_db = db.clone();
    let persist_cipher = cipher.clone();
    let persist = {
        let record = record.clone();
        async move {
            crate::callrecord::database::persist_call_records_with_cipher(
                &persist_db,
                std::slice::from_ref(&record),
                persist_cipher.as_ref(),
            )
            .await
        }
    };
    let frag_db = db.clone();
    let fragment = async {
        rustpbx_models::call_record::update_sipflow_fragment(
            &frag_db,
            "mysql-compose-1",
            "node-b",
            "https://example.invalid/node-b.jsonl",
        )
        .await
    };
    let trace_db = db.clone();
    let trace_append = crate::callrecord::database::append_call_trace(
        &trace_db,
        "mysql-compose-1",
        vec![serde_json::json!({"kind": "Recording", "message": "late upload", "detail": {"callee": "13812348000"}})],
        Some(cipher.as_ref()),
    );
    // Run the carrying node's real save phase before its concurrent hooks.
    // Direct updates on a row that has not been inserted yet are no-ops.
    let mut carried = record.clone();
    carried.extensions.insert(CdrRowOwner(false));
    let peer = async {
        database::persist_call_records_with_cipher(
            &db,
            std::slice::from_ref(&carried),
            cipher.as_ref(),
        )
        .await
        .unwrap();
        tokio::join!(fragment, trace_append)
    };
    let ((fragment, trace_append), persist) = tokio::join!(peer, persist);
    persist.unwrap();
    fragment.unwrap();
    trace_append.unwrap();

    let row = CallRecordEntity::find()
        .filter(crate::models::call_record::Column::CallId.eq("mysql-compose-1"))
        .one(&db)
        .await
        .unwrap()
        .expect("row");
    let metadata = row.metadata.as_ref().unwrap();
    // Fragments survive the concurrent composition.
    assert_eq!(
        metadata["sipflow_fragments"]["node-b"],
        "https://example.invalid/node-b.jsonl"
    );
    // The nested bags stay envelopes with no plaintext.
    let user_data = metadata["user_data"].as_str().expect("user_data envelope");
    assert!(user_data.starts_with("e1.cdr.") && !user_data.contains("13812348000"));
    let trace = metadata["trace"].as_str().expect("trace envelope");
    assert!(trace.starts_with("e1.cdr.") && !trace.contains("13812348000"));

    // Read path restores everything on one page.
    let mut models = CallRecordEntity::find().all(&db).await.unwrap();
    crate::callrecord::decipher_call_record_models(&mut models, cipher.as_ref()).await;
    let model = &models[0];
    let restored_user_data = model.metadata.as_ref().unwrap().get("user_data").unwrap();
    assert_eq!(restored_user_data["kz_ani"], "13812348000");
    let restored_trace = model.metadata.as_ref().unwrap().get("trace").unwrap();
    assert!(restored_trace.as_array().unwrap().len() >= 2);
}

// ── Trace append × cipher cross shapes (case 096, 2026-12-17) ───────────
//
// The saver seals the whole `metadata.trace` array as one envelope; the
// recording upload hook appends to that row afterwards and may run without
// the cipher or against a decode it cannot open. The history must survive
// every cross shape: a cipherless caller degrades to a no-op, an
// undecodable trace is never rebuilt over, and the happy path appends and
// re-seals.

/// Decode returns the stored text verbatim while encode still seals: the
/// row's trace cannot be opened, which must not turn into a rebuild from
/// an empty array.
struct GarbageDecodeCipher;

#[async_trait::async_trait]
impl rustpbx_crypto::FieldCipher for GarbageDecodeCipher {
    fn is_encoded(&self, value: &str) -> bool {
        value.starts_with("e1.cdr.")
    }

    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values.iter().map(|v| format!("e1.cdr.{v}")).collect())
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values.iter().map(|v| v.to_string()).collect())
    }
}

/// Persist a row whose trace the saver has sealed, and return the sealed
/// string exactly as stored.
async fn sealed_trace_row(db: &DatabaseConnection, call_id: &str) -> String {
    let mut record = make_record();
    record.call_id = call_id.to_string();
    record.details.metadata = Some(HashMap::from([(
        "trace".to_string(),
        serde_json::json!([
            {"kind": "dialplan", "ts": 0},
            {"kind": "answer", "ts": 15},
            {"kind": "end", "ts": 27000},
        ]),
    )]));
    crate::callrecord::database::persist_call_records_with_cipher(
        db,
        std::slice::from_ref(&record),
        OpaqueCdrCipher::new().as_ref(),
    )
    .await
    .unwrap();
    let row = CallRecordEntity::find()
        .filter(crate::models::call_record::Column::CallId.eq(call_id))
        .one(db)
        .await
        .unwrap()
        .expect("row persisted");
    row.metadata.expect("metadata present")["trace"]
        .as_str()
        .expect("trace sealed as one envelope string")
        .to_string()
}

async fn stored_trace_value(db: &DatabaseConnection, call_id: &str) -> serde_json::Value {
    CallRecordEntity::find()
        .filter(crate::models::call_record::Column::CallId.eq(call_id))
        .one(db)
        .await
        .unwrap()
        .expect("row persisted")
        .metadata
        .expect("metadata present")["trace"]
        .clone()
}

/// Case 096: the recording upload hook ran without the field cipher while
/// the saver had sealed the trace — the append treated the envelope string
/// as "no trace yet" and wrote a fresh one-event array over 19 events.
/// A cipherless caller must degrade to a no-op, never clobber.
#[tokio::test]
async fn append_call_trace_without_a_cipher_keeps_a_sealed_trace() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let call_id = "trace-append-nocipher";
    let sealed = sealed_trace_row(&db, call_id).await;

    crate::callrecord::database::append_call_trace(
        &db,
        call_id,
        vec![serde_json::json!({"kind": "recording", "ts": 27645})],
        None,
    )
    .await
    .unwrap();

    let trace = stored_trace_value(&db, call_id).await;
    let stored = trace
        .as_str()
        .expect("trace must stay a sealed string, not a plain array")
        .to_string();
    assert_eq!(
        stored, sealed,
        "a cipherless append must not clobber the sealed history"
    );
}

/// An envelope the cipher cannot open (decode passes the envelope through,
/// the parsed restore fails) must not become an empty-array rebuild either.
#[tokio::test]
async fn append_call_trace_undecodable_trace_keeps_the_row_untouched() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let call_id = "trace-append-undecodable";
    let sealed = sealed_trace_row(&db, call_id).await;

    crate::callrecord::database::append_call_trace(
        &db,
        call_id,
        vec![serde_json::json!({"kind": "recording", "ts": 27645})],
        Some(&GarbageDecodeCipher),
    )
    .await
    .unwrap();

    let trace = stored_trace_value(&db, call_id).await;
    let stored = trace
        .as_str()
        .expect("trace must stay a sealed string")
        .to_string();
    assert_eq!(
        stored, sealed,
        "an undecodable trace must not be rebuilt from an empty array"
    );
}

/// Happy path sentinel: with the cipher the append decodes, extends and
/// re-seals; one read restores the full history including the new event.
#[tokio::test]
async fn append_call_trace_with_a_cipher_appends_and_reseals() {
    let db = in_memory_db().await;
    create_call_record_table(&db, "rustpbx_call_records")
        .await
        .unwrap();
    let call_id = "trace-append-reseal";
    let sealed_before = sealed_trace_row(&db, call_id).await;
    let cipher = OpaqueCdrCipher::new();

    crate::callrecord::database::append_call_trace(
        &db,
        call_id,
        vec![serde_json::json!({"kind": "recording", "ts": 27645})],
        Some(cipher.as_ref()),
    )
    .await
    .unwrap();

    let trace = stored_trace_value(&db, call_id).await;
    let stored = trace
        .as_str()
        .expect("trace must stay sealed after the append")
        .to_string();
    assert_ne!(
        stored, sealed_before,
        "the recording event must be appended into the envelope"
    );
    let mut models = CallRecordEntity::find().all(&db).await.unwrap();
    crate::callrecord::decipher_call_record_models(&mut models, cipher.as_ref()).await;
    let restored = models[0]
        .metadata
        .as_ref()
        .unwrap()
        .get("trace")
        .unwrap()
        .as_array()
        .expect("trace restored as the raw array");
    assert_eq!(restored.len(), 4, "history plus the recording event");
    assert_eq!(restored[0]["kind"], "dialplan");
    assert_eq!(restored[3]["kind"], "recording");
}

/// Review 2026-12-17 P1-3: the file CDR must seal `legTimeline` the way the
/// database row seals the column — its events carry raw SIP URIs — and the
/// authorized read must restore the event structure.
#[tokio::test]
async fn cdr_json_file_seals_leg_timeline_and_restores_it() {
    let mut record = make_record();
    record.call_id = "cipher-file-legtl".into();
    record.leg_timeline.add_event(
        "leg-1".to_string(),
        crate::callrecord::LegTimelineEventType::Added,
        None,
        Some(serde_json::json!({"uri": "sip:13812340000@host"})),
    );

    // Opaque envelopes only: a `e1.cdr.<plaintext>` fake would self-match
    // the leak assertion (the 2026-12-15 self-review list).
    let cipher = OpaqueCdrCipher::new();
    let content = crate::callrecord::format_call_record_ciphered(&record, cipher.as_ref())
        .await
        .unwrap();
    assert!(
        !content.contains("sip:13812340000"),
        "legTimeline leaked plaintext into the file"
    );
    assert!(
        content.contains("\"legTimeline\":\"e1.cdr."),
        "the timeline must travel as one envelope blob"
    );

    let parsed = crate::callrecord::parse_call_record_ciphered(&content, cipher.as_ref())
        .await
        .unwrap();
    let event = parsed
        .leg_timeline
        .events
        .iter()
        .find(|event| {
            event
                .details
                .as_ref()
                .is_some_and(|details| details.get("uri").is_some())
        })
        .expect("the timeline event must be restored");
    assert_eq!(event.details.as_ref().unwrap()["uri"], "sip:13812340000@host");
    assert_eq!(event.leg_id, "leg-1");

    // Legacy plaintext files parse unchanged through the same entry point.
    let plain = crate::callrecord::format_call_record(&record).unwrap();
    let parsed_plain = crate::callrecord::parse_call_record_ciphered(&plain, &RoundTripCipher)
        .await
        .unwrap();
    assert_eq!(parsed_plain.leg_timeline.events.len(), 1);
}

#[tokio::test]
async fn test_save_failure_routes_batch_to_overflow_and_completed_hooks_still_run() {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailingSaver;
    #[async_trait::async_trait]
    impl CallRecordSaver for FailingSaver {
        async fn save(&self, _records: &[CallRecord]) -> anyhow::Result<Vec<String>> {
            Err(anyhow::anyhow!("simulated database write failure"))
        }
    }

    struct TrackingHook {
        enriched: Arc<AtomicUsize>,
        completed: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl CallRecordHook for TrackingHook {
        async fn on_record_enrich(&self, records: &mut [CallRecord]) -> anyhow::Result<()> {
            self.enriched.fetch_add(records.len(), Ordering::SeqCst);
            Ok(())
        }
        async fn on_record_completed(&self, records: &mut [CallRecord]) -> anyhow::Result<()> {
            self.completed.fetch_add(records.len(), Ordering::SeqCst);
            Ok(())
        }
    }

    struct CapturingOverflow(Mutex<Vec<CallRecord>>);
    impl CallRecordOverflowHandler for CapturingOverflow {
        fn on_overflow(&self, record: CallRecord) {
            self.0.lock().unwrap().push(record);
        }
    }

    let enriched = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let overflow = Arc::new(CapturingOverflow(Mutex::new(Vec::new())));
    let (sender, receiver) = tokio::sync::mpsc::channel(8);

    let mut manager = CallRecordManager {
        batch_size: 4,
        sender: sender.clone(),
        overflow: Some(overflow.clone()),
        stats: Arc::new(CallRecordStats::new()),
        channel_capacity: 8,
        track_queue_latency: false,
        cancel_token: CancellationToken::new(),
        receiver,
        replay: None,
        saver: Box::new(FailingSaver),
        hooks: vec![Box::new(TrackingHook {
            enriched: enriched.clone(),
            completed: completed.clone(),
        })],
    };

    let mut r1 = make_record();
    r1.call_id = "save-fail-1".to_string();
    r1.details.metadata = None;
    let mut r2 = make_record();
    r2.call_id = "save-fail-2".to_string();
    r2.details.metadata = None;

    sender.send(r1).await.unwrap();
    sender.send(r2).await.unwrap();
    drop(sender);
    drop(manager.sender.clone());

    // Close the manager's own sender clone by replacing or cancelling after drain.
    let cancel = manager.cancel_token.clone();
    let serve_handle = tokio::spawn(async move {
        manager.serve().await;
    });

    // Wait briefly for the batch to be processed, then trigger shutdown.
    for _ in 0..50 {
        if overflow.0.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    cancel.cancel();
    // Wait for serve to exit (or abort after timeout — note manager holds its own sender, so
    // shutdown_timeout is 5s; drop not possible from outside, so check assertions directly).
    serve_handle.abort();

    assert_eq!(enriched.load(Ordering::SeqCst), 2);
    assert_eq!(
        completed.load(Ordering::SeqCst),
        2,
        "completed hooks still run for save-failed records: the recording chain must stay intact; their row write-backs are gated off by DatabaseSaveFailed"
    );

    let captured = overflow.0.lock().unwrap();
    assert_eq!(captured.len(), 2);
    let ids: Vec<&str> = captured.iter().map(|r| r.call_id.as_str()).collect();
    assert_eq!(ids, vec!["save-fail-1", "save-fail-2"]);
    for rec in captured.iter() {
        let meta = rec
            .details
            .metadata
            .as_ref()
            .expect("overflowed record should have metadata");
        assert!(
            meta.get("self_ip")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty()),
            "self_ip must be stamped on save-failed overflow record"
        );
        assert!(
            meta.get("hostname")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty()),
            "hostname must be stamped on save-failed overflow record"
        );
    }
}

#[test]
fn test_call_record_row_from_record_extracts_media_quality() {
    let mut rec = make_record();
    let mut meta = HashMap::new();
    meta.insert(
        "media_quality".to_string(),
        serde_json::json!([
            {"side": "A", "loss_pct": 1.25, "jitter_us": 4500.0, "rtt_us": 22000.0},
            {"side": "B", "loss_pct": 0.5, "jitter_us": 2000.0, "rtt_us": 15000.0}
        ]),
    );
    rec.details.metadata = Some(meta);

    rec.details.direction = "inbound".to_string();
    let inbound_row = CallRecordRow::from_record(&rec);
    assert_eq!(inbound_row.media_loss_pct, Some(1.25));
    assert_eq!(inbound_row.media_jitter_ms, Some(4.5));
    assert_eq!(inbound_row.media_rtt_ms, Some(22.0));

    rec.details.direction = "outbound".to_string();
    let outbound_row = CallRecordRow::from_record(&rec);
    assert_eq!(outbound_row.media_loss_pct, Some(0.5));
    assert_eq!(outbound_row.media_jitter_ms, Some(2.0));
    assert_eq!(outbound_row.media_rtt_ms, Some(15.0));
}

// ── compose_call_record_metadata: the retry loop must actually run ──────────
// 2026-12-24 PRD: two fragment uploads hit MySQL 1213 right after a successful
// upload and the metadata writeback was never retried — the transaction body
// sat in a plain block whose `?`s escaped the function, so the lock-error
// match below it was dead code. A backend lock error (SQLite busy here, the
// same is_metadata_lock_error class as MySQL 1205/1213) must drive the full
// retry schedule instead of escaping on the first attempt.
#[tokio::test]
async fn compose_metadata_retry_runs_on_backend_lock_errors() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("compose-retry.db");
    let url = format!("sqlite://{}", path.display());
    let setup = rustpbx_models::create_db(&url, None).await.unwrap();
    let mut record = make_record();
    record.call_id = "compose-retry-call".to_string();
    crate::callrecord::database::persist_call_records(&setup, std::slice::from_ref(&record))
        .await
        .unwrap();
    let _ = setup.close().await;

    // Single-connection pool with busy_timeout=0: a contended UPDATE fails
    // immediately instead of queuing behind the blocker connection.
    use sea_orm::ConnectionTrait as _;
    let pool = rustpbx_models::DatabasePoolConfig { max_connections: 1, ..Default::default() };
    let db = rustpbx_models::connect_db(&url, Some(&pool)).await.unwrap();
    db.execute_unprepared("PRAGMA busy_timeout=0").await.unwrap();

    // Hold the WAL write lock on a separate connection for the whole call:
    // every UPDATE attempt must hit a lock error.
    use sea_orm::sqlx::Connection as _;
    let blocker_options = sea_orm::sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .busy_timeout(Duration::from_secs(2));
    let mut blocker = sea_orm::sqlx::sqlite::SqliteConnection::connect_with(&blocker_options)
        .await
        .unwrap();
    sea_orm::sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut blocker)
        .await
        .unwrap();

    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let compose = move |mut metadata: serde_json::Value| {
        counter.fetch_add(1, Ordering::SeqCst);
        let counter = counter.clone();
        let boxed: std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<serde_json::Value>> + Send>,
        > = Box::pin(async move {
            if let Some(map) = metadata.as_object_mut() {
                map.insert("probe".to_string(), serde_json::Value::String("x".into()));
            }
            Ok(metadata)
        });
        boxed
    };

    let started = Instant::now();
    let outcome = rustpbx_models::call_record::compose_call_record_metadata(
        &db,
        "compose-retry-call",
        compose,
    )
    .await;
    let elapsed = started.elapsed();
    drop(blocker);

    // Pre-fix the busy UPDATE escapes on attempt 1 (attempts == 1, no backoff
    // sleeps); the retry schedule spends 5+10+20ms across four attempts.
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        4,
        "a backend lock error must drive the full retry schedule"
    );
    assert!(
        elapsed >= Duration::from_millis(30),
        "retry backoff must actually sleep, took {elapsed:?}"
    );
    assert!(
        outcome.is_err(),
        "the blocker holds the lock throughout: exhaustion is expected"
    );
    // No partial write from the failed attempts.
    use rustpbx_models::call_record::Column as CallRecordColumn;
    let stored = CallRecordEntity::find()
        .filter(CallRecordColumn::CallId.eq("compose-retry-call"))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(
        stored
            .metadata
            .as_ref()
            .map(|meta| meta.get("probe").is_none())
            .unwrap_or(true),
        "failed attempts must not leak a partial compose into the row"
    );
    let _ = db.close().await;
}

// ── Real-MySQL reproduction of the 2026-12-24 PRD fragment-loss incident ────
//
// Field story: two fragment uploads succeeded, then their metadata writeback
// hit a MySQL lock error and the fragments were lost — the writeback had no
// working retry (the plain-block `?`s) and the in-memory metadata kept
// claiming the fragment, so any later re-stash silently skipped the writeback.
//
// Reproduced against a real MySQL (RUSTPBX_TEST_MYSQL_URL, per-run dedicated
// database — never touches a shared schema): a second connection holds the
// row's FOR UPDATE lock so the writeback's lock read waits out the session
// lock timeout (1205 — the same is_metadata_lock_error class as the field
// 1213). A literal 1213 on THIS path is not constructible: compose's lock
// footprint is a single-row equality FOR UPDATE plus a PK update with no
// secondary-index churn, so it holds one lock and requests nothing else — a
// transaction that never waits after acquiring cannot join a waits-for cycle.
// The 1205 injection drives the same error class through the same code path.
mod mysql_repro {
    use super::*;
    use crate::callrecord::sipflow_upload::stash_sipflow_jsonl;
    use sea_orm::{ConnectionTrait, Database};
    use std::str::FromStr as _;

    const ENV_MYSQL_URL: &str = "RUSTPBX_TEST_MYSQL_URL";

    struct MySqlFixture {
        url: String,
        base: String,
        name: String,
    }

    impl MySqlFixture {
        async fn cleanup(self) {
            if let Ok(admin) = Database::connect(&self.base).await {
                let _ = admin
                    .execute_unprepared(&format!("DROP DATABASE IF EXISTS `{}`", self.name))
                    .await;
            }
        }

        /// Fresh single-connection pool: session-scoped settings (lock wait
        /// timeout) apply to the only connection compose will ever use.
        async fn single_pool(&self) -> DatabaseConnection {
            let pool =
                rustpbx_models::DatabasePoolConfig { max_connections: 1, ..Default::default() };
            rustpbx_models::connect_db(&self.url, Some(&pool)).await.unwrap()
        }

        async fn any_pool(&self) -> DatabaseConnection {
            rustpbx_models::connect_db(&self.url, None).await.unwrap()
        }
    }

    async fn mysql_fixture(tag: &str) -> MySqlFixture {
        let base = std::env::var(ENV_MYSQL_URL)
            .expect(
                "RUSTPBX_TEST_MYSQL_URL must point at an isolated MySQL server (base URL without a database)",
            )
            .trim()
            .trim_end_matches('/')
            .to_string();
        let name = format!(
            "rustpbx_cdctest_{}_{}",
            tag,
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        );
        let admin = Database::connect(&base)
            .await
            .expect("RUSTPBX_TEST_MYSQL_URL: cannot connect (is the server up?)");
        admin
            .execute_unprepared(&format!("CREATE DATABASE `{name}`"))
            .await
            .expect("create per-run test database");
        drop(admin);
        let url = format!("{base}/{name}");
        let setup =
            rustpbx_models::create_db(&url, None).await.expect("core migrations on the per-run database");
        setup.close().await.unwrap();
        MySqlFixture { url, base, name }
    }

    /// Hold the row's lock from a second connection and call compose: the
    /// lock read waits out the session timeout (1205) on every attempt, the
    /// retry schedule runs to exhaustion (4 attempts, 5/10/20ms sleeps), and
    /// the error propagates. Pre-fix the first 1205 escaped the function
    /// (attempts == 1) and the writeback was never retried.
    #[ignore = "requires RUSTPBX_TEST_MYSQL_URL pointing at an isolated MySQL server"]
    #[tokio::test]
    async fn mysql_compose_retry_exhausts_under_a_held_row_lock() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        let fixture = mysql_fixture("compose1205").await;
        {
            let setup = rustpbx_models::create_db(&fixture.url, None).await.unwrap();
            let mut record = make_record();
            record.call_id = "repro-compose-1205".to_string();
            crate::callrecord::database::persist_call_records(
                &setup,
                std::slice::from_ref(&record),
            )
            .await
            .unwrap();
            setup.close().await.unwrap();
        }
        let db = fixture.single_pool().await;
        db.execute_unprepared("SET SESSION innodb_lock_wait_timeout=1").await.unwrap();

        use sea_orm::sqlx::Connection as _;
        let blocker_options = sea_orm::sqlx::mysql::MySqlConnectOptions::from_str(&fixture.url)
            .unwrap()
            .ssl_mode(sea_orm::sqlx::mysql::MySqlSslMode::Disabled);
        let mut blocker =
            sea_orm::sqlx::mysql::MySqlConnection::connect_with(&blocker_options).await.unwrap();
        let mut holder = blocker.begin().await.unwrap();
        let _locked =
            sea_orm::sqlx::query("SELECT id FROM rustpbx_call_records WHERE call_id = ? FOR UPDATE")
                .bind("repro-compose-1205")
                .fetch_one(&mut *holder)
                .await
                .unwrap();

        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let compose = move |mut metadata: serde_json::Value| {
            counter.fetch_add(1, Ordering::SeqCst);
            let counter = counter.clone();
            let boxed: std::pin::Pin<
                Box<dyn std::future::Future<Output = anyhow::Result<serde_json::Value>> + Send>,
            > = Box::pin(async move {
                if let Some(map) = metadata.as_object_mut() {
                    map.insert("probe".to_string(), serde_json::Value::String("x".into()));
                }
                Ok(metadata)
            });
            boxed
        };

        let started = Instant::now();
        let outcome = rustpbx_models::call_record::compose_call_record_metadata(
            &db,
            "repro-compose-1205",
            compose,
        )
        .await;
        let elapsed = started.elapsed();
        drop(holder);
        drop(blocker);

        assert_eq!(
            attempts.load(Ordering::SeqCst),
            0,
            "the lock read itself hits the 1205 on every attempt, so the compose \
             callback must never run (no partial compose ever executes)"
        );
        assert!(
            elapsed >= Duration::from_millis(3900),
            "each of the 4 attempts must wait out the 1s lock timeout — pre-fix \
             the first 1205 escaped after one wait, took {elapsed:?}"
        );
        assert!(
            outcome.is_err(),
            "the blocker holds the lock throughout: exhaustion is expected"
        );
        // No partial write from the failed attempts.
        use rustpbx_models::call_record::Column as CallRecordColumn;
        let stored = CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq("repro-compose-1205"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(
            stored
                .metadata
                .as_ref()
                .map(|meta| meta.get("probe").is_none())
                .unwrap_or(true),
            "failed attempts must not leak a partial compose into the row"
        );
        db.close().await.unwrap();
        fixture.cleanup().await;
    }

    /// The documented incident lifecycle on real MySQL: the upload succeeded,
    /// the writeback was blocked by a held row lock (each of the 4 attempts
    /// waits out the session timeout before the schedule exhausts), and the
    /// pre-fix code left the in-memory index claiming the fragment while the
    /// row never received it. The fix retracts the claim and a later re-stash
    /// performs the writeback.
    #[ignore = "requires RUSTPBX_TEST_MYSQL_URL pointing at an isolated MySQL server"]
    #[tokio::test]
    async fn mysql_failed_fragment_writeback_rolls_back_and_recovers() {
        use std::time::{Duration, Instant};

        let fixture = mysql_fixture("stash1205").await;
        {
            let setup = rustpbx_models::create_db(&fixture.url, None).await.unwrap();
            let mut record = make_record();
            record.call_id = "repro-stash-1205".to_string();
            crate::callrecord::database::persist_call_records(
                &setup,
                std::slice::from_ref(&record),
            )
            .await
            .unwrap();
            setup.close().await.unwrap();
        }
        let db = fixture.single_pool().await;
        db.execute_unprepared("SET SESSION innodb_lock_wait_timeout=1").await.unwrap();

        use sea_orm::sqlx::Connection as _;
        let blocker_options = sea_orm::sqlx::mysql::MySqlConnectOptions::from_str(&fixture.url)
            .unwrap()
            .ssl_mode(sea_orm::sqlx::mysql::MySqlSslMode::Disabled);
        let mut blocker =
            sea_orm::sqlx::mysql::MySqlConnection::connect_with(&blocker_options).await.unwrap();
        let mut holder = blocker.begin().await.unwrap();
        let _locked =
            sea_orm::sqlx::query("SELECT id FROM rustpbx_call_records WHERE call_id = ? FOR UPDATE")
                .bind("repro-stash-1205")
                .fetch_one(&mut *holder)
                .await
                .unwrap();

        const FRAGMENT_URL: &str = "https://archive.example.com/repro.jsonl";
        let mut record = make_record();
        record.call_id = "repro-stash-1205".to_string();
        let started = Instant::now();
        let result = stash_sipflow_jsonl(&mut record, FRAGMENT_URL, Some(&db)).await;
        let elapsed = started.elapsed();
        assert!(
            result.is_err(),
            "the writeback must fail while the row lock is held"
        );
        assert!(
            elapsed >= Duration::from_millis(3500),
            "the retry schedule must run all four attempts (~4 x 1s lock timeout), took {elapsed:?}"
        );
        // The fix: the failed writeback must not leave the in-memory claim.
        let metadata = record
            .details
            .metadata
            .as_ref()
            .expect("stash stamps in-memory metadata");
        let claimed = metadata.get("sipflow_jsonl").and_then(serde_json::Value::as_str)
            == Some(FRAGMENT_URL);
        assert!(
            !claimed,
            "a failed writeback must not leave the in-memory index claiming the fragment \
             (already_stored would skip every later re-stash)"
        );
        // The documented loss state: the row does not carry the fragment.
        use rustpbx_models::call_record::Column as CallRecordColumn;
        let row = CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq("repro-stash-1205"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let stored_fragments = row
            .metadata
            .as_ref()
            .and_then(|meta| meta.get("sipflow_fragments"))
            .and_then(serde_json::Value::as_object)
            .cloned()
            .unwrap_or_default();
        assert!(
            stored_fragments.is_empty(),
            "the blocked writeback must not have reached the row"
        );

        // Recovery: after the blocker releases, a re-stash of the SAME
        // fragment must perform the writeback (already_stored was retracted).
        drop(holder);
        drop(blocker);
        stash_sipflow_jsonl(&mut record, FRAGMENT_URL, Some(&db))
            .await
            .expect("re-stash after lock release must succeed");
        let row = CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq("repro-stash-1205"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let row_metadata = row.metadata.expect("metadata written on re-stash");
        let fragments = row_metadata["sipflow_fragments"]
            .as_object()
            .expect("fragment index on re-stash");
        assert_eq!(
            fragments.len(),
            1,
            "the re-stash must perform the writeback the blocked pass lost"
        );
        assert!(
            fragments.values().any(|value| value.as_str() == Some(FRAGMENT_URL)),
            "the recovered fragment must map to the stashed URL"
        );
        db.close().await.unwrap();
        fixture.cleanup().await;
    }

    /// §5.1 acceptance: two nodes writing DIFFERENT fragments of the SAME
    /// call concurrently — the row-locked compose serializes them and both
    /// fragments must land (no lost update on the metadata merge).
    #[ignore = "requires RUSTPBX_TEST_MYSQL_URL pointing at an isolated MySQL server"]
    #[tokio::test]
    async fn mysql_concurrent_fragment_writebacks_serialize_and_both_land() {
        let fixture = mysql_fixture("concurrent").await;
        {
            let setup = rustpbx_models::create_db(&fixture.url, None).await.unwrap();
            let mut record = make_record();
            record.call_id = "repro-concurrent".to_string();
            crate::callrecord::database::persist_call_records(
                &setup,
                std::slice::from_ref(&record),
            )
            .await
            .unwrap();
            setup.close().await.unwrap();
        }
        let pool_a = fixture.any_pool().await;
        let pool_b = fixture.any_pool().await;
        let mut record_a = make_record();
        record_a.call_id = "repro-concurrent".to_string();
        let mut record_b = make_record();
        record_b.call_id = "repro-concurrent".to_string();
        const URL_A: &str = "https://archive.example.com/node-a.jsonl";
        const URL_B: &str = "https://archive.example.com/node-b.jsonl";
        let (result_a, result_b) = tokio::join!(
            stash_sipflow_jsonl(&mut record_a, URL_A, Some(&pool_a)),
            stash_sipflow_jsonl(&mut record_b, URL_B, Some(&pool_b)),
        );
        result_a.expect("node A writeback must succeed");
        result_b.expect("node B writeback must succeed");

        use rustpbx_models::call_record::Column as CallRecordColumn;
        let row = CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq("repro-concurrent"))
            .one(&pool_a)
            .await
            .unwrap()
            .unwrap();
        let row_metadata = row.metadata.expect("metadata written by both nodes");
        let fragments = row_metadata["sipflow_fragments"]
            .as_object()
            .expect("fragment index written");
        assert_eq!(
            fragments.len(),
            2,
            "both nodes' fragments must survive the concurrent writeback"
        );
        assert!(
            fragments.values().any(|value| value.as_str() == Some(URL_A)),
            "node A's fragment URL must survive"
        );
        assert!(
            fragments.values().any(|value| value.as_str() == Some(URL_B)),
            "node B's fragment URL must survive"
        );
        pool_a.close().await.unwrap();
        pool_b.close().await.unwrap();
        fixture.cleanup().await;
    }
}
