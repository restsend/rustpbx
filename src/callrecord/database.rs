use std::collections::HashSet;

use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait, QueryFilter,
    QuerySelect, Set, TransactionTrait,
};

use crate::callrecord::CallRecord;
use std::time::Duration;

/// Null out a FK id when the referenced row no longer exists (e.g. an
/// auto-created trunk / extension that was never persisted, or was deleted
/// before the CDR landed). Without this, the INSERT fails with a SQLite
/// `FOREIGN KEY constraint failed` (code 787) and the call record is lost.
///
/// If the referent table cannot be queried (DB hiccup / table missing), keep
/// the id — the FK would not be enforceable anyway, and we must not lose the
/// call record because of a verification query.
/// Validated positive FK IDs present in the database for a single batch of
/// call records.
///
/// Nulling out stale FK IDs (e.g. an auto-created trunk / extension that was
/// never persisted, or was deleted before the CDR landed) prevents the INSERT
/// from failing with a `FOREIGN KEY constraint failed` error and losing the
/// call record.
///
/// Collecting distinct IDs across the whole batch and querying each referent
/// table once with `SELECT id ... WHERE id IN (...)` avoids up to
/// `4 * batch_size` sequential `SELECT` round-trips before every batch INSERT.
struct ValidatedFkIds {
    departments: HashSet<i64>,
    extensions: HashSet<i64>,
    sip_trunks: HashSet<i64>,
    routes: HashSet<i64>,
}

impl ValidatedFkIds {
    async fn resolve(db: &DatabaseConnection, records: &[CallRecord]) -> Self {
        let mut department_ids = HashSet::new();
        let mut extension_ids = HashSet::new();
        let mut sip_trunk_ids = HashSet::new();
        let mut route_ids = HashSet::new();

        for record in records {
            let details = &record.details;
            if let Some(id) = details.department_id.filter(|&id| id > 0) {
                department_ids.insert(id);
            }
            if let Some(id) = details.extension_id.filter(|&id| id > 0) {
                extension_ids.insert(id);
            }
            if let Some(id) = details.sip_trunk_id.filter(|&id| id > 0) {
                sip_trunk_ids.insert(id);
            }
            if let Some(id) = details.route_id.filter(|&id| id > 0) {
                route_ids.insert(id);
            }
        }

        let (departments, extensions, sip_trunks, routes) = tokio::join!(
            filter_existing_ids::<rustpbx_models::department::Entity>(
                db,
                rustpbx_models::department::Column::Id,
                department_ids,
            ),
            filter_existing_ids::<rustpbx_models::extension::Entity>(
                db,
                rustpbx_models::extension::Column::Id,
                extension_ids,
            ),
            filter_existing_ids::<rustpbx_models::sip_trunk::Entity>(
                db,
                rustpbx_models::sip_trunk::Column::Id,
                sip_trunk_ids,
            ),
            filter_existing_ids::<rustpbx_models::routing::Entity>(
                db,
                rustpbx_models::routing::Column::Id,
                route_ids,
            ),
        );

        Self {
            departments,
            extensions,
            sip_trunks,
            routes,
        }
    }

    fn department(&self, id: Option<i64>) -> Option<i64> {
        id.filter(|id| *id > 0 && self.departments.contains(id))
    }

    fn extension(&self, id: Option<i64>) -> Option<i64> {
        id.filter(|id| *id > 0 && self.extensions.contains(id))
    }

    fn sip_trunk(&self, id: Option<i64>) -> Option<i64> {
        id.filter(|id| *id > 0 && self.sip_trunks.contains(id))
    }

    fn route(&self, id: Option<i64>) -> Option<i64> {
        id.filter(|id| *id > 0 && self.routes.contains(id))
    }
}

/// Return the subset of `ids` that exist in `E`.
///
/// If the referent table cannot be queried (DB hiccup / table missing), keep
/// all `ids` — the FK would not be enforceable anyway, and we must not lose
/// the call record because of a verification query.
async fn filter_existing_ids<E>(
    db: &DatabaseConnection,
    id_col: E::Column,
    ids: HashSet<i64>,
) -> HashSet<i64>
where
    E: EntityTrait,
    E::Column: ColumnTrait,
{
    if ids.is_empty() {
        return ids;
    }
    let lookup: Vec<i64> = ids.iter().copied().collect();
    match E::find()
        .select_only()
        .column(id_col)
        .filter(id_col.is_in(lookup))
        .into_tuple::<i64>()
        .all(db)
        .await
    {
        Ok(found) => found.into_iter().collect(),
        Err(e) => {
            tracing::debug!(
                error = %e,
                table = %E::default().table_name(),
                count = ids.len(),
                "call record batch FK referent lookup failed; keeping ids"
            );
            ids
        }
    }
}

use rustpbx_crypto::FieldCipher;

