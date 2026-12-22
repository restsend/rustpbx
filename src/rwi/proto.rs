use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Root call identity, constant across the call tree.
///
/// Populated with the session's own call context (`root = self`): the call the
/// session belongs to. Derived (transferred) sessions keep their own context —
/// there is no cross-session root propagation.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RootCallInfo {
    /// Control session that owns the IVR/queue visit of a split trunk reentry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callee: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callee_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
}

/// Common call context flattened into all call-scoped RWI events.
/// All fields are Option — when None they are omitted from JSON.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EventCallContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Control session that owns the IVR/queue visit of a split trunk
    /// re-entry (present only for a trusted split re-entry or its peer
    /// dispatch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consult_parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consult_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callee_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callee: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trunk: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_target: Option<String>,
    /// CC agent attribution — present only when the call actually involves a
    /// registered CC agent. Flattened into every call-scoped event payload
    /// (same mechanism as `direction`), replacing the former separate
    /// `cc_ringing` / `cc_answered` / `cc_hangup` events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// Queue (or skill-group queue label) the call is being served by, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_id: Option<String>,
    /// Transfer-flow origin — present only from the moment a transfer
    /// intent stashed it on the call meta (blind/REFER transfer start,
    /// consult leg dial, conference merge). Lets consumers tell transfer
    /// legs apart from ordinary call flow on ANY call-scoped event, not
    /// just `call_transferred`. Absent when the call has no transfer
    /// context (default none). An explicit `transfer_source` on the event
    /// itself (e.g. `call_transferred`) always wins over this enrichment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_source: Option<crate::rwi::event::TransferSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<RootCallInfo>,
    /// Addon-contributed typed event sections (top-level key → JSON),
    /// refreshed at the emission choke point from the session/leg
    /// extensions bags and merged into every call-scoped event payload.
    /// Never serialized as part of the context itself — [`merge_event_context`]
    /// folds each section under its reserved key.
    #[serde(skip)]
    pub sections: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Type alias for RWI event sender (used by the cc addon's agent event fanout).
pub type RwiEventTx = tokio::sync::mpsc::UnboundedSender<RwiEvent>;

/// Identifies the original customer call after the consultation target takes it over.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RetainedTransfer {
    pub root_session_id: String,
    pub direction: String,
    pub agent_id: String,
    /// The original parties (display names) captured by the dispatching node.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<RootCallInfo>,
}

pub use crate::rwi::event::RwiEvent;

// ═══════════════════════════════════════════════════════════════════════════════
// CallMeta and CallMetaStore — per-call metadata used by sipflow upload and
// event enrichment.
// ═══════════════════════════════════════════════════════════════════════════════

/// Per-call metadata for enriching events at dispatch time.
#[derive(Debug, Clone, Default)]
pub struct CallMeta {
    /// Root session id — constant across every leg of a logical call
    /// (inbound root Call-ID, generated root for originates, inherited by
    /// transfer/consult children). See `call::uui`.
    pub session_id: Option<String>,
    /// Present only for a trusted split trunk re-entry or its peer dispatch.
    pub routing_session_id: Option<String>,
    /// Verified business parent of a device-dialed consultation (see
    /// `proxy_call::call_meta::CallMeta`).
    pub consult_parent_session_id: Option<String>,
    /// Originator's consultation ID for business events on the receiving node.
    pub consult_session_id: Option<String>,
    pub caller: Option<String>,
    pub callee: Option<String>,
    pub caller_name: Option<String>,
    pub callee_name: Option<String>,
    pub direction: Option<String>,
    pub trunk: Option<String>,
    pub app_id: Option<String>,
    pub routing_target: Option<String>,
    /// CC agent attribution, synced from the session extensions by the proxy
    /// session (`agent_id` / `agent_name` written by the CC session hook).
    /// `None` for calls without CC agent participation.
    pub agent_id: Option<String>,
    pub agent_name: Option<String>,
    /// Preallocated agent-stage recording identity retained through terminal event dispatch.
    pub recording_id: Option<String>,
    pub queue_id: Option<String>,
    pub root: Option<RootCallInfo>,
    /// Flow-origin snapshot captured when a transfer starts on the session
    /// (which IVR/node or queue the call was in, or the transferring agent).
    /// Mapped into [`EventCallContext`] so EVERY call-scoped event dispatched
    /// after the stash carries it — consumers distinguish transfer-flow legs
    /// (blind target, consult, conference merge) from ordinary call flow on
    /// any event, not just the transfer events.
    pub transfer_source: Option<crate::rwi::event::TransferSource>,
    /// Departing stage identity captured before target attribution or stage cleanup.
    pub transfer_recording_id: Option<String>,
    /// Addon typed sections mirrored from the session extensions bag at the
    /// emission choke point (see [`EventCallContext::sections`]).
    pub sections: std::collections::BTreeMap<String, serde_json::Value>,
    /// Per-leg typed sections keyed by leg id — merged only into event
    /// payloads that carry the matching `leg_id`.
    pub leg_sections:
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, serde_json::Value>>,
    /// Proxy-internal: the main call awaits the retrieve that belongs to an
    /// announced client-local merge (see [`MergeResumeMark`]). Never mapped
    /// into [`EventCallContext`].
    pub merge_resume_mark: Option<MergeResumeMark>,
    /// The declared dial intent of a cluster child leg (`agent` / `consult`),
    /// stamped at registration. With [`Self::session_id`] naming the key the
    /// leg shares with the logical root, this marks an ADOPTED leg: it lives
    /// under the root's session id on a node that does not host the root,
    /// so root-keyed user-data operations belong to the root's home node,
    /// never to this leg.
    pub child_leg_role: Option<String>,
    /// Key of the leg's OWN user-data snapshot: where an adopted leg stores
    /// the object its dispatch carried. Set when the snapshot is installed;
    /// the resolution order reads it FIRST, so neither a late-arriving
    /// replica of the root's object nor any root-keyed write can change what
    /// this leg reports. Never mapped into [`EventCallContext`].
    pub dispatch_data_key: Option<String>,
}

