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

use parking_lot::Mutex;
use rsipstack::dialog::DialogId;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::time::Instant;
use tokio::sync::mpsc;

/// Event package name (`Event:` / `Allow-Events:` header value).
pub const DIALOG_EVENT_PACKAGE: &str = "dialog";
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

#[derive(Default)]
struct Inner {
    /// Live dialogs keyed by call session id.
    sessions: HashMap<String, Vec<TrackedDialog>>,
    /// Subscriptions keyed by watched entity.
    subscribers: HashMap<String, Vec<DialogSubscriber>>,
}

impl Inner {
    fn live_entries(&self, entity: &str, now: Instant) -> Vec<DialogInfoEntry> {
        let mut entries: Vec<DialogInfoEntry> = self
            .sessions
            .values()
            .flatten()
            .filter(|tracked| tracked.dialog.entity == entity)
            .map(|tracked| tracked.entry(now))
            .collect();
        entries.sort_by(|a, b| a.dialog.id.cmp(&b.dialog.id));
        entries
    }

    /// Queue a document for every subscriber of `entity`, dropping the ones
    /// whose worker is gone.
    fn fan_out(&mut self, entity: &str, dialogs: Vec<DialogInfoEntry>, now: Instant) {
        let Some(subs) = self.subscribers.get_mut(entity) else {
            return;
        };
        subs.retain(|sub| {
            sub.queue
                .send(DialogNotify {
                    dialogs: dialogs.clone(),
                    expires_left: Some(sub.expires_left(now)),
                    terminate_reason: None,
                })
                .is_ok()
        });
        if subs.is_empty() {
            self.subscribers.remove(entity);
        }
    }
}

/// State store of the dialog event package.
#[derive(Default)]
pub struct DialogEventManager {
    inner: Mutex<Inner>,
}