/// Enciphered column values for one record, aligned with the fixed collection
/// order of [`encipher_cdr_fields`]. `None` keeps the field absent in the row.
#[derive(Default)]
pub(crate) struct CdrEnciphered {
    from_number: Option<String>,
    to_number: Option<String>,
    rewrite_original_from: Option<String>,
    rewrite_original_to: Option<String>,
    caller_uri: Option<String>,
    callee_uri: Option<String>,
    /// `metadata.user_data` subtree: one envelope string (enabled posture)
    /// or the original object (write-policy degrade / disabled posture).
    user_data_json: Option<serde_json::Value>,
    /// The whole `leg_timeline` column as one envelope string (enabled) or
    /// the original JSON (degrade / disabled posture).
    leg_timeline_json: Option<serde_json::Value>,
    /// The whole `metadata.trace` array as one envelope string (enabled) or
    /// the leaf-masked array (degrade posture).
    trace_json: Option<serde_json::Value>,
    /// `metadata.connected_callee`: one envelope string (enabled) or the
    /// original / leaf-masked string (degrade / disabled posture).
    connected_callee_json: Option<String>,
}

const FROM_NUMBER_COLUMN_LEN: usize = 64;
const REWRITE_COLUMN_LEN: usize = 128;

/// One batched cipher call for the whole persist batch. What an encryption
/// failure or an over-wide ciphertext becomes is the cipher's write policy
/// (`[cipher] on_encode_error`, attached by the app): plaintext, masked, or
/// an error that refuses the write.
async fn encipher_cdr_fields(
    records: &[CallRecord],
    cipher: &dyn FieldCipher,
) -> anyhow::Result<Vec<CdrEnciphered>> {
    // Fixed field order per record: from, to, rewrite_from, rewrite_to,
    // caller_uri, callee_uri, then the nested bags metadata.user_data /
    // metadata.trace / metadata.connected_callee / leg_timeline. Only `Some`
    // values enter the batch; the nested bags are whole-JSON envelopes with
    // no column-width limit, and their ORIGINAL values are kept so a
    // write-policy degrade can fall back JSON-aware (never a mangled string
    // in place of the structure).
    let mut slots: Vec<[Option<String>; 10]> = Vec::with_capacity(records.len());
    let mut originals: Vec<[Option<serde_json::Value>; 4]> = Vec::with_capacity(records.len());
    let mut batch: Vec<(String, usize)> = Vec::new();
    for record in records {
        let details = &record.details;
        let mut slot: [Option<String>; 10] = Default::default();
        let mut original: [Option<serde_json::Value>; 4] = Default::default();
        let protect_nested = cipher.is_enabled();

        let nested_text = |key: &str, value_slot: &mut Option<serde_json::Value>| -> Option<String> {
            if !protect_nested {
                return None;
            }
            match details.metadata.as_ref().and_then(|m| m.get(key)) {
                Some(value @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
                    let text = serde_json::to_string(value).ok().filter(|s| !s.is_empty())?;
                    *value_slot = Some(value.clone());
                    Some(text)
                }
                _ => None,
            }
        };

        let user_data_text = nested_text("user_data", &mut original[0]);
        let trace_text = nested_text("trace", &mut original[3]);
        let leg_timeline_text = if protect_nested && !record.leg_timeline.is_empty() {
            let value = serde_json::to_value(&record.leg_timeline).ok();
            let text = value.as_ref().and_then(|v| serde_json::to_string(v).ok()).filter(|s| !s.is_empty());
            if let (Some(value), Some(_)) = (&value, text.as_ref()) {
                original[1] = Some(value.clone());
            }
            text
        } else {
            None
        };
        let connected_callee_text = if protect_nested {
            details
                .metadata
                .as_ref()
                .and_then(|m| m.get("connected_callee"))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    let text = s.to_string();
                    original[2] = Some(serde_json::Value::String(text.clone()));
                    text
                })
        } else {
            None
        };

        for (position, value) in [
            details.from_number.clone(),
            details.to_number.clone(),
            (!details.rewrite.caller_original.is_empty())
                .then(|| details.rewrite.caller_original.clone()),
            (!details.rewrite.callee_original.is_empty())
                .then(|| details.rewrite.callee_original.clone()),
            rustpbx_models::call_record::normalize_endpoint_uri(&record.caller),
            rustpbx_models::call_record::normalize_endpoint_uri(&record.callee),
            user_data_text,
            leg_timeline_text,
            connected_callee_text,
            trace_text,
        ]
        .into_iter()
        .enumerate()
        {
            if let Some(text) = value {
                if !text.is_empty() {
                    let max_len = if position < 2 {
                        FROM_NUMBER_COLUMN_LEN
                    } else if position < 4 {
                        REWRITE_COLUMN_LEN
                    } else {
                        usize::MAX
                    };
                    batch.push((text.clone(), max_len));
                    slot[position] = Some(text);
                }
            }
        }
        slots.push(slot);
        originals.push(original);
    }
    let refs: Vec<(&str, usize)> = batch.iter().map(|(v, cap)| (v.as_str(), *cap)).collect();
    let encoded = rustpbx_crypto::walk::encode_many_fitting(cipher, &refs).await?;
    let mut cursor = encoded.into_iter();
    let settled = slots
        .into_iter()
        .zip(originals)
        .map(|(slot, original)| {
            let mut enciphered = CdrEnciphered::default();
            for (position, value) in slot.into_iter().enumerate() {
                let settled = value.map(|original| cursor.next().unwrap_or(original));
                if position < 6 {
                    match position {
                        0 => enciphered.from_number = settled,
                        1 => enciphered.to_number = settled,
                        2 => enciphered.rewrite_original_from = settled,
                        3 => enciphered.rewrite_original_to = settled,
                        4 => enciphered.caller_uri = settled,
                        _ => enciphered.callee_uri = settled,
                    }
                    continue;
                }
                let bag_index = position - 6;
                let bag = match &settled {
                    Some(text) if cipher.is_encoded(text) => {
                        Some(serde_json::Value::String(text.clone()))
                    }
                    Some(text) => {
                        let degraded = match cipher.on_encode_error() {
                            rustpbx_crypto::OnEncodeError::Plaintext => original[bag_index]
                                .clone()
                                .unwrap_or_else(|| serde_json::Value::String(text.clone())),
                            rustpbx_crypto::OnEncodeError::Mask => {
                                let mut value = original[bag_index]
                                    .clone()
                                    .unwrap_or_else(|| serde_json::Value::String(text.clone()));
                                mask_json_value_string_leaves(&mut value);
                                value
                            }
                            rustpbx_crypto::OnEncodeError::FailClosed => {
                                serde_json::Value::String(text.clone())
                            }
                        };
                        Some(degraded)
                    }
                    None => None,
                };
                match bag_index {
                    0 => enciphered.user_data_json = bag,
                    1 => enciphered.leg_timeline_json = bag,
                    2 => {
                        enciphered.connected_callee_json =
                            bag.as_ref().and_then(serde_json::Value::as_str).map(str::to_string);
                    }
                    3 => enciphered.trace_json = bag,
                    _ => {}
                }
            }
            enciphered
        })
        .collect();

    Ok(settled)
}

