use super::server::SipServerInner;
use crate::call::{TransactionCookie, cookie::AuthenticatedSipUser, sip::send_pager_to_location};
use anyhow::Result;
use quick_xml::{Reader, events::Event};
use rsipstack::sip::{Header, Method, StatusCode, Uri};
use rsipstack::sip::prelude::HeadersExt;
use rsipstack::dialog::invitation::InviteOption;
use rsipstack::transaction::transaction::Transaction;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

const MAX_MEMBERS: usize = 16;
const MAX_ROOMS: usize = 128;
const MAX_TEXT: usize = 4096;
const MAX_INVITE_BODY: usize = 32768;
const MAX_STORE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ROOM_MESSAGES: usize = 32;
const MAX_DEVICE_RECEIPTS: usize = 64;
const RESOURCE_LIST: &str = "application/resource-lists+xml";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Room {
    uri: String,
    members: BTreeSet<String>,
    subject: String,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default = "initial_version")]
    version: u64,
    #[serde(default)]
    messages: Vec<RoomMessage>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct RoomMessage {
    id: String,
    body: String,
    recipients: BTreeSet<String>,
    delivered: BTreeSet<String>,
}

fn initial_version() -> u64 { 1 }

static ROOM_UPDATES: LazyLock<tokio::sync::broadcast::Sender<String>> =
    LazyLock::new(|| tokio::sync::broadcast::channel(64).0);
static DELIVERY_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static FACTORY: LazyLock<Option<Uri>> = LazyLock::new(|| {
    std::env::var("RUSTPBX_TEXT_CONFERENCE_FACTORY").ok()?.parse().ok()
});
static STORE_PATH: LazyLock<Option<PathBuf>> =
    LazyLock::new(|| std::env::var_os("RUSTPBX_TEXT_ROOMS_FILE").map(PathBuf::from));
static ROOMS: LazyLock<Result<Mutex<HashMap<String, Room>>>> = LazyLock::new(|| {
    let loaded = match STORE_PATH.as_deref() {
        Some(path) => load_rooms(path),
        None => Ok(HashMap::new()),
    };
    if let Err(error) = &loaded {
        tracing::error!(%error, "Could not load text conference rooms");
    }
    loaded.map(Mutex::new)
});

fn load_rooms(path: &Path) -> Result<HashMap<String, Room>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_STORE_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= MAX_STORE_BYTES, "room store exceeds size limit");
    let rooms: HashMap<String, Room> = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(rooms.len() <= MAX_ROOMS, "room store exceeds room limit");
    Ok(rooms)
}

fn save_rooms(path: &Path, rooms: &HashMap<String, Room>) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    let encoded = serde_json::to_vec(rooms)?;
    anyhow::ensure!(encoded.len() as u64 <= MAX_STORE_BYTES, "room store exceeds size limit");
    std::io::Write::write_all(file.as_file_mut(), &encoded)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    #[cfg(unix)]
    if let Err(error) = File::open(parent).and_then(|dir| dir.sync_all()) {
        tracing::warn!(%error, "Could not sync text conference store directory");
    }
    Ok(())
}

fn get_room(key: &str) -> Option<Room> {
    ROOMS.as_ref().ok()?.lock().unwrap().get(key).cloned()
}

fn insert_room(key: String, room: Room) -> Result<()> {
    let mut rooms = ROOMS.as_ref().map_err(|error| anyhow::anyhow!("{error}"))?.lock().unwrap();
    anyhow::ensure!(rooms.len() < MAX_ROOMS, "text conference room limit reached");
    anyhow::ensure!(!rooms.contains_key(&key), "text conference address already allocated");
    rooms.insert(key.clone(), room);
    if let Some(path) = STORE_PATH.as_deref() {
        if let Err(error) = save_rooms(path, &rooms) {
            rooms.remove(&key);
            return Err(error);
        }
    }
    Ok(())
}