impl CallMeta {
    /// Whether the meta at `key` belongs to a leg that adopted the root's id
    /// (a dispatching node that does not split its dial): it lives under the
    /// root's session id on a foreign node, so root-keyed reads and writes
    /// here are the AGENT leg's business, not the root's.
    pub fn is_adopted_root_key(&self, key: &str) -> bool {
        self.child_leg_role.is_some() && self.session_id.as_deref() == Some(key)
    }
}

/// Left on the MAIN call when a device announces a client-local merge BEFORE
/// resuming its held main leg: that resume's `call_unheld` is the merge's own
/// retrieve and reports `unhold_reason`. Spent by the first `call_unheld` of
/// the call; cleared by any `call_held` ahead of a later retrieve and when the
/// announced room ends; expires on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResumeMark {
    /// The consult connection whose merge announced the retrieve.
    pub consult_session_id: String,
    /// Monotonic deadline: the announcing device's own resume budget.
    pub expires_at: tokio::time::Instant,
}

impl From<CallMeta> for EventCallContext {
    fn from(m: CallMeta) -> Self {
        EventCallContext {
            session_id: m.session_id,
            routing_session_id: m.routing_session_id,
            consult_parent_session_id: m.consult_parent_session_id,
            consult_session_id: m.consult_session_id,
            caller: m.caller,
            callee: m.callee,
            caller_name: m.caller_name,
            callee_name: m.callee_name,
            direction: m.direction,
            trunk: m.trunk,
            app_id: m.app_id,
            routing_target: m.routing_target,
            agent_id: m.agent_id,
            agent_name: m.agent_name,
            queue_id: m.queue_id,
            transfer_source: m.transfer_source,
            root: m.root,
            sections: m.sections,
        }
    }
}

/// Thread-safe, concurrent in-memory store mapping call_id → CallMeta.
pub struct CallMetaStore {
    store: DashMap<String, CallMeta>,
}

