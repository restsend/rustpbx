//! RFC 4235 — the INVITE-initiated dialog event package (`Event: dialog`).
//!
//! Watchers (typically BLF keys on desk phones) SUBSCRIBE to a user's AoR and
//! receive `application/dialog-info+xml` NOTIFYs describing that user's INVITE
//! dialogs. The PBX does not see the user agents' own dialog state, so it
//! reports the dialogs it terminates as a B2BUA: each call leg facing a local
//! user is one dialog of that user, seen from the user's side (direction,
//! tags and local/remote identities are flipped accordingly).
//!
//! The [`DialogEventManager`] is the state store: call sessions report their
//! legs with [`DialogEventManager::update_session`] /
//! [`DialogEventManager::end_session`], and every subscription owns an
//! ordered queue of full-state documents. The SIP side (SUBSCRIBE handling and
//! NOTIFY delivery) lives in the presence module.
//!
//! Every NOTIFY carries `state="full"`. A dialog that just ended is reported
//! once as `terminated` and then dropped, so watchers can switch their lamps
//! off even if they do not treat a missing dialog as terminated.

use dashmap::DashMap;
use rsipstack::dialog::DialogId;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::mpsc;

/// Event package name (`Event:` / `Allow-Events:` header value).
pub const DIALOG_EVENT_PACKAGE: &str = "dialog";
/// The three event packages this node serves, advertised on every SUBSCRIBE
/// 200 and NOTIFY (RFC 3265 §7.2).
pub const ALLOW_EVENTS_HEADER: &str = "presence, dialog, message-summary";

pub fn allow_events_header() -> rsipstack::sip::Header {
    // rsipstack has no typed Allow-Events; the untyped form renders
    // `Allow-Events: <value>` verbatim.
    rsipstack::sip::Header::Other("Allow-Events".into(), ALLOW_EVENTS_HEADER.into())
}
/// MIME type of the NOTIFY body (RFC 4235 §4).
pub const DIALOG_INFO_CONTENT_TYPE: &str = "application/dialog-info+xml";
const DIALOG_INFO_NAMESPACE: &str = "urn:ietf:params:xml:ns:dialog-info";

/// Whether the reported user sent (`initiator`) or received (`recipient`)
/// the INVITE that created the dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogDirection {
    Initiator,
    Recipient,
}

impl DialogDirection {
    fn as_str(self) -> &'static str {
        match self {
            DialogDirection::Initiator => "initiator",
            DialogDirection::Recipient => "recipient",
        }
    }
}

/// Dialog state machine of RFC 4235 §3.7.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogInfoState {
    Trying,
    Proceeding,
    Early,
    Confirmed,
    Terminated,
}

impl DialogInfoState {
    pub fn as_str(self) -> &'static str {
        match self {
            DialogInfoState::Trying => "trying",
            DialogInfoState::Proceeding => "proceeding",
            DialogInfoState::Early => "early",
            DialogInfoState::Confirmed => "confirmed",
            DialogInfoState::Terminated => "terminated",
        }
    }
}

/// One INVITE dialog of a local user, as reported by a call session.
///
/// All fields are from the point of view of the user named by `entity`:
/// `local_tag` is the tag the user's UA chose, `remote_uri` is the party it
/// talks to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegDialog {
    /// Stable identifier for the lifetime of this dialog (the `id` attribute).
    pub id: String,
    /// Normalized identity of the user the dialog belongs to; see
    /// [`normalize_entity`].
    pub entity: String,
    pub direction: DialogDirection,
    pub state: DialogInfoState,
    pub call_id: Option<String>,
    pub local_tag: Option<String>,
    pub remote_tag: Option<String>,
    pub local_uri: Option<String>,
    pub remote_uri: Option<String>,
    /// The dialog's media is on hold. Reported as `+sip.rendering="no"` on
    /// the local target (RFC 4235 §4.1.6.2), the signal BLF keys show as
    /// "held"; the dialog state itself stays `confirmed`.
    pub held: bool,
}

/// A dialog as it appears in a dialog-info document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialogInfoEntry {
    pub dialog: LegDialog,
    /// Seconds since the dialog was first reported.
    pub duration_secs: u64,
}

/// A document queued for one subscription.
#[derive(Clone, Debug)]
pub struct DialogNotify {
    pub dialogs: Vec<DialogInfoEntry>,
    /// Seconds left on the subscription; `None` ends the subscription
    /// (`Subscription-State: terminated`).
    pub expires_left: Option<u64>,
    /// `reason` parameter of a terminating `Subscription-State`.
    pub terminate_reason: Option<&'static str>,
}

impl DialogNotify {
    pub fn is_final(&self) -> bool {
        self.expires_left.is_none()
    }

    /// `Subscription-State` header value for this NOTIFY.
    pub fn subscription_state(&self) -> String {
        match (self.expires_left, self.terminate_reason) {
            (Some(left), _) => format!("active;expires={left}"),
            (None, Some(reason)) => format!("terminated;reason={reason}"),
            (None, None) => "terminated".to_string(),
        }
    }
}

/// A watcher subscribed to one entity's dialogs.
#[derive(Clone, Debug)]
pub struct DialogSubscriber {
    /// Watcher address (From of the SUBSCRIBE).
    pub aor: rsipstack::sip::Uri,
    pub dialog_id: DialogId,
    pub expires: Instant,
    /// Ordered delivery queue consumed by the NOTIFY worker of this
    /// subscription. Dropping the subscriber closes it.
    pub queue: mpsc::UnboundedSender<DialogNotify>,
}

impl DialogSubscriber {
    fn expires_left(&self, now: Instant) -> u64 {
        self.expires.saturating_duration_since(now).as_secs()
    }
}