/// Mask every digit run inside the string leaves of a nested JSON value,
/// keeping the JSON structure and non-string values intact. Used ONLY by
/// the `on_encode_error = "mask"` storage degrade path.
fn mask_json_value_string_leaves(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => {
            let masked = rustpbx_crypto::masking::DefaultMasker.mask(text);
            *text = masked;
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                mask_json_value_string_leaves(item);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values_mut() {
                mask_json_value_string_leaves(item);
            }
        }
        _ => {}
    }
}

/// Retain the canonical root row while storing later, physically disjoint
/// episodes under their own existing call_id key.
pub(super) async fn persist_call_record_batch_with_cipher(
    db: &DatabaseConnection,
    records: &mut [CallRecord],
    cipher: &dyn FieldCipher,
) -> anyhow::Result<()> {
    let episode_ids = persist_records(db, records, OWNER_ROW_WAIT_BUDGET, true, cipher).await?;
    for (index, id) in episode_ids {
        records[index].extensions.insert(super::StoredCallRecordId(id));
    }
    Ok(())
}

fn is_foreign_key_violation(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<sea_orm::DbErr>()
        .is_some_and(|db_err| {
            matches!(
                db_err.sql_err(),
                Some(sea_orm::SqlErr::ForeignKeyConstraintViolation(_))
            )
        })
}

fn has_any_fk_id(records: &[CallRecord]) -> bool {
    records.iter().any(|record| {
        let details = &record.details;
        details.department_id.is_some()
            || details.extension_id.is_some()
            || details.sip_trunk_id.is_some()
            || details.route_id.is_some()
    })
}

