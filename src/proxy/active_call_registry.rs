use crate::proxy::proxy_call::sip_session::SipSessionHandle;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use serde::Serialize;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use tokio::sync::Notify;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize)]
pub enum ActiveProxyCallStatus {
    Ringing,
    Talking,
}

impl std::fmt::Display for ActiveProxyCallStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ActiveProxyCallStatus::Ringing => write!(f, "ringing"),
            ActiveProxyCallStatus::Talking => write!(f, "talking"),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ActiveProxyCallEntry {
    pub session_id: String,
    pub caller: Option<String>,
    pub callee: Option<String>,
    pub direction: String,
    pub started_at: DateTime<Utc>,
    pub answered_at: Option<DateTime<Utc>>,
    pub status: ActiveProxyCallStatus,
}

/// CC / desk call context stored alongside the active session so
/// `GET /cc/calls/{call_id}/context` can return queue / skill / IVR / CRM
/// fields after the queue-location enricher has run (contract §3.1).
#[derive(Clone, Debug, Default, Serialize)]
pub struct ActiveCallContextMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_group_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ivr_node_id: Option<String>,
    /// Wall-clock time the call entered its current IVR app — stamped next
    /// to the `ivr` session ext when the app starts so the monitor can show
    /// how long the call has been sitting in the IVR.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ivr_entered_at: Option<DateTime<Utc>>,
    /// Wall-clock time the call entered the queue — stamped when the queue
    /// app starts (`start_queue_app`). The monitor uses it as the wait-time
    /// source for the meta-fallback queued rows (shared `cc_acd_queue` row
    /// missing) so their wait clock starts at queue entry, not dialog start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_entered_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticket_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub customer_id: Option<String>,
}

/// Wall-clock millis for the registry heartbeat (process-local).
fn heartbeat_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Snapshot of the per-session event-loop heartbeats (metrics sampler input).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct HeartbeatStats {
    /// Session loops that have bumped a heartbeat.
    pub tracked: usize,
    /// Age of the oldest heartbeat, seconds.
    pub max_age_secs: u64,
    /// Heartbeats at or beyond the staleness threshold.
    pub stale: usize,
}

pub struct ActiveProxyCallRegistry {
    entries: DashMap<String, ActiveProxyCallEntry>,
    pending_ids: dashmap::DashSet<String>,
    handles: DashMap<String, SipSessionHandle>,
    // Lookup keys are either a full Dialog-ID or a plain Call-ID alias;
    // session ownership is indexed by bare SIP Call-ID (dialog tags not part of the key).
    handles_by_dialog: DashMap<String, SipSessionHandle>,
    dialog_by_session: DashMap<String, Vec<String>>,
    context_meta: DashMap<String, ActiveCallContextMeta>,
    /// Per-session event-loop heartbeat (unix millis); staleness tells the
    /// CC stuck-binding watchdog a hung loop from an idle-but-alive one.
    heartbeats: DashMap<String, Arc<AtomicU64>>,
    change_notify: Notify,
}

pub(crate) struct PendingCallId {
    registry: Arc<ActiveProxyCallRegistry>,
    id: String,
}

impl Drop for PendingCallId {
    fn drop(&mut self) {
        self.registry.pending_ids.remove(&self.id);
    }
}

impl Default for ActiveProxyCallRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ActiveProxyCallRegistry {
    pub fn new() -> Self {
        Self {
            entries: DashMap::new(),
            pending_ids: dashmap::DashSet::new(),
            handles: DashMap::new(),
            handles_by_dialog: DashMap::new(),
            dialog_by_session: DashMap::new(),
            context_meta: DashMap::new(),
            heartbeats: DashMap::new(),
            change_notify: Notify::new(),
        }
    }

    pub(crate) fn claim_pending_id(self: &Arc<Self>, id: &str) -> Option<PendingCallId> {
        if !self.pending_ids.insert(id.to_owned()) {
            return None;
        }
        let claim = PendingCallId {
            registry: self.clone(),
            id: id.to_owned(),
        };
        (!self.entries.contains_key(id)).then_some(claim)
    }