fn change_member(key: &str, actor: &str, member: &str, remove: bool) -> Result<(StatusCode, Option<Room>)> {
    let mut rooms = ROOMS.as_ref().map_err(|error| anyhow::anyhow!("{error}"))?.lock().unwrap();
    let Some(current) = rooms.get(key) else {
        return Ok((StatusCode::NotFound, None));
    };
    if current.owner.as_deref() != Some(actor) || (remove && member == actor) {
        return Ok((StatusCode::Forbidden, None));
    }
    let mut next = current.clone();
    let changed = if remove {
        next.members.remove(member)
    } else {
        next.members.insert(member.to_owned())
    };
    if !changed {
        return Ok((StatusCode::OK, None));
    }
    if next.members.len() > MAX_MEMBERS {
        return Ok((StatusCode::BadRequest, None));
    }
    if remove {
        for message in &mut next.messages {
            message.recipients.remove(member);
        }
    }
    next.version += 1;
    let previous = rooms.insert(key.to_owned(), next.clone()).unwrap();
    if let Some(path) = STORE_PATH.as_deref() {
        if let Err(error) = save_rooms(path, &rooms) {
            rooms.insert(key.to_owned(), previous);
            return Err(error);
        }
    }
    let _ = ROOM_UPDATES.send(key.to_owned());
    Ok((StatusCode::OK, Some(next)))
}

fn update_messages(key: &str, update: impl FnOnce(&mut Room)) -> Result<()> {
    let mut rooms = ROOMS.as_ref().map_err(|error| anyhow::anyhow!("{error}"))?.lock().unwrap();
    let room = rooms.get_mut(key).ok_or_else(|| anyhow::anyhow!("room no longer exists"))?;
    let previous = room.messages.clone();
    update(room);
    if let Some(path) = STORE_PATH.as_deref() {
        if let Err(error) = save_rooms(path, &rooms) {
            rooms.get_mut(key).unwrap().messages = previous;
            return Err(error);
        }
    }
    Ok(())
}

async fn queue_message(key: String, sender: String, body: String) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        update_messages(&key, |room| {
            let recipients = room.members.iter()
                .filter(|member| **member != sender && !super::message_webhook::is_bot_extension(member))
                .cloned().collect::<BTreeSet<_>>();
            if recipients.is_empty() { return; }
            if room.messages.len() >= MAX_ROOM_MESSAGES {
                room.messages.remove(0);
            }
            room.messages.push(RoomMessage {
                id: uuid::Uuid::new_v4().simple().to_string(), body, recipients, delivered: BTreeSet::new(),
            });
        })
    }).await?
}

fn deliver_pending(server: Arc<SipServerInner>, key: String, factory: &'static Uri) {
    let lock = DELIVERY_LOCKS.lock().unwrap().entry(key.clone()).or_default().clone();
    tokio::spawn(async move {
        let _guard = lock.lock().await;
        let Some(room) = get_room(&key) else { return };
        let Ok(focus) = room.uri.parse::<Uri>() else { return };
        for member in &room.members {
            let Ok(target) = user_uri(member, factory).parse::<Uri>() else { continue };
            let Ok(locations) = server.locator.lookup(&target).await else { continue };
            for location in locations {
                let device = match location.instance_id.as_deref() {
                    Some(instance) => format!("{member}|{instance}"),
                    None => format!("{member}|{}", location.aor),
                };
                let Some(current) = get_room(&key) else { return };
                let mut delivered = BTreeSet::new();
                for message in current.messages.iter().filter(|message| {
                    message.recipients.contains(member) && !message.delivered.contains(&device)
                        && message.delivered.len() < MAX_DEVICE_RECEIPTS
                }) {
                    let response = send_pager_to_location(
                        &server, &location, focus.clone(), Some(target.clone()), "message/cpim",
                        message.body.as_bytes().to_vec(), Duration::from_secs(5),
                    ).await;
                    match response {
                        Ok(Some(response)) if (200..300).contains(&response.status_code.code()) => {
                            delivered.insert(message.id.clone());
                        }
                        _ => break,
                    }
                }
                if delivered.is_empty() { continue; }
                let key = key.clone();
                let member = member.clone();
                let saved = tokio::task::spawn_blocking(move || update_messages(&key, |room| {
                    for message in &mut room.messages {
                        if delivered.contains(&message.id) && message.recipients.contains(&member) {
                            message.delivered.insert(device.clone());
                        }
                    }
                })).await;
                if !matches!(saved, Ok(Ok(()))) {
                    tracing::warn!("Could not save text conference delivery receipts");
                }
            }
        }
    });
}

fn header(request: &rsipstack::sip::Request, name: &str) -> Option<String> {
    request.headers.iter().find(|h| h.name().to_string().eq_ignore_ascii_case(name))
        .map(|h| h.value().to_string())
}

fn user_uri(user: &str, factory: &Uri) -> String {
    format!("sip:{}@{}", user, factory.host_with_port)
}