impl DialogEventManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the dialogs reported by `session_id` with `dialogs` and notify
    /// the watchers of every entity whose dialogs changed.
    ///
    /// Dialogs that disappeared, or are reported as terminated, are sent once
    /// with state `terminated` and then forgotten.
    pub fn update_session(&self, session_id: &str, dialogs: Vec<LegDialog>) {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        let previous = inner.sessions.remove(session_id).unwrap_or_default();
        if previous.is_empty() && dialogs.is_empty() {
            return;
        }

        let mut changed: BTreeSet<String> = BTreeSet::new();
        let mut ended: Vec<DialogInfoEntry> = Vec::new();
        let mut previous: HashMap<String, TrackedDialog> = previous
            .into_iter()
            .map(|tracked| (tracked.dialog.id.clone(), tracked))
            .collect();

        let mut live = Vec::with_capacity(dialogs.len());
        for dialog in dialogs {
            let created = match previous.remove(&dialog.id) {
                Some(old) => {
                    if old.dialog != dialog {
                        changed.insert(dialog.entity.clone());
                        if old.dialog.entity != dialog.entity {
                            changed.insert(old.dialog.entity.clone());
                        }
                    }
                    old.created
                }
                None => {
                    changed.insert(dialog.entity.clone());
                    now
                }
            };
            let tracked = TrackedDialog { dialog, created };
            if tracked.dialog.state == DialogInfoState::Terminated {
                ended.push(tracked.entry(now));
            } else {
                live.push(tracked);
            }
        }
        for (_, gone) in previous {
            changed.insert(gone.dialog.entity.clone());
            let mut entry = gone.entry(now);
            entry.dialog.state = DialogInfoState::Terminated;
            ended.push(entry);
        }

        if !live.is_empty() {
            inner.sessions.insert(session_id.to_string(), live);
        }
        for entity in changed {
            if !inner.subscribers.contains_key(&entity) {
                continue;
            }
            let mut entries = inner.live_entries(&entity, now);
            entries.extend(
                ended
                    .iter()
                    .filter(|entry| entry.dialog.entity == entity)
                    .cloned(),
            );
            inner.fan_out(&entity, entries, now);
        }
    }

    /// Report every dialog of `session_id` as terminated.
    pub fn end_session(&self, session_id: &str) {
        self.update_session(session_id, Vec::new());
    }

    /// Current dialogs of `entity` (full state).
    pub fn dialogs_of(&self, entity: &str) -> Vec<DialogInfoEntry> {
        self.inner.lock().live_entries(entity, Instant::now())
    }

    /// Register a subscription and queue its initial full-state document.
    ///
    /// A known dialog id refreshes the existing subscription (keeping its
    /// queue, so NOTIFY versions stay consecutive) and `sub.queue` is
    /// dropped. Returns the dialog ids of older subscriptions from the same
    /// watcher that this one replaces.
    pub fn add_subscriber(&self, entity: &str, sub: DialogSubscriber) -> Vec<DialogId> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        let dialogs = inner.live_entries(entity, now);
        let watcher = watcher_key(&sub.aor);
        let subs = inner.subscribers.entry(entity.to_string()).or_default();

        if let Some(existing) = subs.iter_mut().find(|s| s.dialog_id == sub.dialog_id) {
            existing.expires = sub.expires;
            let _ = existing.queue.send(DialogNotify {
                dialogs,
                expires_left: Some(existing.expires_left(now)),
                terminate_reason: None,
            });
            return Vec::new();
        }

        let mut replaced = Vec::new();
        subs.retain(|s| {
            if watcher_key(&s.aor) == watcher {
                replaced.push(s.dialog_id.clone());
                false
            } else {
                true
            }
        });
        let _ = sub.queue.send(DialogNotify {
            dialogs,
            expires_left: Some(sub.expires_left(now)),
            terminate_reason: None,
        });
        subs.push(sub);
        replaced
    }

    /// Whether `dialog_id` belongs to a live dialog-event subscription.
    pub fn has_subscription(&self, dialog_id: &DialogId) -> bool {
        self.inner
            .lock()
            .subscribers
            .values()
            .flatten()
            .any(|s| &s.dialog_id == dialog_id)
    }

    /// End a subscription: queue a final `terminated` NOTIFY and drop it.
    /// Returns true if it existed.
    pub fn unsubscribe(&self, dialog_id: &DialogId, reason: Option<&'static str>) -> bool {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        let Some((entity, sub)) = take_subscriber(&mut *inner, |_, s| &s.dialog_id == dialog_id)
            .into_iter()
            .next()
        else {
            return false;
        };
        let dialogs = inner.live_entries(&entity, now);
        let _ = sub.queue.send(DialogNotify {
            dialogs,
            expires_left: None,
            terminate_reason: reason,
        });
        true
    }

    /// End every subscription of the watcher `aor` to `entity` with a final
    /// `terminated` NOTIFY (an out-of-dialog `Expires: 0`). Returns how many
    /// ended.
    pub fn unsubscribe_watcher(&self, entity: &str, aor: &rsipstack::sip::Uri) -> usize {
        let now = Instant::now();
        let watcher = watcher_key(aor);
        let mut inner = self.inner.lock();
        let ended = take_subscriber(&mut *inner, |sub_entity, s| {
            sub_entity == entity && watcher_key(&s.aor) == watcher
        });
        let count = ended.len();
        for (sub_entity, sub) in ended {
            let dialogs = inner.live_entries(&sub_entity, now);
            let _ = sub.queue.send(DialogNotify {
                dialogs,
                expires_left: None,
                terminate_reason: None,
            });
        }
        count
    }

    /// Drop a subscription without a final NOTIFY (its dialog is gone).
    pub fn remove_subscriber_by_dialog(&self, dialog_id: &DialogId) -> bool {
        let mut inner = self.inner.lock();
        !take_subscriber(&mut *inner, |_, s| &s.dialog_id == dialog_id).is_empty()
    }

    /// Drop every subscription of the watcher `user` (it went offline).
    pub fn remove_subscribers_for_watcher(&self, user: &str) -> Vec<DialogId> {
        let user = user.trim().to_ascii_lowercase();
        if user.is_empty() {
            return Vec::new();
        }
        let mut inner = self.inner.lock();
        take_subscriber(&mut *inner, |_, s| {
            s.aor
                .user()
                .map(|u| u.eq_ignore_ascii_case(&user))
                .unwrap_or(false)
        })
        .into_iter()
        .map(|(_, sub)| sub.dialog_id)
        .collect()
    }

    /// End expired subscriptions with a final `terminated;reason=timeout`
    /// NOTIFY (RFC 6665 §4.2.2).
    pub fn cleanup_expired(&self) -> usize {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        let expired = take_subscriber(&mut *inner, |_, s| s.expires <= now);
        let count = expired.len();
        for (entity, sub) in expired {
            let dialogs = inner.live_entries(&entity, now);
            let _ = sub.queue.send(DialogNotify {
                dialogs,
                expires_left: None,
                terminate_reason: Some("timeout"),
            });
        }
        count
    }

    pub fn subscribers_len(&self) -> usize {
        self.inner.lock().subscribers.values().map(Vec::len).sum()
    }

    pub fn tracked_sessions_len(&self) -> usize {
        self.inner.lock().sessions.len()
    }
}