struct TrackedDialog {
    dialog: LegDialog,
    created: Instant,
}

impl TrackedDialog {
    fn entry(&self, now: Instant) -> DialogInfoEntry {
        DialogInfoEntry {
            dialog: self.dialog.clone(),
            duration_secs: now.saturating_duration_since(self.created).as_secs(),
        }
    }
}

/// Key of a live dialog within its entity: the dialog id first, so the
/// entity's dialogs iterate in id order, then the reporting session.
type DialogKey = (String, String);

/// Everything known about one watched or reporting entity. Each entity is
/// its own map entry, so updates and fan-outs cost `O(dialogs of that
/// entity)` and calls of different users do not contend.
#[derive(Default)]
struct EntityState {
    dialogs: BTreeMap<DialogKey, TrackedDialog>,
    subscribers: Vec<DialogSubscriber>,
}

impl EntityState {
    fn live_entries(&self, now: Instant) -> Vec<DialogInfoEntry> {
        self.dialogs
            .values()
            .map(|tracked| tracked.entry(now))
            .collect()
    }

    /// Queue a document for every subscriber. Returns the dialog ids of the
    /// subscribers dropped because their worker is gone.
    fn fan_out(&mut self, dialogs: Vec<DialogInfoEntry>, now: Instant) -> Vec<DialogId> {
        let mut dropped = Vec::new();
        self.subscribers.retain(|sub| {
            let sent = sub
                .queue
                .send(DialogNotify {
                    dialogs: dialogs.clone(),
                    expires_left: Some(sub.expires_left(now)),
                    terminate_reason: None,
                })
                .is_ok();
            if !sent {
                dropped.push(sub.dialog_id.clone());
            }
            sent
        });
        dropped
    }

    /// Queue the final `terminated` document for `sub`.
    fn end(&self, sub: &DialogSubscriber, reason: Option<&'static str>, now: Instant) {
        let _ = sub.queue.send(DialogNotify {
            dialogs: self.live_entries(now),
            expires_left: None,
            terminate_reason: reason,
        });
    }

    fn is_idle(&self) -> bool {
        self.dialogs.is_empty() && self.subscribers.is_empty()
    }
}

/// `reason` of the final NOTIFY sent when the package is switched off.
const DISABLED_REASON: &str = "rejected";

/// Session id under which the synthetic DND dialog of a user is reported.
const DND_SESSION_PREFIX: &str = "dnd:";
/// `id` of the synthetic DND dialog.
const DND_DIALOG_ID: &str = "dnd";

/// State store of the dialog event package.
///
/// The package is off unless `[proxy] dialog_events = true` and the presence
/// module is loaded; while off, [`Self::is_enabled`] is a single atomic load
/// and nothing is tracked.
#[derive(Default)]
pub struct DialogEventManager {
    /// `[proxy] dialog_events`.
    configured: AtomicBool,
    /// The presence module (which serves `SUBSCRIBE`/`NOTIFY`) is loaded.
    module_active: AtomicBool,
    /// `configured && module_active`; read on every call leg transition.
    enabled: AtomicBool,
    /// `[proxy] dnd_action = "busy"`: a user in DND is shown with a
    /// confirmed dialog, so BLF keys light up busy.
    dnd_busy: AtomicBool,
    /// Serializes switching the package on and off.
    toggle: parking_lot::Mutex<()>,
    /// Which dialogs each call session reported last, as `(entity, id)`.
    sessions: DashMap<String, Vec<(String, String)>>,
    /// Live dialogs and subscriptions, by entity.
    entities: DashMap<String, EntityState>,
    /// Entity of each subscription, by its SIP dialog.
    subscriptions: DashMap<DialogId, String>,
}

impl DialogEventManager {
    /// A store with the package switched off.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the package is on. Call sessions check this before building
    /// any report, so a deployment without BLF pays one atomic load per leg
    /// transition.
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    /// Apply `[proxy] dialog_events` (at start and on config reload).
    pub fn set_configured(&self, on: bool) {
        self.configured.store(on, Ordering::SeqCst);
        self.apply();
    }

    /// Record whether the presence module is loaded.
    pub fn set_module_active(&self, on: bool) {
        self.module_active.store(on, Ordering::SeqCst);
        self.apply();
    }

    /// Apply `[proxy] dnd_action`: with `busy`, users in DND are reported
    /// with a confirmed dialog (see [`Self::report_dnd`]). Switching it off
    /// ends the DND dialogs reported so far.
    pub fn set_dnd_busy(&self, on: bool) {
        if self.dnd_busy.swap(on, Ordering::SeqCst) && !on {
            let sessions: Vec<String> = self
                .sessions
                .iter()
                .filter(|entry| entry.key().starts_with(DND_SESSION_PREFIX))
                .map(|entry| entry.key().clone())
                .collect();
            for session in sessions {
                self.end_session(&session);
            }
        }
    }

    /// Report whether `user` is in Do-Not-Disturb. While DND is on and
    /// `dnd_action = "busy"`, the user carries a confirmed dialog without
    /// a peer, which BLF keys show like a call in progress: the caller
    /// would get busy, so the key says busy. Without `busy` the phone rings
    /// as usual, and nothing is reported.
    pub fn report_dnd(&self, user: &str, on: bool) {
        let Some(entity) = normalize_entity(user) else {
            return;
        };
        let session = format!("{DND_SESSION_PREFIX}{entity}");
        if on && self.dnd_busy.load(Ordering::SeqCst) {
            self.update_session(
                &session,
                vec![LegDialog {
                    id: DND_DIALOG_ID.to_string(),
                    entity,
                    direction: DialogDirection::Recipient,
                    state: DialogInfoState::Confirmed,
                    call_id: None,
                    local_tag: None,
                    remote_tag: None,
                    local_uri: None,
                    remote_uri: None,
                    held: false,
                }],
            );
        } else {
            self.end_session(&session);
        }
    }