fn focus_contact(uri: &str) -> Header {
    // Linphone reads these flags from the Contact header's address parameters.
    Header::Contact(format!("<{uri}>;isfocus;text").into())
}

fn numeric(value: &str) -> bool {
    !value.is_empty() && value.len() <= 16 && value.bytes().all(|b| b.is_ascii_digit())
}

fn decode_invite<'a>(body: &'a [u8], encoding: &str) -> Result<Cow<'a, [u8]>> {
    anyhow::ensure!(body.len() <= MAX_INVITE_BODY, "invitation is too large");
    match encoding.trim().to_ascii_lowercase().as_str() {
        "" | "identity" => Ok(Cow::Borrowed(body)),
        "deflate" => {
            let mut decoded = Vec::new();
            flate2::read::ZlibDecoder::new(body)
                .take((MAX_INVITE_BODY + 1) as u64)
                .read_to_end(&mut decoded)?;
            anyhow::ensure!(decoded.len() <= MAX_INVITE_BODY, "invitation is too large");
            Ok(Cow::Owned(decoded))
        }
        _ => anyhow::bail!("unsupported invitation encoding"),
    }
}

fn resource_list<'a>(body: &'a [u8], content_type: &str) -> Result<&'a [u8]> {
    let mut fields = content_type.split(';');
    let media = fields.next().unwrap_or_default().trim();
    if media.eq_ignore_ascii_case(RESOURCE_LIST) {
        return Ok(body);
    }
    anyhow::ensure!(
        media.eq_ignore_ascii_case("multipart/mixed") ||
            media.eq_ignore_ascii_case("multipart/related"),
        "unsupported invitation media type"
    );
    let boundary = fields.filter_map(|field| field.split_once('='))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("boundary"))
        .map(|(_, value)| value.trim().trim_matches('"'))
        .filter(|value| !value.is_empty() && value.len() <= 70 && !value.contains(['\r', '\n']))
        .ok_or_else(|| anyhow::anyhow!("missing multipart boundary"))?;
    let delimiter = format!("--{boundary}");
    let closing = format!("--{boundary}--");
    let data = std::str::from_utf8(body)?;
    let mut start = None;
    let mut list = None;
    let mut offset = 0;
    for line in data.split_inclusive('\n') {
        let marker = line.trim_end_matches(['\r', '\n', ' ', '\t']);
        if marker == delimiter || marker == closing {
            if let Some(start) = start {
                let part: &str = &data[start..offset];
                if let Some((headers, content)) = part.split_once("\r\n\r\n")
                    .or_else(|| part.split_once("\n\n"))
                {
                    let is_list = headers.lines().filter_map(|line| line.split_once(':'))
                        .any(|(name, value)| name.eq_ignore_ascii_case("Content-Type")
                            && value.split(';').next().unwrap_or_default().trim()
                                .eq_ignore_ascii_case(RESOURCE_LIST));
                    if is_list {
                        anyhow::ensure!(list.is_none(), "multiple resource lists");
                        list = Some(content.as_bytes());
                    }
                }
            }
            if marker == closing {
                return list.ok_or_else(|| anyhow::anyhow!("missing resource list"));
            }
            start = Some(offset + line.len());
        }
        offset += line.len();
    }
    anyhow::bail!("unterminated multipart invitation")
}

fn parse_members(body: &[u8], factory: &Uri) -> Result<BTreeSet<String>> {
    anyhow::ensure!(body.len() <= 16384, "resource list exceeds size limit");
    let mut reader = Reader::from_reader(body);
    let mut members = BTreeSet::new();
    loop {
        match reader.read_event()? {
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == b"entry" => {
                for attribute in e.attributes() {
                    let attribute = attribute?;
                    if attribute.key.as_ref() == b"uri" {
                        let value = std::str::from_utf8(attribute.value.as_ref())?;
                        let uri: Uri = value.parse()?;
                        anyhow::ensure!(uri.host_with_port.host == factory.host_with_port.host,
                            "only local members are permitted");
                        let user = uri.user().filter(|user| numeric(user))
                            .ok_or_else(|| anyhow::anyhow!("invalid member extension"))?;
                        members.insert(user.to_owned());
                        anyhow::ensure!(members.len() <= MAX_MEMBERS, "too many members");
                    }
                }
            }
            Event::DocType(_) => anyhow::bail!("DOCTYPE forbidden"),
            Event::Eof => break,
            _ => {}
        }
    }
    anyhow::ensure!(!members.is_empty(), "resource list contains no members");
    Ok(members)
}