fn build_active_model(
    record: &CallRecord,
    valid_fks: Option<&ValidatedFkIds>,
    enciphered: &CdrEnciphered,
) -> rustpbx_models::call_record::ActiveModel {
    use rustpbx_models::call_record::ActiveModel;

    let details = &record.details;

    let direction = details.direction.trim().to_ascii_lowercase();
    let status = details.status.trim().to_ascii_lowercase();
    let from_number = enciphered.from_number.clone();
    let to_number = enciphered.to_number.clone();
    let caller_name = details.caller_name.clone();
    let agent_name = details.agent_name.clone();
    let queue = details.queue.clone();
    // Optimistic insert: FK referents are validated ONLY after a FK-violation
    // retry (see `persist_call_records`) — the happy path pays no per-record
    // SELECT round-trips (the old `fk_id_or_none!` walk cost up to 4 queries
    // per record before every batch insert).
    let (department_id, extension_id, sip_trunk_id, route_id) = match valid_fks {
        Some(valid) => (
            valid.department(details.department_id),
            valid.extension(details.extension_id),
            valid.sip_trunk(details.sip_trunk_id),
            valid.route(details.route_id),
        ),
        None => (
            details.department_id,
            details.extension_id,
            details.sip_trunk_id,
            details.route_id,
        ),
    };
    let sip_gateway = details.sip_gateway.clone();

    let rewrite_original_from = enciphered.rewrite_original_from.clone();
    let rewrite_original_to = enciphered.rewrite_original_to.clone();

    let recording_url = details
        .recording_url
        .clone()
        .or_else(|| record.recorder.first().map(|media| media.path.clone()));
    let recording_duration_secs = details.recording_duration_secs;
    let has_transcript = details.has_transcript;
    let transcript_status = details.transcript_status.clone();
    let transcript_language = details.transcript_language.clone();
    let tags = details.tags.clone();
    let duration_secs = record
        .answer_time
        .map(|answer_time| (record.end_time - answer_time).num_seconds().max(0) as i32)
        .unwrap_or(0);

    let caller_uri = enciphered.caller_uri.clone();
    let callee_uri = enciphered.callee_uri.clone();

    let transcript_status_str = transcript_status
        .clone()
        .unwrap_or_else(|| "none".to_string());

    // Report columns promoted out of the JSONL/metadata: hangup reason and
    // final SIP status code.
    let hangup_reason = record.hangup_reason.as_ref().map(|r| r.to_string());

    // Media quality on the trunk-facing leg, from the reporter's
    // `media_quality` metadata entry.
    let (media_loss_pct, media_jitter_ms, media_rtt_ms) =
        crate::callrecord::extract_trunk_media_quality(
            record
                .details
                .metadata
                .as_ref()
                .and_then(|m| m.get("media_quality")),
            &direction,
        );
    let sip_status_code = if record.status_code > 0 {
        Some(record.status_code as i32)
    } else {
        None
    };

    let leg_timeline_json = match &enciphered.leg_timeline_json {
        // Enabled posture: the whole column as one envelope string; degrade
        // posture: the leaf-masked original JSON.
        Some(value) => Some(value.clone()),
        // Disabled posture (or nothing to protect): today's plaintext JSON.
        None => if record.leg_timeline.is_empty() {
            None
        } else {
            serde_json::to_value(&record.leg_timeline).ok()
        },
    };

    let active = ActiveModel {
        call_id: Set(record.call_id.clone()),
        session_id: Set(record.session_id.clone()),
        display_id: Set(None),
        direction: Set(direction.clone()),
        status: Set(status.clone()),
        started_at: Set(record.start_time),
        ended_at: Set(Some(record.end_time)),
        duration_secs: Set(duration_secs),
        from_number: Set(from_number.clone()),
        to_number: Set(to_number.clone()),
        caller_name: Set(caller_name.clone()),
        agent_name: Set(agent_name.clone()),
        queue: Set(queue.clone()),
        department_id: Set(department_id),
        extension_id: Set(extension_id),
        sip_trunk_id: Set(sip_trunk_id),
        outbound_sip_trunk_id: Set(details.outbound_sip_trunk_id),
        route_id: Set(route_id),
        sip_gateway: Set(sip_gateway.clone()),
        rewrite_original_from: Set(rewrite_original_from),
        rewrite_original_to: Set(rewrite_original_to),
        caller_uri: Set(caller_uri.clone()),
        callee_uri: Set(callee_uri.clone()),
        recording_url: Set(recording_url.clone()),
        recording_duration_secs: Set(recording_duration_secs),
        has_transcript: Set(has_transcript),
        transcript_status: Set(transcript_status_str),
        transcript_language: Set(transcript_language.clone()),
        tags: Set(tags.clone()),
        leg_timeline: Set(leg_timeline_json),
        media_loss_pct: Set(media_loss_pct),
        media_jitter_ms: Set(media_jitter_ms),
        media_rtt_ms: Set(media_rtt_ms),
        hangup_reason: Set(hangup_reason),
        sip_status_code: Set(sip_status_code),
        metadata: Set({
            let mut m = record.persistence_metadata();
            // Remember the path the CDR file was actually written to so the
            // console can still locate it after the storage root is changed in
            // config (issue #237). Stored in the existing metadata JSON column
            // to avoid a schema migration.
            if let Some(path) = record
                .details
                .cdr_file_path
                .as_deref()
                .filter(|p| !p.is_empty())
            {
                m.insert(
                    "cdr_path".to_string(),
                    serde_json::Value::String(path.to_string()),
                );
            }
            // Review 2026-12-16 #2: the nested bags carrying the customer
            // number are enveloped whole at persist — an envelope string for
            // the enabled posture, the original/masked JSON value for the
            // write-policy degrade. The connected callee (the answered
            // business number) and the call trace share the protection.
            let connected_callee_value = enciphered
                .connected_callee_json
                .as_ref()
                .map(|text| serde_json::Value::String(text.clone()));
            for (key, value) in [
                ("user_data", enciphered.user_data_json.as_ref()),
                ("trace", enciphered.trace_json.as_ref()),
                ("connected_callee", connected_callee_value.as_ref()),
            ] {
                if let Some(value) = value {
                    m.insert(key.to_string(), value.clone());
                }
            }
            serde_json::to_value(&m).ok()
        }),
        created_at: Set(record.start_time),
        updated_at: Set(record.end_time),
        archived_at: Set(None),
        ..Default::default()
    };

    active
}

/// How long a node that only carries a leg waits for the row's owner to write
/// it, and how often it looks.
const OWNER_ROW_WAIT_BUDGET: Duration = std::time::Duration::from_millis(1000);
const OWNER_ROW_WAIT_INTERVAL: Duration = std::time::Duration::from_millis(20);

