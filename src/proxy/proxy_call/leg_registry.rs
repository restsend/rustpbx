use crate::call::domain::{Leg, LegId};
use crate::call::runtime::conference_media_bridge::ConferenceBridgeHandle;
use crate::proxy::proxy_call::session_hooks::{EventSectionSpec, SessionExtensions};
use rsipstack::dialog::dialog::Dialog;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::task::JoinHandle;

/// All per-leg data bundled into a single struct so add/remove cannot forget
/// to touch one of the (former) parallel maps.
struct LegData {
    leg: Leg,
    dialog: Option<Dialog>,
    media_leg: Option<crate::media::leg::Leg>,
    transport: Option<crate::media::TransportMode>,
    answer: Option<String>,
    tasks: Vec<JoinHandle<()>>,
    conference_bridge: Option<ConferenceBridgeHandle>,
    /// Per-leg typed extensions bag — same shape as the session bag, so
    /// addon sections registered here ride ONLY this leg's events (merged
    /// by `leg_id` at enrichment time). Cleaned up with the leg.
    extensions: SessionExtensions,
}

impl LegData {
    fn new(leg: Leg, dialog: Option<Dialog>) -> Self {
        Self {
            leg,
            dialog,
            media_leg: None,
            transport: None,
            answer: None,
            tasks: Vec::new(),
            conference_bridge: None,
            extensions: SessionExtensions::new(),
        }
    }
}

pub struct LegRegistry {
    legs: HashMap<LegId, LegData>,
}

impl LegRegistry {
    pub fn new() -> Self {
        Self {
            legs: HashMap::new(),
        }
    }

    pub fn add_leg(
        &mut self,
        id: LegId,
        state: Leg,
        dialog: Option<Dialog>,
    ) {
        self.legs.insert(id, LegData::new(state, dialog));
    }

    pub fn remove(&mut self, id: &LegId) -> Option<Leg> {
        let data = self.legs.remove(id)?;
        if let Some(peer) = data.media_leg.as_ref() { peer.stop(); }
        if let Some(handle) = data.conference_bridge {
            handle.stop();
        }
        for handle in data.tasks {
            handle.abort();
        }
        Some(data.leg)
    }

    /// Remove a leg entry WITHOUT stopping its media peer, conference bridge
    /// or tasks. The caller takes ownership of the lifecycle. Used by the
    /// parallel-fork winner handoff: the winning fork's media peer must stay
    /// alive (it becomes the session's "callee" peer), while the loser forks
    /// use the regular [`Self::remove`] (which stops everything).
    pub fn remove_preserve_media(&mut self, id: &LegId) -> Option<Leg> {
        let data = self.legs.remove(id)?;
        Some(data.leg)
    }

    pub fn set_dialog(&mut self, id: LegId, dialog: Dialog) {
        if let Some(data) = self.legs.get_mut(&id) {
            data.dialog = Some(dialog);
        }
    }

    pub fn get_dialog(&self, id: &LegId) -> Option<&Dialog> {
        self.legs.get(id).and_then(|d| d.dialog.as_ref())
    }

    pub fn retain_dialogs_by_dialog_id(&mut self, terminated_id: &rsipstack::dialog::DialogId) {
        for data in self.legs.values_mut() {
            if let Some(ref dlg) = data.dialog {
                if dlg.id() == *terminated_id {
                    data.dialog = None;
                }
            }
        }
    }

    pub fn media_leg(&self, id: &LegId) -> Option<crate::media::leg::Leg> {
        self.legs.get(id).and_then(|data| data.media_leg.clone())
    }

    pub fn set_media_leg(&mut self, id: &LegId, peer: crate::media::leg::Leg) {
        if let Some(data) = self.legs.get_mut(id) {
            if let Some(old) = data.media_leg.replace(peer.clone()) {
                if !Arc::ptr_eq(&old, &peer) { old.stop(); }
            }
        }
    }

    /// Detach the media peer from `id` without stopping it (used when parking
    /// an active B-leg during a blind transfer attempt so a 486 rollback can
    /// restore the exact original peer).
    pub fn take_media_leg(&mut self, id: &LegId) -> Option<crate::media::leg::Leg> {
        self.legs.get_mut(id).and_then(|data| data.media_leg.take())
    }

    pub fn get_transport(&self, id: &LegId) -> Option<crate::media::TransportMode> {
        self.legs.get(id).and_then(|d| d.transport.clone())
    }

    pub fn set_transport(&mut self, id: LegId, transport: crate::media::TransportMode) {
        if let Some(data) = self.legs.get_mut(&id) {
            data.transport = Some(transport);
        }
    }

    pub fn caller_is_webrtc(&self) -> bool {
        self.get_transport(&LegId::new("caller"))
            .map(|t| t == crate::media::TransportMode::WebRtc)
            .unwrap_or(false)
    }