fn factory_match(uri: &Uri, factory: &Uri) -> bool {
    uri.user() == factory.user() && uri.host_with_port == factory.host_with_port
}

fn room_key(uri: &Uri, factory: &Uri) -> Option<String> {
    let user = uri.user()?;
    (uri.host_with_port == factory.host_with_port && user.starts_with("chat-") && !factory_match(uri, factory))
        .then(|| user.to_owned())
}

pub(super) fn is_discovery(request: &rsipstack::sip::Request) -> bool {
    request.method == Method::Options
        && FACTORY.as_ref().is_some_and(|factory| {
            factory_match(&request.uri, factory) || room_key(&request.uri, factory).is_some()
        })
}

pub(super) fn requires_authentication(request: &rsipstack::sip::Request) -> bool {
    FACTORY.as_ref().is_some_and(|factory| {
        matches!(request.method, Method::Invite | Method::Message | Method::Subscribe | Method::Refer)
            && (factory_match(&request.uri, factory) || room_key(&request.uri, factory).is_some())
    })
}

pub(super) fn is_room_refer(request: &rsipstack::sip::Request) -> bool {
    request.method == Method::Refer
        && FACTORY.as_ref().is_some_and(|factory| room_key(&request.uri, factory).is_some())
}

fn caller(cookie: &TransactionCookie) -> Option<String> {
    if cookie.get_extension::<AuthenticatedSipUser>().is_none() {
        return None;
    }
    cookie.get_user().filter(|u| u.enabled && numeric(&u.username)).map(|u| u.username)
}

fn xml(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

fn conference_info(room: &Room, factory: &Uri) -> String {
    let users = room.members.iter().map(|member| {
        let uri = xml(&user_uri(member, factory));
        let role = if room.owner.as_ref() == Some(member) { "admin" } else { "participant" };
        format!("<user entity=\"{uri}\" state=\"full\"><roles><entry>{role}</entry></roles><endpoint entity=\"{uri}\" state=\"full\"><status>connected</status></endpoint></user>")
    }).collect::<String>();
    format!("<?xml version=\"1.0\"?><conference-info xmlns=\"urn:ietf:params:xml:ns:conference-info\" entity=\"{}\" state=\"full\" version=\"{}\"><conference-description><subject>{}</subject></conference-description><conference-state><user-count>{}</user-count><active>true</active></conference-state><users>{}</users></conference-info>",
        xml(&room.uri), room.version, xml(&room.subject), room.members.len(), users)
}

pub(super) async fn handle_options(tx: &mut Transaction) -> Result<bool> {
    let Some(factory) = FACTORY.as_ref() else { return Ok(false) };
    let uri = if factory_match(&tx.original.uri, factory) {
        factory.to_string()
    } else if let Some(key) = room_key(&tx.original.uri, factory) {
        let room = get_room(&key);
        let Some(room) = room else {
            tx.reply(StatusCode::NotFound).await?;
            return Ok(true);
        };
        room.uri
    } else {
        return Ok(false);
    };
    tx.reply_with(StatusCode::OK, vec![
        focus_contact(&uri),
        Header::Allow("INVITE, ACK, BYE, OPTIONS, SUBSCRIBE, NOTIFY, MESSAGE".into()),
        Header::Other("Allow-Events".into(), "conference".into()),
    ], None).await?;
    Ok(true)
}

pub(super) async fn handle_invite(
    server: &Arc<SipServerInner>, tx: &mut Transaction, cookie: &TransactionCookie
) -> Result<bool> {
    let Some(factory) = FACTORY.as_ref() else { return Ok(false) };
    if let Some(key) = room_key(&tx.original.uri, factory) {
        let room = get_room(&key);
        let Some(room) = room else {
            tx.reply(StatusCode::NotFound).await?;
            return Ok(true);
        };
        if caller(cookie).is_none_or(|sender| !room.members.contains(&sender)) {
            tx.reply(StatusCode::Forbidden).await?;
            return Ok(true);
        }
        tx.reply_with(StatusCode::OK, vec![focus_contact(&room.uri)], None).await?;
        return Ok(true);
    }
    if !factory_match(&tx.original.uri, factory) { return Ok(false) }
    let Some(owner) = caller(cookie) else {
        tx.reply(StatusCode::Forbidden).await?;
        return Ok(true)
    };
    let ct = header(&tx.original, "Content-Type").unwrap_or_default();
    let encoding = header(&tx.original, "Content-Encoding").unwrap_or_default();
    let members = decode_invite(tx.original.body(), &encoding)
        .and_then(|body| parse_members(resource_list(&body, &ct)?, factory));
    let Ok(mut members) = members else {
        tx.reply(StatusCode::BadRequest).await?;
        return Ok(true)
    };
    members.insert(owner.clone());
    if members.len() > MAX_MEMBERS {
        tx.reply(StatusCode::BadRequest).await?;
        return Ok(true)
    }
    for member in &members {
        if !matches!(server.user_backend.get_user(member, Some(&factory.host().to_string()), Some(&tx.original)).await, Ok(Some(u)) if u.enabled) {
            tx.reply(StatusCode::Forbidden).await?;
            return Ok(true)
        }
    }
    let key = format!("chat-{}", uuid::Uuid::new_v4().simple());
    let room = Room {
        uri: user_uri(&key, factory),
        members,
        subject: header(&tx.original, "Subject").unwrap_or_else(|| "Group chat".into()).chars().take(128).collect(),
        owner: Some(owner.clone()),
        version: initial_version(),
        messages: Vec::new(),
    };
    let stored_room = room.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || insert_room(key, stored_room)).await? {
        tracing::warn!(%error, "Could not allocate text conference room");
        tx.reply(StatusCode::ServiceUnavailable).await?;
        return Ok(true)
    }
    // The factory allocates the address. The next INVITE joins the focus at
    // that address, as in Linphone's conference factory flow.
    tx.reply_with(StatusCode::from(302_u16), vec![focus_contact(&room.uri)], None).await?;
    for member in room.members.iter().filter(|member| **member != owner) {
        invite_member(server.clone(), room.clone(), member.clone(), factory);
    }
    Ok(true)
}