    fn apply(&self) {
        let _toggle = self.toggle.lock();
        let on =
            self.configured.load(Ordering::SeqCst) && self.module_active.load(Ordering::SeqCst);
        if self.enabled.swap(on, Ordering::SeqCst) && !on {
            self.clear();
        }
    }

    /// Forget every dialog and end every subscription (package switched off).
    fn clear(&self) {
        let now = Instant::now();
        self.sessions.clear();
        let mut ended = Vec::new();
        self.entities.retain(|_, state| {
            ended.append(&mut state.subscribers);
            false
        });
        self.subscriptions.clear();
        let empty = EntityState::default();
        for sub in ended {
            empty.end(&sub, Some(DISABLED_REASON), now);
        }
    }

    /// Replace the dialogs reported by `session_id` with `dialogs` and notify
    /// the watchers of every entity whose dialogs changed.
    ///
    /// Dialogs that disappeared, or are reported as terminated, are sent once
    /// with state `terminated` and then forgotten.
    pub fn update_session(&self, session_id: &str, dialogs: Vec<LegDialog>) {
        if !self.is_enabled() {
            return;
        }
        let now = Instant::now();
        let previous = self
            .sessions
            .remove(session_id)
            .map(|(_, reported)| reported)
            .unwrap_or_default();
        if previous.is_empty() && dialogs.is_empty() {
            return;
        }

        // Per entity: the dialog ids this session reported before, and now.
        let mut by_entity: BTreeMap<String, (Vec<String>, Vec<LegDialog>)> = BTreeMap::new();
        for (entity, id) in previous {
            by_entity.entry(entity).or_default().0.push(id);
        }
        for dialog in dialogs {
            by_entity
                .entry(dialog.entity.clone())
                .or_default()
                .1
                .push(dialog);
        }

        let mut reported = Vec::new();
        for (entity, (old_ids, new)) in by_entity {
            self.update_entity(session_id, &entity, old_ids, new, now, &mut reported);
        }
        if !reported.is_empty() {
            self.sessions.insert(session_id.to_string(), reported);
        }
        // Raced with switching the package off: drop what was just stored.
        if !self.is_enabled() {
            self.clear();
        }
    }

    fn update_entity(
        &self,
        session_id: &str,
        entity: &str,
        old_ids: Vec<String>,
        new: Vec<LegDialog>,
        now: Instant,
        reported: &mut Vec<(String, String)>,
    ) {
        let mut state = self.entities.entry(entity.to_string()).or_default();
        let mut old: HashMap<String, TrackedDialog> = old_ids
            .into_iter()
            .filter_map(|id| {
                let tracked = state
                    .dialogs
                    .remove(&(id.clone(), session_id.to_string()))?;
                Some((id, tracked))
            })
            .collect();

        let mut changed = false;
        let mut ended = Vec::new();
        for dialog in new {
            let created = match old.remove(&dialog.id) {
                Some(previous) => {
                    changed |= previous.dialog != dialog;
                    previous.created
                }
                None => {
                    changed = true;
                    now
                }
            };
            let tracked = TrackedDialog { dialog, created };
            if tracked.dialog.state == DialogInfoState::Terminated {
                ended.push(tracked.entry(now));
            } else {
                reported.push((entity.to_string(), tracked.dialog.id.clone()));
                state
                    .dialogs
                    .insert((tracked.dialog.id.clone(), session_id.to_string()), tracked);
            }
        }
        for (_, gone) in old {
            changed = true;
            let mut entry = gone.entry(now);
            entry.dialog.state = DialogInfoState::Terminated;
            ended.push(entry);
        }

        if changed && !state.subscribers.is_empty() {
            let mut entries = state.live_entries(now);
            entries.extend(ended);
            for id in state.fan_out(entries, now) {
                self.subscriptions.remove(&id);
            }
        }
        let idle = state.is_idle();
        drop(state);
        if idle {
            self.entities.remove_if(entity, |_, state| state.is_idle());
        }
    }

    /// Report every dialog of `session_id` as terminated.
    pub fn end_session(&self, session_id: &str) {
        self.update_session(session_id, Vec::new());
    }

    /// Current dialogs of `entity` (full state).
    pub fn dialogs_of(&self, entity: &str) -> Vec<DialogInfoEntry> {
        self.entities
            .get(entity)
            .map(|state| state.live_entries(Instant::now()))
            .unwrap_or_default()
    }

    /// Register a subscription and queue its initial full-state document.
    ///
    /// A known dialog id refreshes the existing subscription (keeping its
    /// queue, so NOTIFY versions stay consecutive) and `sub.queue` is
    /// dropped. Returns the dialog ids of older subscriptions from the same
    /// watcher that this one replaces.
    pub fn add_subscriber(&self, entity: &str, sub: DialogSubscriber) -> Vec<DialogId> {
        let now = Instant::now();
        let mut state = self.entities.entry(entity.to_string()).or_default();
        let dialogs = state.live_entries(now);

        if let Some(existing) = state
            .subscribers
            .iter_mut()
            .find(|s| s.dialog_id == sub.dialog_id)
        {
            existing.expires = sub.expires;
            let _ = existing.queue.send(DialogNotify {
                dialogs,
                expires_left: Some(existing.expires_left(now)),
                terminate_reason: None,
            });
            return Vec::new();
        }

        let watcher = watcher_key(&sub.aor);
        let mut replaced = Vec::new();
        state.subscribers.retain(|s| {
            if watcher_key(&s.aor) == watcher {
                replaced.push(s.dialog_id.clone());
                false
            } else {
                true
            }
        });
        for id in &replaced {
            self.subscriptions.remove(id);
        }
        let _ = sub.queue.send(DialogNotify {
            dialogs,
            expires_left: Some(sub.expires_left(now)),
            terminate_reason: None,
        });
        let dialog_id = sub.dialog_id.clone();
        self.subscriptions
            .insert(dialog_id.clone(), entity.to_string());
        state.subscribers.push(sub);
        drop(state);
        // Raced with switching the package off: end it right away.
        if !self.is_enabled() {
            self.unsubscribe(&dialog_id, Some(DISABLED_REASON));
        }
        replaced
    }