    /// Record a main-loop heartbeat for `session_id`.
    pub fn touch_heartbeat(&self, session_id: &str) {
        let now = heartbeat_now_ms();
        let slot = self
            .heartbeats
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(AtomicU64::new(now)))
            .clone();
        slot.store(now, std::sync::atomic::Ordering::Relaxed);
    }

    /// Heartbeat gauges for the metrics sampler (`stale` counts ages >=
    /// `stale_after_secs`). Sessions without a heartbeat are not tracked.
    pub fn heartbeat_stats(&self, stale_after_secs: u64) -> HeartbeatStats {
        let mut stats = HeartbeatStats::default();
        for entry in self.heartbeats.iter() {
            let age = heartbeat_now_ms()
                .saturating_sub(entry.value().load(std::sync::atomic::Ordering::Relaxed))
                / 1000;
            stats.tracked += 1;
            stats.max_age_secs = stats.max_age_secs.max(age);
            if age >= stale_after_secs {
                stats.stale += 1;
            }
        }
        stats
    }

    /// Seconds since the last heartbeat, or `None` when never bumped
    /// (treated as alive — never release an agent on missing data).
    pub fn heartbeat_age_secs(&self, session_id: &str) -> Option<u64> {
        let seen = self
            .heartbeats
            .get(session_id)
            .map(|v| v.load(std::sync::atomic::Ordering::Relaxed))?;
        Some(heartbeat_now_ms().saturating_sub(seen) / 1000)
    }

    /// Test-only: backdate a session's heartbeat.
    #[cfg(test)]
    pub(crate) fn backdate_heartbeat_for_test(&self, session_id: &str, age_secs: u64) {
        let now = heartbeat_now_ms();
        let slot = self
            .heartbeats
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(AtomicU64::new(now)))
            .clone();
        slot.store(
            now.saturating_sub(age_secs.saturating_mul(1000)),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Test-only: drop a session's heartbeat entirely.
    #[cfg(test)]
    pub(crate) fn clear_heartbeat_for_test(&self, session_id: &str) {
        self.heartbeats.remove(session_id);
    }

    fn notify_waiters(&self) {
        self.change_notify.notify_waiters();
    }

    pub fn upsert(&self, entry: ActiveProxyCallEntry, handle: SipSessionHandle) {
        // Emit dialog_created only for genuinely new sessions — upsert may be
        // called again for an existing session (e.g. media updates).
        let direction = entry.direction.clone();
        let entry_key = entry.session_id.clone();
        let is_new = self.entries.insert(entry_key.clone(), entry).is_none();
        if is_new {
            crate::metrics::sip::dialog_created(&direction);
        }
        self.handles.insert(handle.session_id().to_string(), handle.clone());
        // Session-id inheritance (REFER-Replaces replacement / cluster
        // children): the ENTRY is keyed by the logical (root) session id the
        // session adopted, while the handle's own id stays the physical
        // dialog call-id. Index the logical key too, or `get_handle(root)`
        // misses the replacement session and its hook callbacks (recording
        // segment start) resolve no handle.
        if entry_key != handle.session_id().to_string() {
            self.handles_by_dialog.insert(entry_key, handle);
        }
        self.notify_waiters();
    }

    pub fn register_dialog(&self, dialog_id: String, handle: SipSessionHandle) {
        let session_key = handle.session_id().to_string();
        self.handles_by_dialog.insert(dialog_id.clone(), handle);
        use dashmap::mapref::entry::Entry;
        match self.dialog_by_session.entry(session_key) {
            Entry::Occupied(mut e) => {
                e.get_mut().push(dialog_id);
            }
            Entry::Vacant(e) => {
                e.insert(vec![dialog_id]);
            }
        }
    }

    pub fn unregister_dialog(&self, dialog_id: &str) {
        let handle = self.handles_by_dialog.remove(dialog_id);
        if let Some((_, handle)) = handle {
            let should_remove = {
                let mut dialogs = self.dialog_by_session.get_mut(handle.session_id());
                match dialogs.as_mut() {
                    Some(d) => {
                        d.retain(|d| d != dialog_id);
                        d.is_empty()
                    }
                    None => false,
                }
            };
            if should_remove {
                self.dialog_by_session.remove(handle.session_id());
            }
        }
    }

    pub fn get_handle_by_dialog(&self, dialog_id: &str) -> Option<SipSessionHandle> {
        self.handles_by_dialog.get(dialog_id).map(|e| e.clone())
    }

    /// Typed lookup — the mirror of [`Self::register_dialog_identity`].
    /// The registry indexes dialog ownership by BARE Call-ID, so callers
    /// must never format a `DialogId` into its Display string
    /// (`{call_id}-{local}-{remote}` stops matching the moment the wire
    /// Call-ID itself contains '-', e.g. queue re-dial legs dial
    /// `{base}-rN`): pass the dialog identity and let this method pick the
    /// key.
    pub fn get_handle_by_dialog_identity(
        &self,
        dialog_id: &rsipstack::dialog::DialogId,
    ) -> Option<SipSessionHandle> {
        self.get_handle_by_dialog(&dialog_id.call_id)
    }

    pub fn register_call_id(&self, call_id: String, handle: SipSessionHandle) {
        self.register_dialog(call_id, handle);
    }

    pub fn get_handle_by_call_id(&self, call_id: &str) -> Option<SipSessionHandle> {
        self.get_handle_by_dialog(call_id)
    }

    pub fn unregister_call_id(&self, call_id: &str) {
        self.unregister_dialog(call_id);
    }

    pub fn register_dialog_identity(
        &self,
        dialog_id: &rsipstack::dialog::DialogId,
        handle: SipSessionHandle,
    ) {
        self.register_call_id(dialog_id.call_id.clone(), handle);
    }

    pub fn unregister_dialog_identity(&self, dialog_id: &rsipstack::dialog::DialogId) {
        self.unregister_call_id(&dialog_id.call_id);
    }

    pub fn update<F>(&self, session_id: &str, updater: F)
    where
        F: FnOnce(&mut ActiveProxyCallEntry),
    {
        if let Some(mut entry) = self.entries.get_mut(session_id) {
            updater(&mut *entry);
        }
        self.notify_waiters();
    }

    pub fn remove(&self, session_id: &str) {
        if let Some((_, entry)) = self.entries.remove(session_id) {            crate::metrics::sip::dialog_terminated(&entry.direction, "hangup");
        }
        self.handles.remove(session_id);
        self.context_meta.remove(session_id);
        self.heartbeats.remove(session_id);
        if let Some((_, dialogs)) = self.dialog_by_session.remove(session_id) {
            for dialog_id in dialogs {
                self.handles_by_dialog.remove(&dialog_id);
            }
        }
    }

    /// Identity-guarded removal: the entry is only deleted when the
    /// registered handle's instance token matches the caller's. Two sessions
    /// can share one key (a REFER-Replaces replacement inherits the root
    /// session id while the root session is still alive) — without the guard
    /// the FIRST session's teardown would delete the SECOND session's
    /// registry entry (its handle, context meta and heartbeat) out from
    /// under it.
    pub fn remove_if_current(&self, session_id: &str, instance: uuid::Uuid) {
        let matches = self
            .handles
            .get(session_id)
            .map(|handle| handle.instance_token() == instance)
            .unwrap_or(false);
        if matches {
            self.remove(session_id);
        }
    }

    pub fn set_context_meta(&self, session_id: String, meta: ActiveCallContextMeta) {
        self.context_meta.insert(session_id, meta);
    }

    pub fn get_context_meta(&self, session_id: &str) -> Option<ActiveCallContextMeta> {
        self.context_meta.get(session_id).map(|e| e.clone())
    }

    /// True when at least one live call carries queue context (`queue_id`
    /// stamped by the queue app). Used by the drain-time idle-connection
    /// eviction as a busy gate: while callers are waiting in a queue, the
    /// draining node must keep its agent connections reachable — evicting
    /// them strands the waiters, because WS upgrades are refused while
    /// draining and the agents cannot come back to serve the queue.
    ///
    /// Note the gate is deliberately conservative: `queue_id` is stamped at
    /// queue entry and kept for the call's lifetime, so the pause covers
    /// answered queue calls too.
    pub fn has_queued_calls(&self) -> bool {
        self.context_meta
            .iter()
            .any(|e| e.value().queue_id.is_some())
    }

    pub fn count(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn direction_counts(&self) -> ((usize, usize, usize), bool) {
        let mut counts = (0, 0, 0);
        let mut ringing = false;
        for entry in self.entries.iter() {
            ringing |= entry.status == ActiveProxyCallStatus::Ringing;
            match entry.direction.as_str() {
                "inbound" => counts.0 += 1,
                "outbound" => counts.1 += 1,
                _ => counts.2 += 1,
            }
        }
        (counts, ringing)
    }

    /// Count the entire direction but copy only the requested page. Do not
    /// lock the metadata store while holding a registry shard.
    pub(crate) fn direction_details(
        &self,
        direction: &str,
        limit: usize,
        metadata: Option<&crate::rwi::proto::CallMetaStore>,
    ) -> (usize, Vec<String>) {
        let inbound = direction == "inbound";
        let mut total = 0;
        let mut page = Vec::with_capacity(limit);
        for entry in self.entries.iter().filter(|e| e.direction == direction) {
            total += 1;
            if page.len() < limit {
                let party = if inbound {
                    &entry.caller
                } else {
                    &entry.callee
                };
                page.push((entry.session_id.clone(), party.clone()));
            }
        }
        let items = page
            .into_iter()
            .map(|(id, party)| {
                // Prefer the original party through ringing and answer. The
                // registry may be empty or contain a rewritten routing target.
                let party = metadata
                    .and_then(|store| store.get_sync(&id))
                    .filter(|meta| meta.direction.as_deref().is_none_or(|d| d == direction))
                    .and_then(|meta| if inbound { meta.caller } else { meta.callee })
                    .or(party);
                let Some(user) = party
                    .as_deref()
                    .and_then(crate::models::call_record::extract_sip_username)
                else {
                    return String::new();
                };
                let number = user
                    .strip_prefix("+86")
                    .or_else(|| user.strip_prefix("0086"))
                    .unwrap_or(&user);
                // The general masker passes extensions and arbitrary strings through.
                if number.len() == 11
                    && number.starts_with('1')
                    && number.bytes().all(|b| b.is_ascii_digit())
                {
                    rustpbx_crypto::masking::DefaultMasker.mask(number)
                } else {
                    String::new()
                }
            })
            .collect();
        (total, items)
    }

    pub fn list_recent(&self, limit: usize) -> Vec<ActiveProxyCallEntry> {
        let mut entries: Vec<_> = self.entries.iter().map(|e| e.clone()).collect();
        entries.sort_by_key(|b| std::cmp::Reverse(b.started_at));
        if entries.len() > limit {
            entries.truncate(limit);
        }
        entries
    }

    pub fn get(&self, session_id: &str) -> Option<ActiveProxyCallEntry> {
        self.entries.get(session_id).map(|e| e.clone())
    }

    pub fn get_handle(&self, session_id: &str) -> Option<SipSessionHandle> {
        self.handles.get(session_id).map(|e| e.clone())
    }

    /// Get all active session IDs
    pub fn session_ids(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.key().clone()).collect()
    }

    /// Snapshot of every live session handle (cluster transfer takeover:
    /// the peer gate scans for the session holding the transfer target's
    /// leg when the Replaces call-id names a session homed elsewhere).
    pub fn handles_snapshot(&self) -> Vec<SipSessionHandle> {
        self.handles.iter().map(|e| e.value().clone()).collect()
    }

    /// Session and dialog identities whose owner records must remain live.
    pub fn live_call_ids(&self) -> Vec<String> {
        let mut ids = self.session_ids();
        ids.extend(
            self.handles_by_dialog
                .iter()
                .map(|entry| entry.key().clone()),
        );
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Alias for count() for SessionRegistry compatibility
    pub fn len(&self) -> usize {
        self.count()
    }

    pub async fn wait_for_status(
        &self,
        session_id: &str,
        target: ActiveProxyCallStatus,
        timeout: std::time::Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(entry) = self.get(session_id) {
                if entry.status == target {
                    return true;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::select! {
                _ = self.change_notify.notified() => {}
                _ = tokio::time::sleep_until(deadline) => return false,
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Register a unified session handle
    /// This is used by SipSession to register itself
    pub fn register_handle(&self, session_id: String, handle: SipSessionHandle) {
        self.register_directed_handle(session_id, handle, &crate::call::DialDirection::Inbound);
    }

    pub(crate) fn register_directed_handle(
        &self,
        session_id: String,
        handle: SipSessionHandle,
        direction: &crate::call::DialDirection,
    ) {
        let entry = ActiveProxyCallEntry {
            session_id: session_id.clone(),
            caller: None,
            callee: None,
            direction: direction.to_string(),
            started_at: Utc::now(),
            answered_at: None,
            status: ActiveProxyCallStatus::Ringing,
        };
        tracing::debug!(
            registered_as = %session_id,
            handle_id = %handle.session_id(),
            "session registry register"
        );
        self.upsert(entry, handle);
    }

    pub fn handles_by_dialog_count(&self) -> usize {
        self.handles_by_dialog.len()
    }

    pub fn dialog_by_session_count(&self) -> usize {
        self.dialog_by_session.len()
    }

    /// Cleanup stale entries that have been inactive for longer than max_age
    /// Returns the number of entries removed
    pub fn cleanup_stale(&self, max_age: std::time::Duration) -> usize {
        let cutoff = Utc::now()
            - chrono::Duration::from_std(max_age).unwrap_or_else(|_| chrono::Duration::hours(1));

        let stale: Vec<(String, String)> = self
            .entries
            .iter()
            .filter(|entry| {
                let last_activity = entry.answered_at.unwrap_or(entry.started_at);
                last_activity < cutoff
            })
            .map(|entry| (entry.key().clone(), entry.direction.clone()))
            .collect();

        let count = stale.len();
        for (id, direction) in stale {
            self.entries.remove(&id);
            self.handles.remove(&id);
            self.context_meta.remove(&id);
            crate::metrics::sip::dialog_terminated(&direction, "stale_cleanup");
            if let Some((_, dialogs)) = self.dialog_by_session.remove(&id) {
                for dialog_id in dialogs {
                    self.handles_by_dialog.remove(&dialog_id);
                }
            }
        }

        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::proxy_call::sip_session::SipSession;

    fn make_handle(session_id: &str) -> SipSessionHandle {
        use crate::call::runtime::SessionId;

        let id = SessionId::from(session_id);
        let (handle, _cmd_rx) = SipSession::with_handle(id);
        handle
    }

    fn make_entry(session_id: &str) -> ActiveProxyCallEntry {
        ActiveProxyCallEntry {
            session_id: session_id.to_string(),
            caller: None,
            callee: None,
            direction: "outbound".to_string(),
            started_at: chrono::Utc::now(),
            answered_at: None,
            status: ActiveProxyCallStatus::Ringing,
        }
    }

    #[test]
    fn drain_details_mask_the_external_party_and_count_beyond_limit() {
        let registry = ActiveProxyCallRegistry::new();
        for (id, direction) in [("a", "inbound"), ("b", "outbound"), ("c", "internal")] {
            let mut entry = make_entry(id);
            entry.direction = direction.into();
            entry.caller = Some("+8613512344860".into());
            entry.callee = Some("sip:13923456789@example.test".into());
            registry.upsert(entry, make_handle(id));
        }
        assert_eq!(
            registry.direction_details("inbound", 1, None),
            (1, vec!["135****4860".into()])
        );
        assert_eq!(
            registry.direction_details("outbound", 1, None),
            (1, vec!["139****6789".into()])
        );
        registry.upsert(make_entry("d"), make_handle("d"));
        assert_eq!(registry.direction_details("outbound", 1, None).0, 2);
        assert_eq!(registry.direction_details("outbound", 1, None).1.len(), 1);
        registry.remove("b");
        assert_eq!(
            registry.direction_details("outbound", 50, None),
            (1, vec![String::new()])
        );
        let store = crate::rwi::proto::CallMetaStore::new();
        store.insert(
            "d".into(),
            crate::rwi::proto::CallMeta {
                callee: Some("tel:13512344860".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            registry.direction_details("outbound", 50, Some(&store)).1,
            ["135****4860"]
        );
        registry.update("d", |entry| entry.callee = Some("13923456789".into()));
        assert_eq!(
            registry.direction_details("outbound", 50, Some(&store)).1,
            ["135****4860"]
        );
        for value in [
            "1234",
            "anonymous",
            "免费13512344860",
            "13512344860.example",
        ] {
            registry.update("d", |entry| entry.callee = Some(value.into()));
            assert_eq!(registry.direction_details("outbound", 50, None).1, [""]);
        }
    }

    #[test]
    fn drain_counts_live_directions_after_replacement_and_removal() {
        use crate::call::DialDirection::*;
        let registry = ActiveProxyCallRegistry::new();
        for (id, direction) in [("a", Inbound), ("b", Outbound), ("c", Internal)] {
            registry.register_directed_handle(id.into(), make_handle(id), &direction);
        }
        assert_eq!(registry.direction_counts(), ((1, 1, 1), true));
        registry.register_directed_handle("a".into(), make_handle("a"), &Outbound);
        registry.remove("c");
        assert_eq!(registry.direction_counts(), ((0, 2, 0), true));
    }

    /// Heartbeat lifecycle: touch refresh, age, backdate/clear, remove cleanup.
    #[test]
    fn test_heartbeat_lifecycle() {
        let registry = ActiveProxyCallRegistry::new();
        let session = "session-heartbeat";

        // No heartbeat until the loop bumps it — unknown must read as None.
        assert!(registry.heartbeat_age_secs(session).is_none());

        registry.touch_heartbeat(session);
        assert!(registry.heartbeat_age_secs(session).is_some());
        assert!(registry.heartbeat_age_secs(session).unwrap() < 60);

        // Stale tier: backdated beyond the watchdog threshold reads as old.
        registry.backdate_heartbeat_for_test(session, 600);
        assert!(registry.heartbeat_age_secs(session).unwrap() >= 600);

        // Unknown tier: clearing makes the age None again (never judged dead).
        registry.clear_heartbeat_for_test(session);
        assert!(registry.heartbeat_age_secs(session).is_none());

        // remove() must not leak the heartbeat slot.
        let (handle, _cmd_rx) = {
            let id = crate::call::runtime::SessionId::from(session);
            SipSession::with_handle(id)
        };
        registry.upsert(
            ActiveProxyCallEntry {
                session_id: session.to_string(),
                caller: None,
                callee: None,
                direction: "inbound".to_string(),
                started_at: chrono::Utc::now(),
                answered_at: None,
                status: ActiveProxyCallStatus::Ringing,
            },
            handle,
        );
        registry.touch_heartbeat(session);
        assert!(registry.heartbeat_age_secs(session).is_some());
        registry.remove(session);
        assert!(registry.heartbeat_age_secs(session).is_none());
    }

    /// heartbeat_stats aggregates for the metrics sampler: tracked/max-age
    /// reflect the population, stale counts only ages beyond the threshold.
    #[test]
    fn test_heartbeat_stats_aggregates() {
        let registry = ActiveProxyCallRegistry::new();
        registry.touch_heartbeat("fresh-a");
        registry.touch_heartbeat("fresh-b");
        registry.backdate_heartbeat_for_test("stale-c", 300);

        let stats = registry.heartbeat_stats(120);
        assert_eq!(stats.tracked, 3);
        assert!(stats.max_age_secs >= 300);
        assert_eq!(stats.stale, 1);
    }

    /// Before fix: dialog_by_session stored only the LAST dialog, so remove() only
    /// cleaned the last entry — all previous handles_by_dialog entries leaked.
    /// After fix: all dialog ids are tracked and fully cleaned on remove().
    #[test]
    fn test_remove_cleans_all_dialog_handles() {
        let registry = ActiveProxyCallRegistry::new();
        let session = "session-1";
        let handle = make_handle(session);
        let entry = make_entry(session);

        // Simulate the sequence that happens during a real call:
        // 1. register_active_call  → registers server dialog
        registry.upsert(entry, handle.clone());
        registry.register_dialog("server-dialog".to_string(), handle.clone());
        assert_eq!(registry.handles_by_dialog_count(), 1);

        // 2. add_callee_dialog (trunk 1 attempt)
        registry.register_dialog("callee-dialog-1".to_string(), handle.clone());
        assert_eq!(registry.handles_by_dialog_count(), 2);

        // 3. add_callee_dialog (failover trunk 2)
        registry.register_dialog("callee-dialog-2".to_string(), handle.clone());
        assert_eq!(registry.handles_by_dialog_count(), 3);

        // All 3 dialogs should be tracked under this session
        assert_eq!(
            registry
                .dialog_by_session
                .get(session)
                .map(|e| e.len())
                .unwrap_or(0),
            3
        );

        // 4. Session ends → remove() must clean ALL three handles_by_dialog entries
        registry.remove(session);

        assert_eq!(registry.count(), 0, "entry should be gone");
        assert_eq!(
            registry.handles_by_dialog_count(),
            0,
            "all dialog handles must be cleaned up (was leaking before fix)"
        );
        assert_eq!(
            registry.dialog_by_session_count(),
            0,
            "dialog_by_session must be empty"
        );
    }

    /// Single-trunk call: server dialog + callee dialog → both must be cleaned.
    #[test]
    fn test_single_trunk_call_no_leak() {
        let registry = ActiveProxyCallRegistry::new();
        let session = "session-single";
        let handle = make_handle(session);

        registry.upsert(make_entry(session), handle.clone());
        registry.register_dialog("server-dlg".to_string(), handle.clone());
        registry.register_dialog("callee-dlg".to_string(), handle.clone());

        assert_eq!(registry.handles_by_dialog_count(), 2);

        registry.remove(session);

        assert_eq!(registry.handles_by_dialog_count(), 0);
        assert_eq!(registry.dialog_by_session_count(), 0);
    }

    /// unregister_dialog removes one dialog entry without touching others.
    #[test]
    fn test_unregister_dialog_partial() {
        let registry = ActiveProxyCallRegistry::new();
        let session = "session-partial";
        let handle = make_handle(session);

        registry.upsert(make_entry(session), handle.clone());
        registry.register_dialog("dlg-a".to_string(), handle.clone());
        registry.register_dialog("dlg-b".to_string(), handle.clone());

        // Unregister one
        registry.unregister_dialog("dlg-a");
        assert_eq!(registry.handles_by_dialog_count(), 1, "dlg-b should remain");

        // session still has 1 dialog tracked
        assert_eq!(
            registry
                .dialog_by_session
                .get(session)
                .map(|e| e.len())
                .unwrap_or(0),
            1
        );

        // Unregister second
        registry.unregister_dialog("dlg-b");
        assert_eq!(registry.handles_by_dialog_count(), 0);
        // session should be removed from dialog_by_session when empty
        assert_eq!(registry.dialog_by_session_count(), 0);
    }

    /// Multiple concurrent sessions should not interfere with each other.
    #[test]
    fn test_multiple_sessions_independent() {
        let registry = ActiveProxyCallRegistry::new();

        let h1 = make_handle("s1");
        let h2 = make_handle("s2");

        registry.upsert(make_entry("s1"), h1.clone());
        registry.upsert(make_entry("s2"), h2.clone());
        registry.register_dialog("s1-server".to_string(), h1.clone());
        registry.register_dialog("s1-callee".to_string(), h1.clone());
        registry.register_dialog("s2-server".to_string(), h2.clone());
        registry.register_dialog("s2-callee".to_string(), h2.clone());

        assert_eq!(registry.handles_by_dialog_count(), 4);

        // Remove session 1 — session 2 must be intact
        registry.remove("s1");
        assert_eq!(registry.count(), 1, "s2 still active");
        assert_eq!(
            registry.handles_by_dialog_count(),
            2,
            "only s2 dialogs remain"
        );

        registry.remove("s2");
        assert_eq!(registry.count(), 0);
        assert_eq!(registry.handles_by_dialog_count(), 0);
    }

    #[test]
    fn dialog_ownership_uses_bare_call_id() {
        let registry = ActiveProxyCallRegistry::new();
        let first = make_handle("first-session");
        let second = make_handle("second-session");
        let mut dialog = rsipstack::dialog::DialogId {
            call_id: "first-call".into(), local_tag: "local-tag".into(), remote_tag: String::new(),
        };
        registry.register_call_id(dialog.call_id.clone(), first.clone());
        assert_eq!(registry.get_handle_by_dialog(&dialog.call_id).unwrap().session_id(), "first-session");
        dialog.remote_tag = "remote-tag".into();
        registry.register_dialog_identity(&dialog, first.clone());
        dialog.local_tag = "another-local-tag".into();
        registry.register_dialog_identity(&dialog, first);
        assert_eq!(registry.handles_by_dialog_count(), 1, "tags must not create additional registry keys");
        assert_eq!(registry.get_handle_by_call_id(&dialog.call_id).unwrap().session_id(), "first-session");
        assert!(registry.get_handle_by_dialog(&dialog.to_string()).is_none());
        assert!(registry.get_handle_by_dialog(&format!("{}-{}", dialog.call_id, dialog.local_tag)).is_none());

        let other = rsipstack::dialog::DialogId { call_id: "second-call".into(), ..dialog.clone() };
        registry.register_dialog_identity(&other, second);
        registry.unregister_dialog_identity(&dialog);
        assert!(registry.get_handle_by_dialog(&dialog.call_id).is_none());
        assert!(registry.get_handle_by_call_id(&dialog.call_id).is_none());
        assert_eq!(registry.get_handle_by_dialog(&other.call_id).unwrap().session_id(), "second-session");
        registry.remove("second-session");
        registry.remove("first-session");
        assert_eq!(registry.handles_by_dialog_count(), 0);
        assert_eq!(registry.dialog_by_session_count(), 0);
    }

    #[test]
    fn test_context_meta_set_get_remove() {
        let registry = ActiveProxyCallRegistry::new();
        let session = "session-ctx";
        registry.upsert(make_entry(session), make_handle(session));
        registry.set_context_meta(
            session.to_string(),
            ActiveCallContextMeta {
                queue_id: Some("support".into()),
                queue_name: Some("Support".into()),
                skill_group_id: Some("support".into()),
                ..Default::default()
            },
        );
        let meta = registry.get_context_meta(session).expect("meta");
        assert_eq!(meta.queue_id.as_deref(), Some("support"));
        assert_eq!(meta.queue_name.as_deref(), Some("Support"));
        registry.remove(session);
        assert!(registry.get_context_meta(session).is_none());
    }

    /// Dual-live same-id contract — the mechanism the G↔R multi-hop re-entry
    /// rides (`session_id_live_reentry_adopt`, default ON): upsert overwrite
    /// is latest-wins, teardown is instance-scoped. The OLD session finishing
    /// first must NOT delete the NEWER session's registration out from under
    /// it (the REFER-Replaces precedent documented on `remove_if_current`).
    #[test]
    fn dual_live_same_id_latest_wins_and_instance_scoped_teardown() {
        let registry = ActiveProxyCallRegistry::new();
        let root = "dual-live-root";

        let old_handle = make_handle(root);
        let new_handle = make_handle(root);
        let old_instance = old_handle.instance_token();
        let new_instance = new_handle.instance_token();
        assert_ne!(
            old_instance, new_instance,
            "each session instance carries a distinct teardown token"
        );

        // The first (bridge) session registers the root id; the re-entering
        // leg adopts the SAME id while it is still live.
        registry.upsert(make_entry(root), old_handle);
        registry.upsert(make_entry(root), new_handle.clone());

        // Latest wins: by-id lookups resolve to the re-entering session.
        assert_eq!(registry.count(), 1, "one key, newest entry wins");
        let got = registry.get_handle(root).expect("newest entry must exist");
        assert_eq!(
            got.instance_token(),
            new_instance,
            "by-id lookups must resolve to the newest session during dual-live overlap"
        );

        // The OLD session finishing first must not delete the key out from
        // under the newer session.
        registry.remove_if_current(root, old_instance);
        assert!(
            registry.get(root).is_some(),
            "old session teardown must spare the newer session's registration"
        );
        assert!(
            registry.get_handle(root).is_some(),
            "old session teardown must spare the newer session's handle"
        );

        // The NEWEST session's teardown removes the shared key.
        registry.remove_if_current(root, new_instance);
        assert!(registry.get(root).is_none());
        assert!(registry.get_handle(root).is_none());
    }

    /// The drain-time eviction busy gate: a call with queue context holds
    /// the gate open until the call (and its context) is gone; a call
    /// without queue context never trips it.
    #[test]
    fn has_queued_calls_gate() {
        let registry = ActiveProxyCallRegistry::new();
        assert!(!registry.has_queued_calls());

        let handle = make_handle("queued-1");
        registry.upsert(make_entry("queued-1"), handle);
        registry.set_context_meta(
            "queued-1".to_string(),
            ActiveCallContextMeta {
                queue_id: Some("1001".into()),
                ..Default::default()
            },
        );
        assert!(registry.has_queued_calls(), "a queued call holds the gate");

        let handle2 = make_handle("plain-1");
        registry.upsert(make_entry("plain-1"), handle2);
        assert!(
            registry.has_queued_calls(),
            "gate stays held while any queued call is live"
        );

        registry.remove("queued-1");
        assert!(
            !registry.has_queued_calls(),
            "gate releases when the queued call's context is gone"
        );
    }
}