fn invite_member(server: Arc<SipServerInner>, room: Room, member: String, factory: &'static Uri) {
    if super::message_webhook::is_bot_extension(&member) { return; }
    tokio::spawn(async move {
            let Ok(target) = user_uri(&member, factory).parse::<Uri>() else { return };
            let Ok(locations) = server.locator.lookup(&target).await else { return };
            for location in locations {
                let Ok(focus) = room.uri.parse::<Uri>() else { continue };
                let Ok(contact) = format!("{};isfocus;text", room.uri).parse::<Uri>() else { continue };
                let option = InviteOption {
                    caller: focus.clone(),
                    callee: location.aor.clone(),
                    contact,
                    destination: location.destination.clone(),
                    headers: Some(vec![
                        Header::Other("Subject".into(), room.subject.clone().into()),
                        Header::Other("One-To-One-Chat-Room".into(), "false".into()),
                    ]),
                    ..Default::default()
                };
                let (state_tx, mut state_rx) = server.dialog_layer.new_dialog_state_channel();
                tokio::spawn(async move { while state_rx.recv().await.is_some() {} });
                if let Ok(Ok((dialog, _))) = tokio::time::timeout(
                    Duration::from_secs(15), server.dialog_layer.do_invite(option, state_tx)
                ).await {
                    // The conference-info subscription is independent of this invitation.
                    server.dialog_layer.remove_dialog(&dialog.id());
                }
            }
    });
}