fn take_subscriber(
    inner: &mut Inner,
    mut matches: impl FnMut(&str, &DialogSubscriber) -> bool,
) -> Vec<(String, DialogSubscriber)> {
    let mut taken = Vec::new();
    inner.subscribers.retain(|entity, subs| {
        let mut kept = Vec::with_capacity(subs.len());
        for sub in subs.drain(..) {
            if matches(entity, &sub) {
                taken.push((entity.clone(), sub));
            } else {
                kept.push(sub);
            }
        }
        *subs = kept;
        !subs.is_empty()
    });
    taken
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
pub fn build_dialog_info_body(entity_uri: &str, version: u32, dialogs: &[DialogInfoEntry]) -> String {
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
            aor: rsipstack::sip::Uri::try_from(format!("sip:{watcher}@pbx.test").as_str())
                .unwrap(),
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
    fn normalize_entity_accepts_uris_and_name_addrs() {
        assert_eq!(normalize_entity("1002").as_deref(), Some("1002"));
        assert_eq!(normalize_entity("sip:1002@pbx").as_deref(), Some("1002"));
        assert_eq!(normalize_entity("SIPS:Bob@pbx").as_deref(), Some("bob"));
        assert_eq!(
            normalize_entity("\"Bob\" <sip:1002@pbx;transport=udp>").as_deref(),
            Some("1002")
        );
        assert_eq!(normalize_entity("tel:+4930123;phone-context=x").as_deref(), Some("+4930123"));
        assert_eq!(normalize_entity("sip:@pbx"), None);
        assert_eq!(normalize_entity(""), None);
    }

    #[test]
    fn identity_uri_extracts_uris_only() {
        assert_eq!(
            identity_uri("\"Bob\" <sip:1002@pbx>").as_deref(),
            Some("sip:1002@pbx")
        );
        assert_eq!(identity_uri("sip:1002@pbx").as_deref(), Some("sip:1002@pbx"));
        assert_eq!(identity_uri("tel:+4930123").as_deref(), Some("tel:+4930123"));
        assert_eq!(identity_uri("1002"), None);
        assert_eq!(identity_uri("sip:"), None);
    }

    #[test]
    fn initial_notify_carries_current_dialogs() {
        let manager = DialogEventManager::new();
        manager.update_session("s1", vec![leg("d1", "1002", DialogInfoState::Early)]);

        let (sub, mut rx) = subscriber("2000", "sub-1");
        assert!(manager.add_subscriber("1002", sub).is_empty());

        let notify = rx.try_recv().expect("initial notify");
        assert_eq!(states(&notify), vec![("d1", DialogInfoState::Early)]);
        assert!(!notify.is_final());
    }

    #[test]
    fn state_changes_are_pushed_in_order_and_termination_is_reported_once() {
        let manager = DialogEventManager::new();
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
        let manager = DialogEventManager::new();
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
            vec![caller.clone(), leg("callee", "1002", DialogInfoState::Trying)],
        );
        assert_eq!(states(&rx_a.try_recv().unwrap()), vec![("caller", DialogInfoState::Proceeding)]);
        assert_eq!(states(&rx_b.try_recv().unwrap()), vec![("callee", DialogInfoState::Trying)]);

        // Only the callee leg changes.
        manager.update_session(
            "s1",
            vec![caller, leg("callee", "1002", DialogInfoState::Early)],
        );
        assert!(rx_a.try_recv().is_err());
        assert_eq!(states(&rx_b.try_recv().unwrap()), vec![("callee", DialogInfoState::Early)]);
    }

    #[test]
    fn a_dropped_leg_is_reported_terminated_next_to_live_dialogs() {
        let manager = DialogEventManager::new();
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

        manager.update_session("s1", vec![leg("fork-0", "1002", DialogInfoState::Confirmed)]);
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
        let manager = DialogEventManager::new();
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
        let manager = DialogEventManager::new();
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
        let manager = DialogEventManager::new();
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
        let manager = DialogEventManager::new();
        let (sub, rx) = subscriber("2000", "sub-1");
        manager.add_subscriber("1002", sub);
        drop(rx);
        manager.update_session("s1", vec![leg("d1", "1002", DialogInfoState::Trying)]);
        assert_eq!(manager.subscribers_len(), 0);
    }

    #[test]
    fn remove_subscribers_for_watcher_matches_user_part() {
        let manager = DialogEventManager::new();
        let (sub, _rx) = subscriber("2000", "sub-1");
        let id = sub.dialog_id.clone();
        manager.add_subscriber("1002", sub);
        assert!(manager.remove_subscribers_for_watcher("9999").is_empty());
        assert_eq!(manager.remove_subscribers_for_watcher("2000"), vec![id]);
        assert_eq!(manager.subscribers_len(), 0);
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
        let manager = DialogEventManager::new();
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
        assert_eq!(held_flags, vec![false, true, false], "hold and resume each notify");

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