fn is_mysql_deadlock(error: &anyhow::Error) -> bool {
    use sea_orm::{DbErr, RuntimeErr::SqlxError};

    let Some(DbErr::Exec(SqlxError(error)) | DbErr::Query(SqlxError(error))) =
        error.downcast_ref::<DbErr>()
    else {
        return false;
    };
    error
        .as_database_error()
        .and_then(|error| error.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>())
        .is_some_and(|error| error.number() == 1213)
}

/// A root row (`session_id == call_id`) that overlaps in time with the stored
/// anchor is a DIFFERENT physical episode of the same logical call (two
/// trunk legs re-entering the same root): it gets its own row id, so each
/// leg keeps its own recording and CDR while the root row stays the first
/// leg's. Overlapping snapshots that are peer copies of one episode stay
/// on the root row.
async fn persist_owned_episodes(
    db: &DatabaseConnection,
    records: &[CallRecord],
    owned: &[usize],
    mut models: Vec<rustpbx_models::call_record::ActiveModel>,
    mut roots: Vec<usize>,
) -> anyhow::Result<Vec<(usize, String)>> {
    use rustpbx_models::call_record::{Column, Entity};
    use std::collections::HashMap;

    roots.sort_by(|&a, &b| {
        records[owned[a]]
            .call_id
            .cmp(&records[owned[b]].call_id)
            .then_with(|| records[owned[a]].start_time.cmp(&records[owned[b]].start_time))
    });
    let tx = db.begin().await?;
    // Insert first to serialize concurrent writers even when no root row exists yet.
    Entity::insert_many(roots.iter().map(|&index| models[index].clone()))
        .on_conflict_do_nothing_on([Column::CallId])
        .exec_without_returning(&tx)
        .await?;
    type Times = (
        String,
        chrono::DateTime<chrono::Utc>,
        Option<chrono::DateTime<chrono::Utc>>,
        Option<serde_json::Value>,
    );
    let query = Entity::find()
        .select_only()
        .columns([Column::CallId, Column::StartedAt, Column::EndedAt, Column::Metadata])
        .filter(
            Column::CallId
                .is_in(roots.iter().map(|&index| records[owned[index]].call_id.clone())),
        );
    let query = if db.get_database_backend() == DbBackend::Sqlite {
        query
    } else {
        query.lock_exclusive()
    };
    let stored: HashMap<_, _> = query
        .into_tuple::<Times>()
        .all(&tx)
        .await?
        .into_iter()
        .map(|(key, start, end, metadata)| (key, (start, end, metadata)))
        .collect();

    let mut episode_ids = Vec::new();
    for index in roots {
        let record = &records[owned[index]];
        let (start, end, metadata) = stored
            .get(&record.call_id)
            .ok_or_else(|| anyhow::anyhow!("canonical CDR reservation returned no row"))?;
        let precise_time = |field: &str| {
            metadata
                .as_ref()
                .and_then(|metadata| metadata.get(field))
                .and_then(serde_json::Value::as_str)
                .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).ok())
                .map(|timestamp| timestamp.with_timezone(&chrono::Utc))
        };
        let anchor_start = precise_time("start_time").unwrap_or(*start);
        let anchor_end = precise_time("end_time").or(*end);
        // Overlapping snapshots can be peer copies of the same episode.
        if record.start_time != anchor_start
            && (anchor_end.is_some_and(|end| record.start_time >= end)
                || record.end_time <= anchor_start)
        {
            use base64::Engine;
            use sha2::{Digest, Sha256};
            let key = format!("{}:{}", record.call_id, record.start_time.to_rfc3339());
            let digest = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(key));
            let id = format!("cdr-{digest}");
            models[index].call_id = Set(id.clone());
            episode_ids.push((owned[index], id));
        }
    }
    upsert_call_record_models(&tx, models).await?;
    tx.commit().await?;
    Ok(episode_ids)
}

pub async fn persist_call_records(
    db: &DatabaseConnection,
    records: &[CallRecord],
) -> anyhow::Result<()> {
    persist_call_records_with_cipher(db, records, &rustpbx_crypto::IdentityCipher).await
}