pub(super) async fn handle_refer(
    server: &Arc<SipServerInner>, tx: &mut Transaction, cookie: &TransactionCookie,
) -> Result<bool> {
    let Some(factory) = FACTORY.as_ref() else { return Ok(false) };
    let Some(key) = room_key(&tx.original.uri, factory) else { return Ok(false) };
    let Some(actor) = caller(cookie) else {
        tx.reply(StatusCode::Forbidden).await?;
        return Ok(true);
    };
    let refer = header(&tx.original, "Refer-To").or_else(|| header(&tx.original, "r"));
    let target = refer.as_deref().and_then(|value| {
        let uri = value.split_once('<').and_then(|(_, tail)| tail.split_once('>'))
            .map_or(value, |(uri, _)| uri);
        uri.trim().parse::<Uri>().ok()
    });
    let Some(target) = target.filter(|uri| uri.host() == factory.host()) else {
        tx.reply(StatusCode::BadRequest).await?;
        return Ok(true);
    };
    let Some(member) = target.user().filter(|user| numeric(user)).map(str::to_owned) else {
        tx.reply(StatusCode::BadRequest).await?;
        return Ok(true);
    };
    let method = target.params.iter().filter_map(|param| {
        let encoded = param.to_string();
        let (name, value) = encoded.trim_start_matches(';').split_once('=')?;
        name.eq_ignore_ascii_case("method").then(|| value.to_owned())
    }).next();
    let remove = method.as_deref().is_some_and(|method| method.eq_ignore_ascii_case("BYE"));
    if !remove && method.as_deref().is_some_and(|method| !method.eq_ignore_ascii_case("INVITE")) {
        tx.reply(StatusCode::BadRequest).await?;
        return Ok(true);
    }
    if !remove && !matches!(server.user_backend.get_user(&member, Some(&factory.host().to_string()), Some(&tx.original)).await, Ok(Some(u)) if u.enabled) {
        tx.reply(StatusCode::Forbidden).await?;
        return Ok(true);
    }
    let edited_member = member.clone();
    let result = tokio::task::spawn_blocking(move || change_member(&key, &actor, &edited_member, remove)).await?;
    match result {
        Ok((status, updated)) => {
            tx.reply(status).await?;
            if let Some(room) = updated.filter(|_| !remove) {
                invite_member(server.clone(), room, member, factory);
            }
        }
        Err(error) => {
            tracing::warn!(%error, "Could not update text conference membership");
            tx.reply(StatusCode::ServiceUnavailable).await?;
        }
    }
    Ok(true)
}

pub(super) async fn handle_subscribe(
    server: &Arc<SipServerInner>, tx: &mut Transaction, cookie: &TransactionCookie
) -> Result<bool> {
    let Some(factory) = FACTORY.as_ref() else { return Ok(false) };
    let Some(key) = room_key(&tx.original.uri, factory) else { return Ok(false) };
    if header(&tx.original, "Event").is_none_or(|event| !event.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("conference")) {
        return Ok(false);
    }
    let mut updates = ROOM_UPDATES.subscribe();
    let room = get_room(&key);
    let Some(room) = room else {
        tx.reply(StatusCode::NotFound).await?;
        return Ok(true);
    };
    let Some(subscriber) = caller(cookie).filter(|sender| room.members.contains(sender)) else {
        tx.reply(StatusCode::Forbidden).await?;
        return Ok(true);
    };
    let expires = tx.original.expires_header().and_then(|h| h.value().parse::<u32>().ok()).unwrap_or(3600).min(3600);
    let (state_tx, mut state_rx) = tokio::sync::mpsc::unbounded_channel();
    let dialog = server.dialog_layer.get_or_create_server_subscription(tx, state_tx, None, None)
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let id = dialog.id().clone();
    if matches!(dialog.state(), rsipstack::dialog::dialog::DialogState::Calling(_)) {
        dialog.accept(Some(vec![Header::Expires(expires.into())]), None)?;
        tx.receive().await;
    } else {
        tx.reply_with(StatusCode::OK, vec![Header::Expires(expires.into())], None).await?;
    }
    let server = server.clone();
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(expires.into());
        let mut room = room;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs();
            let terminated = remaining == 0 || !room.members.contains(&subscriber);
            let notified = tokio::time::timeout(Duration::from_secs(10), dialog.request(
            Method::Notify,
            Some(vec![
                Header::Event("conference".into()),
                Header::SubscriptionState(if terminated { "terminated;reason=deactivated".to_owned() } else { format!("active;expires={remaining}") }.into()),
                Header::ContentType("application/conference-info+xml".into()),
            ]),
            Some(conference_info(&room, factory).into_bytes()),
            )).await;
            if terminated { break; }
            if matches!(notified, Ok(Ok(_))) {
                deliver_pending(server.clone(), key.clone(), factory);
            }
            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => break,
                    event = state_rx.recv(), if !state_rx.is_closed() => { let _ = event; },
                    update = updates.recv() => {
                        if matches!(update, Ok(ref updated) if updated != &key) { continue; }
                        if let Some(updated) = get_room(&key).filter(|updated| updated.version > room.version) {
                            room = updated;
                            break;
                        }
                    }
                }
            }
        }
        server.dialog_layer.remove_dialog(&id);
    });
    Ok(true)
}