    /// Whether `dialog_id` belongs to a live dialog-event subscription.
    pub fn has_subscription(&self, dialog_id: &DialogId) -> bool {
        self.subscriptions.contains_key(dialog_id)
    }

    /// Remove the subscription `dialog_id` from its entity.
    fn take(&self, dialog_id: &DialogId) -> Option<(String, DialogSubscriber)> {
        let (_, entity) = self.subscriptions.remove(dialog_id)?;
        let mut state = self.entities.get_mut(&entity)?;
        let index = state
            .subscribers
            .iter()
            .position(|s| &s.dialog_id == dialog_id)?;
        let sub = state.subscribers.remove(index);
        Some((entity, sub))
    }

    fn drop_if_idle(&self, entity: &str) {
        self.entities.remove_if(entity, |_, state| state.is_idle());
    }

    /// End a subscription: queue a final `terminated` NOTIFY and drop it.
    /// Returns true if it existed.
    pub fn unsubscribe(&self, dialog_id: &DialogId, reason: Option<&'static str>) -> bool {
        let Some((entity, sub)) = self.take(dialog_id) else {
            return false;
        };
        if let Some(state) = self.entities.get(&entity) {
            state.end(&sub, reason, Instant::now());
        }
        self.drop_if_idle(&entity);
        true
    }

    /// End every subscription of the watcher `aor` to `entity` with a final
    /// `terminated` NOTIFY (an out-of-dialog `Expires: 0`). Returns how many
    /// ended.
    pub fn unsubscribe_watcher(&self, entity: &str, aor: &rsipstack::sip::Uri) -> usize {
        let now = Instant::now();
        let watcher = watcher_key(aor);
        let Some(mut state) = self.entities.get_mut(entity) else {
            return 0;
        };
        let (ended, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut state.subscribers)
            .into_iter()
            .partition(|s| watcher_key(&s.aor) == watcher);
        state.subscribers = kept;
        for sub in &ended {
            state.end(sub, None, now);
            self.subscriptions.remove(&sub.dialog_id);
        }
        drop(state);
        self.drop_if_idle(entity);
        ended.len()
    }

    /// Drop a subscription without a final NOTIFY (its dialog is gone).
    pub fn remove_subscriber_by_dialog(&self, dialog_id: &DialogId) -> bool {
        let Some((entity, _)) = self.take(dialog_id) else {
            return false;
        };
        self.drop_if_idle(&entity);
        true
    }

    /// Drop every subscription of the watcher `user` (it went offline).
    pub fn remove_subscribers_for_watcher(&self, user: &str) -> Vec<DialogId> {
        let user = user.trim().to_ascii_lowercase();
        if user.is_empty() {
            return Vec::new();
        }
        let mut removed = Vec::new();
        self.entities.retain(|_, state| {
            state.subscribers.retain(|s| {
                let matches = s
                    .aor
                    .user()
                    .map(|u| u.eq_ignore_ascii_case(&user))
                    .unwrap_or(false);
                if matches {
                    removed.push(s.dialog_id.clone());
                }
                !matches
            });
            !state.is_idle()
        });
        for id in &removed {
            self.subscriptions.remove(id);
        }
        removed
    }

    /// End expired subscriptions with a final `terminated;reason=timeout`
    /// NOTIFY (RFC 6665 §4.2.2).
    pub fn cleanup_expired(&self) -> usize {
        let now = Instant::now();
        let mut expired = Vec::new();
        self.entities.retain(|_, state| {
            let (ended, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut state.subscribers)
                .into_iter()
                .partition(|s| s.expires <= now);
            state.subscribers = kept;
            for sub in &ended {
                state.end(sub, Some("timeout"), now);
            }
            expired.extend(ended.into_iter().map(|s| s.dialog_id));
            !state.is_idle()
        });
        for id in &expired {
            self.subscriptions.remove(id);
        }
        expired.len()
    }

    pub fn subscribers_len(&self) -> usize {
        self.subscriptions.len()
    }

    pub fn tracked_sessions_len(&self) -> usize {
        self.sessions.len()
    }
}

fn watcher_key(uri: &rsipstack::sip::Uri) -> String {
    format!(
        "{}@{}",
        uri.user().unwrap_or_default().to_ascii_lowercase(),
        uri.host().to_string().to_ascii_lowercase()
    )
}

/// Normalize a user reference — a bare user, a SIP/tel URI or a name-addr
/// such as `"Bob" <sip:1002@pbx;transport=udp>` — to the key dialogs and
/// subscriptions are matched by: the lowercase user part.
pub fn normalize_entity(value: &str) -> Option<String> {
    let mut s = value.trim();
    if let (Some(start), Some(end)) = (s.find('<'), s.rfind('>')) {
        if start < end {
            s = &s[start + 1..end];
        }
    }
    for scheme in ["sips:", "sip:", "tel:"] {
        if s.len() >= scheme.len() && s[..scheme.len()].eq_ignore_ascii_case(scheme) {
            s = &s[scheme.len()..];
            break;
        }
    }
    let user = s.split('@').next().unwrap_or_default();
    let user = user.split([';', '?']).next().unwrap_or_default().trim();
    (!user.is_empty()).then(|| user.to_ascii_lowercase())
}