impl CallMetaStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            store: DashMap::new(),
        })
    }

    pub fn insert(&self, call_id: String, meta: CallMeta) {
        self.store.insert(call_id, meta);
    }

    pub fn get_sync(&self, call_id: &str) -> Option<CallMeta> {
        self.store.get(call_id).map(|r| r.clone())
    }

    /// Whether live call meta exists for `call_id`.
    pub fn contains_key(&self, call_id: &str) -> bool {
        self.store.contains_key(call_id)
    }

    /// Whether a local call still consumes this session's business context:
    /// the session itself, a leg that inherits it as its root, or a leg it
    /// dispatched (the leg's routing session).
    pub(crate) fn uses_user_data(&self, session_id: &str) -> bool {
        self.contains_key(session_id)
            || self.store.iter().any(|entry| {
                entry.session_id.as_deref() == Some(session_id)
                    || entry.routing_session_id.as_deref() == Some(session_id)
            })
    }

    pub fn remove(&self, call_id: &str) {
        self.store.remove(call_id);
    }

    /// Current number of entries in the store.
    pub fn len(&self) -> usize {
        self.store.len()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RecordingMetadata {
    /// Recording-level unique identifier (UUID v4). Same id as the matching
    /// `record_started` / `record_stopped` events; lets consumers reconcile
    /// the metadata payload with its real-time counterparts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique_id: Option<String>,
    pub filename: String,
    pub file_size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callee_name: Option<String>,
    pub call_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_start_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_end_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_time: Option<String>,
    /// `true` on the call-level aggregate payload emitted once after every
    /// recording segment finished uploading; `false` on per-segment payloads
    /// (IVR slice, agent slice, …). Consumers that only care about "the call
    /// recording is fully available" filter on this instead of reconciling
    /// segment ids.
    #[serde(default)]
    pub full: bool,
    /// Canonical recording source: `ivr` / `agent` / `consult` / `ringing` /
    /// `voicemail` / `full` / `external`. Classified from the segment's
    /// free-form `segment_type` tag (`external` covers custom RWI/API tags
    /// and generic captures). `full` also marks the single whole-call
    /// artifact produced by SipFlow-based capture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Generic metadata bag, populated from `CallDetails.metadata`. Addons
    /// write flat string keys (e.g. `agent_id`, `queue_id`, `tenant_id`)
    /// that the core passes through without naming — external consumers
    /// read what they need.
    #[serde(flatten)]
    pub extra: Option<std::collections::HashMap<String, String>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Older producers (or hand-crafted webhook replays) may omit `full`;
    /// deserialization must stay tolerant and default to `false`.
    #[test]
    fn recording_metadata_defaults_full_when_absent() {
        let meta: RecordingMetadata = serde_json::from_value(serde_json::json!({
            "filename": "a.wav",
            "file_size": 12,
            "call_type": "inbound",
        }))
        .expect("legacy payload without `full` must deserialize");
        assert!(!meta.full);
    }

    #[tokio::test]
    async fn call_meta_store_insert_and_get() {
        let store = CallMetaStore::new();
        store.insert(
            "call-1".to_string(),
            CallMeta {
                caller: Some("1001".to_string()),
                callee: Some("1002".to_string()),
                caller_name: Some("alice".to_string()),
                ..Default::default()
            },
        );

        let meta = store.get_sync("call-1").expect("meta must exist");
        assert_eq!(meta.caller.as_deref(), Some("1001"));
        assert_eq!(meta.callee.as_deref(), Some("1002"));
        assert_eq!(meta.caller_name.as_deref(), Some("alice"));
    }

    #[tokio::test]
    async fn eventcallcontext_from_call_meta() {
        let meta = CallMeta {
            caller: Some("2001".to_string()),
            callee: Some("2002".to_string()),
            ..Default::default()
        };
        let ctx = EventCallContext::from(meta);
        assert_eq!(ctx.caller.as_deref(), Some("2001"));
        assert_eq!(ctx.callee.as_deref(), Some("2002"));
    }

    #[tokio::test]
    async fn eventcallcontext_carries_root() {
        let meta = CallMeta {
            caller: Some("2001".to_string()),
            callee: Some("2002".to_string()),
            caller_name: Some("alice".to_string()),
            callee_name: Some("2002".to_string()),
            root: Some(RootCallInfo {
                routing_session_id: None,
                caller: Some("2001".to_string()),
                caller_name: Some("alice".to_string()),
                callee: Some("2002".to_string()),
                callee_name: Some("2002".to_string()),
                call_id: Some("call-root-1".to_string()),
                start_time: Some("2026-01-01T00:00:00Z".to_string()),
            }),
            ..Default::default()
        };
        let ctx = EventCallContext::from(meta);
        let root = ctx.root.expect("root must be carried through");
        assert_eq!(root.call_id.as_deref(), Some("call-root-1"));
        assert_eq!(root.caller.as_deref(), Some("2001"));
        assert_eq!(root.start_time.as_deref(), Some("2026-01-01T00:00:00Z"));
    }

    #[test]
    fn root_serializes_as_nested_object_and_omits_none() {
        let root = RootCallInfo {
            caller: Some("2001".to_string()),
            call_id: Some("call-root-1".to_string()),
            ..Default::default()
        };
        let ctx = EventCallContext {
            root: Some(root),
            ..Default::default()
        };
        let json = serde_json::to_value(&ctx).unwrap();
        assert_eq!(json["root"]["caller"], "2001");
        assert_eq!(json["root"]["call_id"], "call-root-1");
        assert!(
            json["root"]["callee_name"].is_null(),
            "None fields omitted or null"
        );

        // root=None must be omitted entirely.
        let ctx = EventCallContext {
            root: None,
            ..Default::default()
        };
        let json = serde_json::to_value(&ctx).unwrap();
        assert!(json.get("root").is_none());
    }
}