pub(super) async fn handle_message(
    server: &Arc<SipServerInner>, tx: &mut Transaction, cookie: &TransactionCookie
) -> Result<bool> {
    let Some(factory) = FACTORY.as_ref() else { return Ok(false) };
    let Some(key) = room_key(&tx.original.uri, factory) else { return Ok(false) };
    let room = get_room(&key);
    let Some(room) = room else {
        tx.reply(StatusCode::NotFound).await?;
        return Ok(true)
    };
    let Some(sender) = caller(cookie).filter(|sender| room.members.contains(sender)) else {
        tx.reply(StatusCode::Forbidden).await?;
        return Ok(true)
    };
    let ct = header(&tx.original, "Content-Type").unwrap_or_default();
    let Some(text) = std::str::from_utf8(tx.original.body()).ok()
        .filter(|s| s.len() <= MAX_TEXT)
        .and_then(|s| super::message_webhook::message_text(&ct, s)) else {
        tx.reply(StatusCode::BadRequest).await?;
        return Ok(true)
    };
    let ask_bot = text.to_lowercase().contains("@laura") && room.members.iter().any(|member| super::message_webhook::is_bot_extension(member));
    let prompt = text.to_owned();
    let body = format!("From: <{}>\r\nTo: <{}>\r\n\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}", user_uri(&sender, factory), room.uri, text);
    if let Err(error) = queue_message(key.clone(), sender, body).await {
        tracing::warn!(%error, "Could not store text conference message");
        tx.reply(StatusCode::ServiceUnavailable).await?;
        return Ok(true);
    }
    let server = server.clone();
    tx.reply(StatusCode::OK).await?;
    deliver_pending(server.clone(), key.clone(), factory);
    tokio::spawn(async move {
        if ask_bot {
            if let Ok(reply) = super::message_webhook::group_reply(&prompt).await {
                if let Some(bot) = room.members.iter().find(|member| super::message_webhook::is_bot_extension(member)) {
                    let body = format!("From: <{}>\r\nTo: <{}>\r\n\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}", user_uri(bot, factory), room.uri, reply);
                    if queue_message(key.clone(), bot.clone(), body).await.is_ok() {
                        deliver_pending(server, key, factory);
                    }
                }
            }
        }
    });
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_store_round_trip_preserves_members_and_subject() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rooms.json");
        assert!(load_rooms(&path).unwrap().is_empty());
        let rooms = HashMap::from([("chat-test".into(), Room {
            uri: "sip:chat-test@example.test".into(),
            subject: "Test room".into(),
            members: BTreeSet::from(["1002".into(), "1003".into()]),
            owner: Some("1003".into()),
            version: initial_version(),
            messages: Vec::new(),
        })]);
        save_rooms(&path, &rooms).unwrap();
        assert_eq!(load_rooms(&path).unwrap(), rooms);
        save_rooms(&path, &HashMap::new()).unwrap();
        assert!(load_rooms(&path).unwrap().is_empty());
    }

    #[test]
    fn bounded_multipart_and_deflate_invite() {
        use std::io::Write;
        let body = b"--test\r\nContent-Type: application/sdp\r\n\r\nv=0\r\n--test\r\nContent-Type: application/resource-lists+xml\r\n\r\n<list/>\r\n--test--\r\n";
        let content_type = "multipart/mixed; boundary=\"test\"";
        let compress = |body: &[u8]| {
            let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(body).unwrap();
            encoder.finish().unwrap()
        };
        let packed = compress(body);
        let decoded = decode_invite(&packed, "deflate").unwrap();
        assert_eq!(resource_list(&decoded, content_type).unwrap(), b"<list/>\r\n");
        assert!(resource_list(&body[..body.len() - 8], content_type).is_err());
        assert!(decode_invite(&compress(&vec![0; MAX_INVITE_BODY + 1]), "deflate").is_err());
    }

    #[test]
    fn local_members_only() {
        let factory: Uri = "sip:conference-factory@example.test".parse().unwrap();
        let xml = br#"<resource-lists xmlns="urn:ietf:params:xml:ns:resource-lists"><list><entry uri="sip:1001@example.test"/><entry uri="sip:1002@example.test"/></list></resource-lists>"#;
        assert_eq!(parse_members(xml, &factory).unwrap().len(), 2);
        assert!(parse_members(br#"<resource-lists><entry uri="sip:1002@evil.test"/></resource-lists>"#, &factory).is_err());
    }
}
