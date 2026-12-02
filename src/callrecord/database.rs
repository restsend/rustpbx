use std::collections::HashSet;

use sea_orm::{
    ColumnTrait, DatabaseConnection, DbBackend, EntityTrait, QueryFilter, QuerySelect, Set,
};

use crate::callrecord::CallRecord;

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

fn build_active_model(
    record: &CallRecord,
    valid_fks: Option<&ValidatedFkIds>,
) -> rustpbx_models::call_record::ActiveModel {
    use rustpbx_models::call_record::ActiveModel;

    let details = &record.details;

    let direction = details.direction.trim().to_ascii_lowercase();
    let status = details.status.trim().to_ascii_lowercase();
    let from_number = details.from_number.clone();
    let to_number = details.to_number.clone();
    let caller_name = details.caller_name.clone();
    let agent_name = details.agent_name.clone();
    let queue = details.queue.clone();
    let positive_id = |id: Option<i64>| id.filter(|&v| v > 0);
    // On the optimistic first attempt (`valid_fks == None`), trust positive
    // in-memory FK IDs directly so normal batches pay zero SELECT queries.
    // If the INSERT fails with a FK violation, `persist_call_records` resolves
    // `ValidatedFkIds` and rebuilds with stale IDs nulled out.
    let (department_id, extension_id, sip_trunk_id, route_id) = match valid_fks {
        Some(fks) => (
            fks.department(details.department_id),
            fks.extension(details.extension_id),
            fks.sip_trunk(details.sip_trunk_id),
            fks.route(details.route_id),
        ),
        None => (
            positive_id(details.department_id),
            positive_id(details.extension_id),
            positive_id(details.sip_trunk_id),
            positive_id(details.route_id),
        ),
    };
    let sip_gateway = details.sip_gateway.clone();

    let rewrite_original_from = if !details.rewrite.caller_original.is_empty() {
        Some(details.rewrite.caller_original.clone())
    } else {
        None
    };
    let rewrite_original_to = if !details.rewrite.callee_original.is_empty() {
        Some(details.rewrite.callee_original.clone())
    } else {
        None
    };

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

    let caller_uri = rustpbx_models::call_record::normalize_endpoint_uri(&record.caller);
    let callee_uri = rustpbx_models::call_record::normalize_endpoint_uri(&record.callee);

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

    let leg_timeline_json = if record.leg_timeline.is_empty() {
        None
    } else {
        serde_json::to_value(&record.leg_timeline).ok()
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
            serde_json::to_value(&m).ok()
        }),
        created_at: Set(record.start_time),
        updated_at: Set(record.end_time),
        archived_at: Set(None),
        ..Default::default()
    };

    active
}

fn is_foreign_key_violation(err: &sea_orm::DbErr) -> bool {
    if matches!(
        err.sql_err(),
        Some(sea_orm::SqlErr::ForeignKeyConstraintViolation(_))
    ) {
        return true;
    }
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("foreign key constraint") || msg.contains("23503")
}

fn has_any_fk_id(records: &[CallRecord]) -> bool {
    records.iter().any(|r| {
        let d = &r.details;
        d.department_id.is_some_and(|id| id > 0)
            || d.extension_id.is_some_and(|id| id > 0)
            || d.sip_trunk_id.is_some_and(|id| id > 0)
            || d.route_id.is_some_and(|id| id > 0)
    })
}

async fn exec_upsert(
    db: &DatabaseConnection,
    active_models: Vec<rustpbx_models::call_record::ActiveModel>,
) -> Result<(), sea_orm::DbErr> {
    use rustpbx_models::call_record::{Column, Entity};
    use sea_orm::sea_query::{Alias, Expr, ExprTrait, Func};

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
            return Err(e);
        }
        tracing::debug!(
            batch_size,
            "call-record batch already stored with identical values"
        );
    }

    Ok(())
}

pub async fn persist_call_records(
    db: &DatabaseConnection,
    records: &[CallRecord],
) -> anyhow::Result<()> {
    if records.is_empty() {
        return Ok(());
    }

    let active_models: Vec<_> = records
        .iter()
        .map(|record| build_active_model(record, None))
        .collect();
    match exec_upsert(db, active_models).await {
        Ok(()) => Ok(()),
        Err(e) if is_foreign_key_violation(&e) && has_any_fk_id(records) => {
            tracing::warn!(
                batch_size = records.len(),
                error = %e,
                "call record batch hit FK violation; validating FK referents and retrying"
            );
            let valid_fks = ValidatedFkIds::resolve(db, records).await;
            let retry_models: Vec<_> = records
                .iter()
                .map(|record| build_active_model(record, Some(&valid_fks)))
                .collect();
            exec_upsert(db, retry_models).await.map_err(Into::into)
        }
        Err(e) => Err(e.into()),
    }
}