/// Append trace events to the persisted CDR row's `metadata["trace"]`.
///
/// Cipher-aware: at persist the whole trace array is sealed as one envelope,
/// so the append decodes the current envelope, appends, and re-seals — under
/// the same row-locked transaction as the other post-call metadata updates.
/// No-op without a database handle or call id, and when the row does not
/// exist. Append degradation: when the cipher cannot re-seal, the events are
/// dropped with a warn — the trace is diagnostic and must never degrade into
/// plaintext; the recording URL lives in its own column. Without a cipher
/// (disabled posture) the events append as a plain array.
pub async fn append_call_trace(
    db: &DatabaseConnection,
    call_id: &str,
    events: Vec<serde_json::Value>,
    cipher: Option<&dyn FieldCipher>,
) -> anyhow::Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let cipher = cipher.filter(|cipher| cipher.is_enabled());
    let events = &events;
    rustpbx_models::call_record::compose_call_record_metadata(db, call_id, |mut metadata| {
        let cipher = cipher;
        let events = events;
        Box::pin(async move {
            if let Some(cipher) = cipher {
                let restored = match metadata.get("trace") {
                    Some(serde_json::Value::String(text)) if cipher.is_encoded(text) => {
                        let decoded = match cipher.decode(text).await {
                            Ok(decoded) => decoded,
                            Err(error) => {
                                tracing::warn!(
                                    call_id,
                                    %error,
                                    "trace append dropped: the sealed trace could not be decoded"
                                );
                                return Ok(metadata);
                            }
                        };
                        match serde_json::from_str::<serde_json::Value>(&decoded) {
                            Ok(value) => Some(value),
                            Err(error) => {
                                tracing::warn!(
                                    call_id,
                                    %error,
                                    "trace append dropped: the decoded trace is not valid JSON"
                                );
                                return Ok(metadata);
                            }
                        }
                    }
                    Some(array @ serde_json::Value::Array(_)) => Some(array.clone()),
                    Some(other) => {
                        let other = other.clone();
                        if let Some(map) = metadata.as_object_mut() {
                            map.insert("trace".to_string(), other);
                        }
                        return Ok(metadata);
                    }
                    None => None,
                };
                let mut items = match restored {
                    Some(serde_json::Value::Array(items)) => items,
                    Some(other) => {
                        tracing::warn!(
                            call_id,
                            "trace append dropped: the decoded trace is not an array ({other})"
                        );
                        return Ok(metadata);
                    }
                    None => Vec::new(),
                };
                items.extend(events.iter().cloned());
                let serialized =
                    serde_json::to_string(&serde_json::Value::Array(items))?;
                let sealed = cipher.encode(&serialized).await?;
                if !cipher.is_encoded(&sealed) {
                    tracing::warn!(
                        call_id,
                        "trace append dropped: cipher returned a non-envelope (degraded policy)"
                    );
                    return Ok(metadata);
                }
                if let Some(map) = metadata.as_object_mut() {
                    map.insert("trace".to_string(), serde_json::Value::String(sealed));
                }
                return Ok(metadata);
            }
            // Disabled posture: plain array append. A sealed trace here means
            // the persisting saver runs with a cipher this caller lacks —
            // appending would destroy the history and downgrade it to
            // plaintext, so the events are dropped with a warn instead (case
            // 096: 19 trace events became 1 recording event).
            let mut items = match metadata.get("trace") {
                Some(serde_json::Value::Array(items)) => items.clone(),
                Some(serde_json::Value::String(text))
                    if text.starts_with(rustpbx_crypto::ENVELOPE_PREFIX) =>
                {
                    tracing::warn!(
                        call_id,
                        "trace append dropped: the row's trace is sealed but this caller has no field cipher"
                    );
                    return Ok(metadata);
                }
                _ => Vec::new(),
            };
            items.extend(events.iter().cloned());
            if let Some(map) = metadata.as_object_mut() {
                map.insert("trace".to_string(), serde_json::Value::Array(items));
            }
            Ok(metadata)
        })
    })
    .await
}

/// Persist rows, enciphering sensitive fields through `cipher`. One batched
/// cipher call covers the whole batch.
pub async fn persist_call_records_with_cipher(
    db: &DatabaseConnection,
    records: &[CallRecord],
    cipher: &dyn FieldCipher,
) -> anyhow::Result<()> {
    // InnoDB rolls back the deadlocked statement. Rebuild the batch on each retry.
    let mut backoff_ms = [5, 10, 20].into_iter();
    loop {
        let result =
            persist_call_records_waiting_with_cipher(db, records, OWNER_ROW_WAIT_BUDGET, cipher)
                .await;
        if let Err(error) = &result
            && is_mysql_deadlock(error)
            && let Some(delay) = backoff_ms.next()
        {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            continue;
        }
        return result;
    }
}

/// [`persist_call_records_with_cipher`] with an explicit wait for the rows
/// this node does not write; for tests.
#[cfg(test)]
pub(crate) async fn persist_call_records_waiting(
    db: &DatabaseConnection,
    records: &[CallRecord],
    owner_wait: Duration,
) -> anyhow::Result<()> {
    persist_call_records_waiting_with_cipher(db, records, owner_wait, &rustpbx_crypto::IdentityCipher)
        .await
}

pub async fn persist_call_records_waiting_with_cipher(
    db: &DatabaseConnection,
    records: &[CallRecord],
    owner_wait: Duration,
    cipher: &dyn FieldCipher,
) -> anyhow::Result<()> {
    persist_records(db, records, owner_wait, false, cipher).await?;
    Ok(())
}