    pub fn callee_is_webrtc(&self) -> bool {
        self.get_transport(&LegId::new("callee"))
            .map(|t| t == crate::media::TransportMode::WebRtc)
            .unwrap_or(false)
    }

    pub fn get_answer(&self, id: &LegId) -> Option<&str> {
        self.legs.get(id).and_then(|d| d.answer.as_deref())
    }

    pub fn set_answer(&mut self, id: LegId, answer: String) {
        if let Some(data) = self.legs.get_mut(&id) {
            data.answer = Some(answer);
        }
    }

    pub fn leg_has_video(&self, id: &LegId) -> bool {
        self.media_leg(id)
            .and_then(|leg| leg.negotiated())
            .is_some_and(|profile| !profile.video.is_empty())
    }

    pub fn push_task(&mut self, id: LegId, handle: JoinHandle<()>) {
        if let Some(data) = self.legs.get_mut(&id) {
            data.tasks.push(handle);
        }
    }

    pub fn drain_tasks(&mut self) -> impl Iterator<Item = (LegId, Vec<JoinHandle<()>>)> + '_ {
        self.legs.iter_mut().filter_map(|(id, data)| {
            if data.tasks.is_empty() {
                None
            } else {
                Some((id.clone(), std::mem::take(&mut data.tasks)))
            }
        })
    }

    pub fn set_conference_bridge_handle(&mut self, id: LegId, handle: ConferenceBridgeHandle) {
        if let Some(data) = self.legs.get_mut(&id) {
            if let Some(old) = data.conference_bridge.take() {
                old.stop();
            }
            data.conference_bridge = Some(handle);
        }
    }

    pub fn conference_bridge_handle(&self, id: &LegId) -> Option<&ConferenceBridgeHandle> {
        self.legs
            .get(id)
            .and_then(|data| data.conference_bridge.as_ref())
    }

    pub fn remove_conference_bridge_handle(
        &mut self,
        id: &LegId,
    ) -> Option<ConferenceBridgeHandle> {
        self.legs
            .get_mut(id)
            .and_then(|d| d.conference_bridge.take())
    }

    pub fn stop_all_conference_bridge_handles(&mut self) {
        for data in self.legs.values_mut() {
            if let Some(handle) = data.conference_bridge.take() {
                handle.stop();
            }
        }
    }

    pub fn contains_key(&self, id: &LegId) -> bool {
        self.legs.contains_key(id)
    }

    pub fn len(&self) -> usize {
        self.legs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.legs.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&LegId, &Leg)> {
        self.legs.iter().map(|(id, d)| (id, &d.leg))
    }

    pub fn get(&self, id: &LegId) -> Option<&Leg> {
        self.legs.get(id).map(|d| &d.leg)
    }

    pub fn get_mut(&mut self, id: &LegId) -> Option<&mut Leg> {
        self.legs.get_mut(id).map(|d| &mut d.leg)
    }

    pub fn values(&self) -> impl Iterator<Item = &Leg> {
        self.legs.values().map(|d| &d.leg)
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Leg> {
        self.legs.values_mut().map(|d| &mut d.leg)
    }

    pub fn keys(&self) -> impl Iterator<Item = &LegId> {
        self.legs.keys()
    }

    pub fn insert(&mut self, id: LegId, state: Leg) {
        if let Some(data) = self.legs.get_mut(&id) {
            data.leg = state;
        } else {
            self.legs.insert(id, LegData::new(state, None));
        }
    }

    /// Insert/replace a typed event section scoped to one leg (addon API).
    /// The section rides only the events whose payload carries this leg's
    /// `leg_id`.
    pub fn set_event_section<S: EventSectionSpec>(&mut self, id: &LegId, section: S) {
        if let Some(data) = self.legs.get_mut(id) {
            data.extensions.set_event_section(section);
        }
    }

    /// Snapshot every leg's typed sections as `leg_id → (KEY → JSON)`,
    /// skipping legs without sections. Consumed by the emission choke point
    /// to refresh `CallMeta::leg_sections`.
    pub fn leg_sections_snapshot(
        &self,
    ) -> std::collections::BTreeMap<String, std::collections::BTreeMap<String, serde_json::Value>>
    {
        let mut out = std::collections::BTreeMap::new();
        for (id, data) in &self.legs {
            let sections = data.extensions.event_sections();
            if sections.is_empty() {
                continue;
            }
            out.entry(id.0.clone())
                .or_insert_with(std::collections::BTreeMap::new)
                .extend(sections.into_iter().map(|(k, v)| (k.to_string(), v)));
        }
        out
    }
}

impl Default for LegRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LegRegistry {
    fn drop(&mut self) {
        for data in self.legs.values() {
            if let Some(peer) = data.media_leg.as_ref() { peer.stop(); }
            for handle in &data.tasks {
                handle.abort();
            }
            if let Some(handle) = &data.conference_bridge {
                handle.stop();
            }
        }
    }
}