/// The URI of a user reference for an `<identity>` element: the addr-spec
/// of a name-addr, or the value itself when it is already a SIP/tel URI.
/// Bare numbers yield `None` (they are no URI).
pub fn identity_uri(value: &str) -> Option<String> {
    let mut s = value.trim();
    if let (Some(start), Some(end)) = (s.find('<'), s.rfind('>')) {
        if start < end {
            s = &s[start + 1..end];
        }
    }
    let lower = s.to_ascii_lowercase();
    let is_uri = ["sip:", "sips:", "tel:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme) && lower.len() > scheme.len());
    is_uri.then(|| s.to_string())
}

/// Build an RFC 4235 dialog-info document with `state="full"`.
pub fn build_dialog_info_body(
    entity_uri: &str,
    version: u32,
    dialogs: &[DialogInfoEntry],
) -> String {
    let mut xml = String::with_capacity(256 + dialogs.len() * 320);
    let _ = write!(
        xml,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<dialog-info xmlns=\"{}\" version=\"{}\" state=\"full\" entity=\"{}\">\n",
        DIALOG_INFO_NAMESPACE,
        version,
        escape_xml(entity_uri)
    );
    for entry in dialogs {
        let dialog = &entry.dialog;
        let _ = write!(xml, "  <dialog id=\"{}\"", escape_xml(&dialog.id));
        // RFC 4235 §4.1.1: call-id, local-tag and remote-tag go together;
        // the remote tag is unknown until the far end answered.
        if let (Some(call_id), Some(local_tag)) = (&dialog.call_id, &dialog.local_tag) {
            let _ = write!(
                xml,
                " call-id=\"{}\" local-tag=\"{}\"",
                escape_xml(call_id),
                escape_xml(local_tag)
            );
            if let Some(remote_tag) = &dialog.remote_tag {
                let _ = write!(xml, " remote-tag=\"{}\"", escape_xml(remote_tag));
            }
        }
        let _ = write!(
            xml,
            " direction=\"{}\">\n    <state>{}</state>\n",
            dialog.direction.as_str(),
            dialog.state.as_str()
        );
        if dialog.state != DialogInfoState::Terminated {
            let _ = writeln!(xml, "    <duration>{}</duration>", entry.duration_secs);
        }
        if let Some(local) = &dialog.local_uri {
            let local = escape_xml(local);
            if dialog.held && dialog.state == DialogInfoState::Confirmed {
                let _ = writeln!(
                    xml,
                    "    <local><identity>{local}</identity><target uri=\"{local}\"><param pname=\"+sip.rendering\" pvalue=\"no\"/></target></local>"
                );
            } else {
                let _ = writeln!(xml, "    <local><identity>{local}</identity></local>");
            }
        }
        if let Some(remote) = &dialog.remote_uri {
            let _ = writeln!(
                xml,
                "    <remote><identity>{}</identity></remote>",
                escape_xml(remote)
            );
        }
        xml.push_str("  </dialog>\n");
    }
    xml.push_str("</dialog-info>\n");
    xml
}

fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn enabled_manager() -> DialogEventManager {
        let manager = DialogEventManager::new();
        manager.set_configured(true);
        manager.set_module_active(true);
        manager
    }

    fn leg(id: &str, entity: &str, state: DialogInfoState) -> LegDialog {
        LegDialog {
            id: id.to_string(),
            entity: entity.to_string(),
            direction: DialogDirection::Recipient,
            state,
            call_id: Some(format!("call-{id}")),
            local_tag: Some("ua-tag".to_string()),
            remote_tag: Some("pbx-tag".to_string()),
            local_uri: Some(format!("sip:{entity}@pbx.test")),
            remote_uri: Some("sip:1001@pbx.test".to_string()),
            held: false,
        }
    }

    fn subscriber(
        watcher: &str,
        call_id: &str,
    ) -> (DialogSubscriber, mpsc::UnboundedReceiver<DialogNotify>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let sub = DialogSubscriber {
            aor: rsipstack::sip::Uri::try_from(format!("sip:{watcher}@pbx.test").as_str()).unwrap(),
            dialog_id: DialogId {
                call_id: call_id.to_string(),
                local_tag: "l".to_string(),
                remote_tag: "r".to_string(),
            },
            expires: Instant::now() + Duration::from_secs(600),
            queue: tx,
        };
        (sub, rx)
    }

    fn states(notify: &DialogNotify) -> Vec<(&str, DialogInfoState)> {
        notify
            .dialogs
            .iter()
            .map(|e| (e.dialog.id.as_str(), e.dialog.state))
            .collect()
    }

    #[test]
    fn dnd_shows_busy_only_with_dnd_action_busy() {
        let manager = enabled_manager();
        let (sub, mut rx) = subscriber("1001", "w1");
        manager.add_subscriber("1002", sub);
        assert!(rx.try_recv().unwrap().dialogs.is_empty());

        // dnd_action = "ignore": the phone rings, so nothing is reported.
        manager.report_dnd("1002", true);
        assert!(rx.try_recv().is_err());
        assert!(manager.dialogs_of("1002").is_empty());

        manager.set_dnd_busy(true);
        manager.report_dnd("sip:1002@pbx.test", true);
        let notify = rx.try_recv().unwrap();
        assert_eq!(states(&notify), vec![("dnd", DialogInfoState::Confirmed)]);
        let body = build_dialog_info_body("sip:1002@pbx.test", 1, &notify.dialogs);
        assert!(body.contains("<state>confirmed</state>"));
        assert!(!body.contains("call-id="));

        manager.report_dnd("1002", false);
        let notify = rx.try_recv().unwrap();
        assert_eq!(states(&notify), vec![("dnd", DialogInfoState::Terminated)]);
        assert!(manager.dialogs_of("1002").is_empty());
    }

    #[test]
    fn dnd_dialog_sits_next_to_real_calls_and_ends_with_the_setting() {
        let manager = enabled_manager();
        manager.set_dnd_busy(true);
        manager.report_dnd("1002", true);
        manager.update_session("s1", vec![leg("d1", "1002", DialogInfoState::Confirmed)]);
        let ids: Vec<String> = manager
            .dialogs_of("1002")
            .into_iter()
            .map(|e| e.dialog.id)
            .collect();
        assert_eq!(ids, vec!["d1".to_string(), "dnd".to_string()]);

        manager.set_dnd_busy(false);
        let ids: Vec<String> = manager
            .dialogs_of("1002")
            .into_iter()
            .map(|e| e.dialog.id)
            .collect();
        assert_eq!(ids, vec!["d1".to_string()]);
    }

    #[test]
    fn normalize_entity_accepts_uris_and_name_addrs() {
        assert_eq!(normalize_entity("1002").as_deref(), Some("1002"));
        assert_eq!(normalize_entity("sip:1002@pbx").as_deref(), Some("1002"));
        assert_eq!(normalize_entity("SIPS:Bob@pbx").as_deref(), Some("bob"));
        assert_eq!(
            normalize_entity("\"Bob\" <sip:1002@pbx;transport=udp>").as_deref(),
            Some("1002")
        );
        assert_eq!(
            normalize_entity("tel:+4930123;phone-context=x").as_deref(),
            Some("+4930123")
        );
        assert_eq!(normalize_entity("sip:@pbx"), None);
        assert_eq!(normalize_entity(""), None);
    }

    #[test]
    fn identity_uri_extracts_uris_only() {
        assert_eq!(
            identity_uri("\"Bob\" <sip:1002@pbx>").as_deref(),
            Some("sip:1002@pbx")
        );
        assert_eq!(
            identity_uri("sip:1002@pbx").as_deref(),
            Some("sip:1002@pbx")
        );
        assert_eq!(
            identity_uri("tel:+4930123").as_deref(),
            Some("tel:+4930123")
        );
        assert_eq!(identity_uri("1002"), None);
        assert_eq!(identity_uri("sip:"), None);
    }

    #[test]
    fn initial_notify_carries_current_dialogs() {
        let manager = enabled_manager();
        manager.update_session("s1", vec![leg("d1", "1002", DialogInfoState::Early)]);

        let (sub, mut rx) = subscriber("2000", "sub-1");
        assert!(manager.add_subscriber("1002", sub).is_empty());

        let notify = rx.try_recv().expect("initial notify");
        assert_eq!(states(&notify), vec![("d1", DialogInfoState::Early)]);
        assert!(!notify.is_final());
    }

    #[test]
    fn state_changes_are_pushed_in_order_and_termination_is_reported_once() {
        let manager = enabled_manager();
        let (sub, mut rx) = subscriber("2000", "sub-1");
        manager.add_subscriber("1002", sub);
        assert!(rx.try_recv().unwrap().dialogs.is_empty());

        manager.update_session("s1", vec![leg("d1", "1002", DialogInfoState::Trying)]);
        manager.update_session("s1", vec![leg("d1", "1002", DialogInfoState::Early)]);
        // Unchanged report: no NOTIFY.
        manager.update_session("s1", vec![leg("d1", "1002", DialogInfoState::Early)]);
        manager.update_session("s1", vec![leg("d1", "1002", DialogInfoState::Confirmed)]);
        manager.end_session("s1");

        let seen: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|n| states(&n).into_iter().map(|(_, s)| s).collect::<Vec<_>>())
            .collect();
        assert_eq!(
            seen,
            vec![
                vec![DialogInfoState::Trying],
                vec![DialogInfoState::Early],
                vec![DialogInfoState::Confirmed],
                vec![DialogInfoState::Terminated],
            ]
        );
        assert!(manager.dialogs_of("1002").is_empty());
        assert_eq!(manager.tracked_sessions_len(), 0);
    }

    #[test]
    fn only_watchers_of_the_changed_entity_are_notified() {
        let manager = enabled_manager();
        let (sub_a, mut rx_a) = subscriber("2000", "sub-a");
        let (sub_b, mut rx_b) = subscriber("2001", "sub-b");
        manager.add_subscriber("1001", sub_a);
        manager.add_subscriber("1002", sub_b);
        rx_a.try_recv().unwrap();
        rx_b.try_recv().unwrap();

        let mut caller = leg("caller", "1001", DialogInfoState::Proceeding);
        caller.direction = DialogDirection::Initiator;
        manager.update_session(
            "s1",
            vec![
                caller.clone(),
                leg("callee", "1002", DialogInfoState::Trying),
            ],
        );
        assert_eq!(
            states(&rx_a.try_recv().unwrap()),
            vec![("caller", DialogInfoState::Proceeding)]
        );
        assert_eq!(
            states(&rx_b.try_recv().unwrap()),
            vec![("callee", DialogInfoState::Trying)]
        );

        // Only the callee leg changes.
        manager.update_session(
            "s1",
            vec![caller, leg("callee", "1002", DialogInfoState::Early)],
        );
        assert!(rx_a.try_recv().is_err());
        assert_eq!(
            states(&rx_b.try_recv().unwrap()),
            vec![("callee", DialogInfoState::Early)]
        );
    }

    #[test]
    fn a_dropped_leg_is_reported_terminated_next_to_live_dialogs() {
        let manager = enabled_manager();
        manager.update_session(
            "s1",
            vec![
                leg("fork-0", "1002", DialogInfoState::Early),
                leg("fork-1", "1002", DialogInfoState::Early),
            ],
        );
        let (sub, mut rx) = subscriber("2000", "sub-1");
        manager.add_subscriber("1002", sub);
        rx.try_recv().unwrap();

        manager.update_session(
            "s1",
            vec![leg("fork-0", "1002", DialogInfoState::Confirmed)],
        );
        assert_eq!(
            states(&rx.try_recv().unwrap()),
            vec![
                ("fork-0", DialogInfoState::Confirmed),
                ("fork-1", DialogInfoState::Terminated)
            ]
        );
        assert_eq!(manager.dialogs_of("1002").len(), 1);
    }

    #[test]
    fn refresh_keeps_the_queue_and_same_watcher_replaces_old_subscription() {
        let manager = enabled_manager();
        let (sub, mut rx) = subscriber("2000", "sub-1");
        manager.add_subscriber("1002", sub.clone());
        rx.try_recv().unwrap();

        // In-dialog refresh: the existing queue receives the refresh NOTIFY.
        let (refresh_tx, mut refresh_rx) = mpsc::unbounded_channel();
        let refresh = DialogSubscriber {
            queue: refresh_tx,
            ..sub.clone()
        };
        assert!(manager.add_subscriber("1002", refresh).is_empty());
        assert!(rx.try_recv().is_ok());
        assert!(refresh_rx.try_recv().is_err());
        assert_eq!(manager.subscribers_len(), 1);

        // New dialog from the same watcher replaces the old subscription.
        let (newer, _newer_rx) = subscriber("2000", "sub-2");
        let replaced = manager.add_subscriber("1002", newer);
        assert_eq!(replaced, vec![sub.dialog_id]);
        assert_eq!(manager.subscribers_len(), 1);
    }

    #[test]
    fn unsubscribe_and_expiry_send_a_final_notify() {
        let manager = enabled_manager();
        let (sub, mut rx) = subscriber("2000", "sub-1");
        let dialog_id = sub.dialog_id.clone();
        manager.add_subscriber("1002", sub);
        rx.try_recv().unwrap();

        assert!(manager.unsubscribe(&dialog_id, None));
        let last = rx.try_recv().unwrap();
        assert!(last.is_final());
        assert_eq!(last.subscription_state(), "terminated");
        assert!(!manager.unsubscribe(&dialog_id, None));

        let (mut expired, mut rx) = subscriber("2001", "sub-2");
        expired.expires = Instant::now();
        manager.add_subscriber("1002", expired);
        rx.try_recv().unwrap();
        assert_eq!(manager.cleanup_expired(), 1);
        let last = rx.try_recv().unwrap();
        assert_eq!(last.subscription_state(), "terminated;reason=timeout");
        assert_eq!(manager.subscribers_len(), 0);
    }

    #[test]
    fn unsubscribe_watcher_only_ends_that_entity() {
        let manager = enabled_manager();
        let (sub_a, mut rx_a) = subscriber("2000", "sub-a");
        let (sub_b, _rx_b) = subscriber("2000", "sub-b");
        let aor = sub_a.aor.clone();
        manager.add_subscriber("1002", sub_a);
        manager.add_subscriber("1003", sub_b);
        rx_a.try_recv().unwrap();

        assert_eq!(manager.unsubscribe_watcher("1002", &aor), 1);
        assert!(rx_a.try_recv().unwrap().is_final());
        assert_eq!(manager.subscribers_len(), 1, "the 1003 subscription stays");
    }

    #[test]
    fn watchers_whose_worker_is_gone_are_dropped() {
        let manager = enabled_manager();
        let (sub, rx) = subscriber("2000", "sub-1");
        manager.add_subscriber("1002", sub);
        drop(rx);
        manager.update_session("s1", vec![leg("d1", "1002", DialogInfoState::Trying)]);
        assert_eq!(manager.subscribers_len(), 0);
    }

    #[test]
    fn remove_subscribers_for_watcher_matches_user_part() {
        let manager = enabled_manager();
        let (sub, _rx) = subscriber("2000", "sub-1");
        let id = sub.dialog_id.clone();
        manager.add_subscriber("1002", sub);
        assert!(manager.remove_subscribers_for_watcher("9999").is_empty());
        assert_eq!(manager.remove_subscribers_for_watcher("2000"), vec![id]);
        assert_eq!(manager.subscribers_len(), 0);
    }

    #[test]
    fn disabled_package_tracks_nothing() {
        let manager = DialogEventManager::new();
        assert!(!manager.is_enabled(), "off by default");
        manager.update_session("s1", vec![leg("d1", "1002", DialogInfoState::Early)]);
        assert_eq!(manager.tracked_sessions_len(), 0);
        assert!(manager.dialogs_of("1002").is_empty());

        // Configured alone is not enough: the presence module must be loaded.
        manager.set_configured(true);
        assert!(!manager.is_enabled());
        manager.set_module_active(true);
        assert!(manager.is_enabled());
    }

    #[test]
    fn switching_the_package_off_ends_subscriptions_and_forgets_dialogs() {
        let manager = enabled_manager();
        manager.update_session("s1", vec![leg("d1", "1002", DialogInfoState::Early)]);
        let (sub, mut rx) = subscriber("2000", "sub-1");
        let dialog_id = sub.dialog_id.clone();
        manager.add_subscriber("1002", sub);
        rx.try_recv().unwrap();

        manager.set_configured(false);
        let last = rx.try_recv().expect("final notify");
        assert_eq!(last.subscription_state(), "terminated;reason=rejected");
        assert!(last.dialogs.is_empty());
        assert!(!manager.has_subscription(&dialog_id));
        assert_eq!(manager.subscribers_len(), 0);
        assert_eq!(manager.tracked_sessions_len(), 0);

        // Back on: sessions report again from scratch.
        manager.set_configured(true);
        manager.update_session("s1", vec![leg("d1", "1002", DialogInfoState::Confirmed)]);
        assert_eq!(manager.dialogs_of("1002").len(), 1);
    }

    #[test]
    fn entities_are_indexed_independently() {
        let manager = enabled_manager();
        manager.update_session(
            "s1",
            vec![
                leg("a", "1001", DialogInfoState::Confirmed),
                leg("b", "1002", DialogInfoState::Confirmed),
            ],
        );
        manager.update_session("s2", vec![leg("c", "1002", DialogInfoState::Early)]);
        let ids = |entity: &str| -> Vec<String> {
            manager
                .dialogs_of(entity)
                .into_iter()
                .map(|e| e.dialog.id)
                .collect()
        };
        assert_eq!(ids("1001"), vec!["a"]);
        assert_eq!(ids("1002"), vec!["b", "c"]);

        // A leg that now faces another user leaves its old entity.
        manager.update_session(
            "s1",
            vec![
                leg("a", "1001", DialogInfoState::Confirmed),
                leg("b", "1003", DialogInfoState::Confirmed),
            ],
        );
        assert_eq!(ids("1002"), vec!["c"]);
        assert_eq!(ids("1003"), vec!["b"]);

        manager.end_session("s1");
        manager.end_session("s2");
        assert_eq!(manager.tracked_sessions_len(), 0);
        assert!(manager.entities.is_empty(), "idle entities are dropped");
    }

    #[test]
    fn dialog_info_body_follows_rfc4235() {
        let mut confirmed = leg("d1", "1002", DialogInfoState::Confirmed);
        confirmed.remote_uri = Some("sip:a&b@pbx.test".to_string());
        let mut early = leg("d2", "1002", DialogInfoState::Early);
        early.remote_tag = None;
        let body = build_dialog_info_body(
            "sip:1002@pbx.test",
            3,
            &[
                DialogInfoEntry {
                    dialog: confirmed,
                    duration_secs: 42,
                },
                DialogInfoEntry {
                    dialog: early,
                    duration_secs: 1,
                },
            ],
        );
        assert!(body.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(body.contains(
            "<dialog-info xmlns=\"urn:ietf:params:xml:ns:dialog-info\" version=\"3\" state=\"full\" entity=\"sip:1002@pbx.test\">"
        ));
        assert!(body.contains(
            "<dialog id=\"d1\" call-id=\"call-d1\" local-tag=\"ua-tag\" remote-tag=\"pbx-tag\" direction=\"recipient\">"
        ));
        assert!(body.contains("<state>confirmed</state>"));
        assert!(body.contains("<duration>42</duration>"));
        assert!(body.contains("<remote><identity>sip:a&amp;b@pbx.test</identity></remote>"));
        assert!(body.contains(
            "<dialog id=\"d2\" call-id=\"call-d2\" local-tag=\"ua-tag\" direction=\"recipient\">"
        ));

        let empty = build_dialog_info_body("sip:1002@pbx.test", 0, &[]);
        assert!(empty.contains("version=\"0\" state=\"full\""));
        assert!(!empty.contains("<dialog "));
    }

    #[test]
    fn hold_is_pushed_and_rendered_as_sip_rendering_no() {
        let manager = enabled_manager();
        let (sub, mut rx) = subscriber("2000", "sub-1");
        manager.add_subscriber("1002", sub);
        rx.try_recv().unwrap();

        let talking = leg("d1", "1002", DialogInfoState::Confirmed);
        let held = LegDialog {
            held: true,
            ..talking.clone()
        };
        manager.update_session("s1", vec![talking.clone()]);
        manager.update_session("s1", vec![held]);
        manager.update_session("s1", vec![talking]);

        let notifies: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let held_flags: Vec<bool> = notifies.iter().map(|n| n.dialogs[0].dialog.held).collect();
        assert_eq!(
            held_flags,
            vec![false, true, false],
            "hold and resume each notify"
        );

        let held_body = build_dialog_info_body("sip:1002@pbx.test", 1, &notifies[1].dialogs);
        assert!(held_body.contains("<state>confirmed</state>"));
        assert!(held_body.contains(
            "<local><identity>sip:1002@pbx.test</identity><target uri=\"sip:1002@pbx.test\"><param pname=\"+sip.rendering\" pvalue=\"no\"/></target></local>"
        ));
        let resumed_body = build_dialog_info_body("sip:1002@pbx.test", 2, &notifies[2].dialogs);
        assert!(!resumed_body.contains("+sip.rendering"));
    }

    #[test]
    fn dialog_info_body_is_well_formed_xml() {
        let body = build_dialog_info_body(
            "sip:1002@pbx.test",
            1,
            &[
                DialogInfoEntry {
                    dialog: leg("d1", "1002", DialogInfoState::Early),
                    duration_secs: 5,
                },
                DialogInfoEntry {
                    dialog: LegDialog {
                        held: true,
                        ..leg("d2", "1002", DialogInfoState::Confirmed)
                    },
                    duration_secs: 9,
                },
            ],
        );
        let mut reader = quick_xml::Reader::from_str(&body);
        loop {
            match reader.read_event() {
                Ok(quick_xml::events::Event::Eof) => break,
                Ok(_) => {}
                Err(e) => panic!("malformed dialog-info: {e}\n{body}"),
            }
        }
    }
}