async fn persist_records(
    db: &DatabaseConnection,
    records: &[CallRecord],
    owner_wait: Duration,
    split_episodes: bool,
    cipher: &dyn FieldCipher,
) -> anyhow::Result<Vec<(usize, String)>> {
    if records.is_empty() {
        return Ok(Vec::new());
    }

    // One node writes the row (see `CdrRowOwner`): the session that minted
    // the call id. The other records in this batch are legs this node only
    // carries. They still went through the enrich hooks before this call and
    // still reach the completed hooks after it — those update the row in
    // place (recording URL, signaling fragment, trace) — so return only
    // once the owner's row is there for them to update.
    // One batched cipher call for the whole batch (one round-trip for remote
    // implementations), before any row model is built.
    let enciphered = encipher_cdr_fields(records, cipher).await?;
    // Only the row owner inserts. Carrying nodes wait for its row before
    // their completed hooks update recording and signaling fragments.
    let mut owned = Vec::new();
    let mut carried = Vec::new();
    let mut roots = Vec::new();
    let mut models = Vec::new();
    for (index, record) in records.iter().enumerate() {
        if record.owns_cdr_row() {
            if split_episodes && record.session_id.as_deref() == Some(record.call_id.as_str()) {
                roots.push(owned.len());
            }
            owned.push(index);
            models.push(build_active_model(record, None, &enciphered[index]));
        } else {
            carried.push(record);
        }
    }
    if !carried.is_empty() {
        tracing::debug!(
            batch_size = records.len(),
            carried = carried.len(),
            "call-record rows are written by the node that minted the call id; not inserting their rows"
        );
        crate::metrics::cdr::skipped_non_owner(carried.len() as u64);
    }
    let episode_ids = if roots.is_empty() {
        match upsert_call_record_models(db, models).await {
            Ok(()) => Vec::new(),
            // Optimistic insert hit a stale FK id: validate the batch's
            // referents (4 batched IN-queries, not 4*N) and retry ONCE with
            // the stale ids nulled. A second violation is a real error.
            Err(e) if is_foreign_key_violation(&e) && has_any_fk_id(records) => {
                tracing::warn!(
                    batch_size = records.len(),
                    error = %e,
                    "call record batch hit FK violation; validating FK referents and retrying"
                );
                let valid_fks = ValidatedFkIds::resolve(db, records).await;
                let retry_models: Vec<_> = records
                    .iter()
                    .enumerate()
                    .filter(|(_, record)| record.owns_cdr_row())
                    .map(|(index, record)| {
                        build_active_model(record, Some(&valid_fks), &enciphered[index])
                    })
                    .collect();
                upsert_call_record_models(db, retry_models).await?;
                Vec::new()
            }
            Err(e) => return Err(e.into()),
        }
    } else {
        match persist_owned_episodes(db, records, &owned, models, roots).await {
            Ok(ids) => ids,
            Err(e) if is_foreign_key_violation(&e) && has_any_fk_id(records) => {
                tracing::warn!(
                    batch_size = records.len(),
                    error = %e,
                    "call record episode batch hit FK violation; validating FK referents and retrying"
                );
                let valid_fks = ValidatedFkIds::resolve(db, records).await;
                let retry_models: Vec<_> = records
                    .iter()
                    .enumerate()
                    .filter(|(_, record)| record.owns_cdr_row())
                    .map(|(index, record)| {
                        build_active_model(record, Some(&valid_fks), &enciphered[index])
                    })
                    .collect();
                upsert_call_record_models(db, retry_models).await?;
                Vec::new()
            }
            Err(e) => return Err(e.into()),
        }
    };
    wait_for_owner_rows(db, &carried, owner_wait).await;
    Ok(episode_ids)
}

/// Upsert the given rows (see [`CdrRowOwner`]).
async fn upsert_call_record_models(
    db: &impl ConnectionTrait,
    active_models: Vec<rustpbx_models::call_record::ActiveModel>,
) -> anyhow::Result<()> {
    use rustpbx_models::call_record::{Column, Entity};
    use sea_orm::sea_query::{Alias, Expr, ExprTrait, Func};

    if active_models.is_empty() {
        return Ok(());
    }
    let batch_size = active_models.len();
    let incoming = |column| -> Expr {
        if db.get_database_backend() == DbBackend::MySql {
            Func::cust(Alias::new("VALUES")).arg(Expr::col(column)).into()
        } else {
            Expr::col((Alias::new("excluded"), column))
        }
    };
    if let Err(e) = Entity::insert_many(active_models)
        .on_conflict(
            sea_orm::sea_query::OnConflict::column(Column::CallId)
                .values([
                    Column::SessionId,
                    Column::DisplayId,
                    Column::Direction,
                    Column::Status,
                    Column::StartedAt,
                    Column::EndedAt,
                    Column::DurationSecs,
                    Column::FromNumber,
                    Column::ToNumber,
                    Column::CallerName,
                    Column::AgentName,
                    Column::Queue,
                    Column::DepartmentId,
                    Column::ExtensionId,
                    Column::SipTrunkId,
                    Column::OutboundSipTrunkId,
                    Column::RouteId,
                    Column::SipGateway,
                    Column::RewriteOriginalFrom,
                    Column::RewriteOriginalTo,
                    Column::CallerUri,
                    Column::CalleeUri,
                    Column::RecordingUrl,
                    Column::RecordingDurationSecs,
                    Column::HasTranscript,
                    Column::TranscriptStatus,
                    Column::TranscriptLanguage,
                    Column::Tags,
                    Column::LegTimeline,
                    Column::Metadata,
                    Column::HangupReason,
                    Column::SipStatusCode,
                    Column::MediaLossPct,
                    Column::MediaJitterMs,
                    Column::MediaRttMs,
                    Column::UpdatedAt,
                ].map(|column| {
                    // A peer's unrecorded CDR must not erase the recording owner's
                    // snapshot, including segment metadata and artifact locations.
                    // Keep the decision inside the upsert so concurrent saves are atomic.
                    let keep_recorded = Expr::col((Entity, Column::RecordingUrl))
                        .is_not_null()
                        .and(incoming(Column::RecordingUrl).is_null());
                    let selected = Expr::case(keep_recorded, Expr::col((Entity, column)))
                        .finally(incoming(column))
                        .into();
                    let selected = if matches!(column, Column::Metadata) {
                        // Every node owns its signaling fragment, regardless of
                        // which node owns the recording and the remaining snapshot.
                        rustpbx_models::call_record::merge_sipflow_fragments(
                            db.get_database_backend(),
                            selected,
                            Expr::col((Entity, Column::Metadata)),
                            incoming(Column::Metadata),
                        )
                    } else {
                        selected
                    };
                    (column, selected)
                }))
                .to_owned(),
        )
        .exec(db)
        .await
    {
        // Identical-value re-flush: MySQL 0 affected rows -> RecordNotInserted
        // is a durable no-op, not a failure.
        if !crate::db_report::is_noop_upsert(&e) {
            return Err(e.into());
        }
        tracing::debug!(
            batch_size,
            "call-record batch already stored with identical values"
        );
    }

    Ok(())
}

/// Re-ingest one overflowed CDR into `rustpbx_call_records` unless a row
/// with the same call_id already exists. Returns whether a row was written.
///
/// Replay must never overwrite: the overflow file is the snapshot taken at
/// save-failure time and lacks later write-backs (recording_url, trace) — a
/// pre-existing row means the call's row was written after all, and the
/// fresher data must win. `ON CONFLICT DO NOTHING` keeps the claim atomic
/// against a peer node replaying its own overflow copy of the same carried
/// call.
pub(crate) async fn insert_call_record_if_absent(
    db: &DatabaseConnection,
    record: &CallRecord,
    cipher: &dyn FieldCipher,
) -> anyhow::Result<bool> {
    use rustpbx_models::call_record::{Column, Entity};
    let records = std::slice::from_ref(record);
    let enciphered = encipher_cdr_fields(records, cipher).await?;
    let model = build_active_model(record, None, &enciphered[0]);
    let exec = |model| async {
        match Entity::insert(model)
            .on_conflict_do_nothing_on([Column::CallId])
            .exec_without_returning(db)
            .await
        {
            Ok(sea_orm::TryInsertResult::Inserted(inserted)) => Ok(inserted > 0),
            Ok(sea_orm::TryInsertResult::Conflicted | sea_orm::TryInsertResult::Empty) => {
                Ok(false)
            }
            Err(e) => Err(anyhow::Error::from(e)),
        }
    };
    match exec(model).await {
        Ok(inserted) => Ok(inserted),
        Err(e) if is_foreign_key_violation(&e) && has_any_fk_id(records) => {
            tracing::warn!(
                call_id = %record.call_id,
                error = %e,
                "fallback replay hit FK violation; validating FK referents and retrying"
            );
            let valid_fks = ValidatedFkIds::resolve(db, records).await;
            let retry_model = build_active_model(record, Some(&valid_fks), &enciphered[0]);
            exec(retry_model).await
        }
        Err(e) => Err(e),
    }
}

/// Wait until the rows of `records` exist — the nodes that minted their call
/// ids write them — or `budget` runs out.
///
/// Both nodes process the same hangup at the same moment, and the owner
/// writing its row within tens of milliseconds of it is not ordered against
/// this node reaching its completed hooks. Without this wait an update that
/// lands first would be a silent no-op and the leg's recording URL,
/// signaling fragment and trace would never be stored. A budget that runs
/// out means the owner never wrote its row (its node failed); this node's
/// updates are then dropped, which is the price of one writer per row.
async fn wait_for_owner_rows(db: &DatabaseConnection, records: &[&CallRecord], budget: Duration) {
    use rustpbx_models::call_record::{Column, Entity};
    use sea_orm::{ColumnTrait, PaginatorTrait, QueryFilter};

    let deadline = tokio::time::Instant::now() + budget;
    let mut pending: Vec<&str> = records
        .iter()
        .map(|record| record.call_id.as_str())
        .collect();
    while !pending.is_empty() {
        let mut waiting = Vec::new();
        for call_id in pending {
            let written = Entity::find()
                .filter(Column::CallId.eq(call_id))
                .count(db)
                .await
                .unwrap_or(0)
                > 0;
            if !written {
                waiting.push(call_id);
            }
        }
        pending = waiting;
        let now = tokio::time::Instant::now();
        if pending.is_empty() || now >= deadline {
            break;
        }
        tokio::time::sleep(OWNER_ROW_WAIT_INTERVAL.min(deadline - now)).await;
    }
    if !pending.is_empty() {
        tracing::debug!(
            calls = pending.len(),
            "the nodes that minted these call ids have not written their call-record rows; updates from this node are dropped"
        );
    }
}
