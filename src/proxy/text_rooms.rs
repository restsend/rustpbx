use super::server::SipServerInner;
use crate::call::{TransactionCookie, cookie::AuthenticatedSipUser, sip::send_pager_message_to_aor};
use anyhow::Result;
use quick_xml::{Reader, events::Event};
use rsipstack::sip::{Header, Method, StatusCode, Uri};
use rsipstack::sip::prelude::HeadersExt;
use rsipstack::dialog::invitation::InviteOption;
use rsipstack::transaction::transaction::Transaction;
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

const MAX_MEMBERS: usize = 16;
const MAX_ROOMS: usize = 128;
const MAX_TEXT: usize = 4096;
const RESOURCE_LIST: &str = "application/resource-lists+xml";

#[derive(Clone, Debug)]
struct Room {
    uri: String,
    members: BTreeSet<String>,
    subject: String,
}

static FACTORY: LazyLock<Option<Uri>> = LazyLock::new(|| {
    std::env::var("RUSTPBX_TEXT_CONFERENCE_FACTORY").ok()?.parse().ok()
});
static ROOMS: LazyLock<Mutex<HashMap<String, Room>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn header(request: &rsipstack::sip::Request, name: &str) -> Option<String> {
    request.headers.iter().find(|h| h.name().to_string().eq_ignore_ascii_case(name))
        .map(|h| h.value().to_string())
}

fn user_uri(user: &str, factory: &Uri) -> String {
    format!("sip:{}@{}", user, factory.host_with_port)
}

fn numeric(value: &str) -> bool {
    !value.is_empty() && value.len() <= 16 && value.bytes().all(|b| b.is_ascii_digit())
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
        matches!(request.method, Method::Invite | Method::Message | Method::Subscribe)
            && (factory_match(&request.uri, factory) || room_key(&request.uri, factory).is_some())
    })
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
        format!("<user entity=\"{uri}\" state=\"full\"><roles><entry>participant</entry></roles><endpoint entity=\"{uri}\" state=\"full\"><status>connected</status></endpoint></user>")
    }).collect::<String>();
    format!("<?xml version=\"1.0\"?><conference-info xmlns=\"urn:ietf:params:xml:ns:conference-info\" entity=\"{}\" state=\"full\" version=\"1\"><conference-description><subject>{}</subject></conference-description><conference-state><user-count>{}</user-count><active>true</active></conference-state><users>{}</users></conference-info>",
        xml(&room.uri), xml(&room.subject), room.members.len(), users)
}

pub(super) async fn handle_options(tx: &mut Transaction) -> Result<bool> {
    let Some(factory) = FACTORY.as_ref() else { return Ok(false) };
    let uri = if factory_match(&tx.original.uri, factory) {
        factory.to_string()
    } else if let Some(key) = room_key(&tx.original.uri, factory) {
        let room = { ROOMS.lock().unwrap().get(&key).cloned() };
        let Some(room) = room else {
            tx.reply(StatusCode::NotFound).await?;
            return Ok(true);
        };
        room.uri
    } else {
        return Ok(false);
    };
    tx.reply_with(StatusCode::OK, vec![
        Header::Contact(format!("<{uri}>;isfocus;text").into()),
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
        let room = { ROOMS.lock().unwrap().get(&key).cloned() };
        let Some(room) = room else {
            tx.reply(StatusCode::NotFound).await?;
            return Ok(true);
        };
        if caller(cookie).is_none_or(|sender| !room.members.contains(&sender)) {
            tx.reply(StatusCode::Forbidden).await?;
            return Ok(true);
        }
        tx.reply_with(StatusCode::OK, vec![Header::Contact(format!("<{}>;isfocus;text", room.uri).into())], None).await?;
        return Ok(true);
    }
    if !factory_match(&tx.original.uri, factory) { return Ok(false) }
    let Some(owner) = caller(cookie) else {
        tx.reply(StatusCode::Forbidden).await?;
        return Ok(true)
    };
    let ct = header(&tx.original, "Content-Type").unwrap_or_default();
    if !ct.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case(RESOURCE_LIST) {
        tx.reply(StatusCode::UnsupportedMediaType).await?;
        return Ok(true)
    }
    let Ok(mut members) = parse_members(tx.original.body(), factory) else {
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
    };
    let inserted = {
        let mut rooms = ROOMS.lock().unwrap();
        if rooms.len() >= MAX_ROOMS { false } else { rooms.insert(key, room.clone()); true }
    };
    if !inserted {
        tx.reply(StatusCode::ServiceUnavailable).await?;
        return Ok(true)
    }
    tx.reply_with(StatusCode::OK, vec![
        Header::Contact(format!("<{}>;isfocus;text", room.uri).into()),
        Header::Other("Require".into(), "recipient-list-invite".into()),
    ], None).await?;
    let server = server.clone();
    tokio::spawn(async move {
        for member in room.members.iter().filter(|member| **member != owner && !super::message_webhook::is_bot_extension(member)) {
            let target: Uri = match user_uri(member, factory).parse() {
                Ok(uri) => uri, Err(_) => continue,
            };
            let Ok(locations) = server.locator.lookup(&target).await else { continue };
            for location in locations {
                let Ok(focus) = room.uri.parse::<Uri>() else { continue };
                let option = InviteOption {
                    caller: focus.clone(),
                    callee: location.aor.clone(),
                    contact: focus,
                    destination: location.destination.clone(),
                    headers: Some(vec![
                        Header::Contact(format!("<{}>;isfocus;text", room.uri).into()),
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
        }
    });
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
    let room = { ROOMS.lock().unwrap().get(&key).cloned() };
    let Some(room) = room else {
        tx.reply(StatusCode::NotFound).await?;
        return Ok(true);
    };
    if caller(cookie).is_none_or(|sender| !room.members.contains(&sender)) {
        tx.reply(StatusCode::Forbidden).await?;
        return Ok(true);
    }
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
        let _ = tokio::time::timeout(Duration::from_secs(10), dialog.request(
            Method::Notify,
            Some(vec![
                Header::Event("conference".into()),
                Header::SubscriptionState(if expires == 0 { "terminated;reason=deactivated".to_owned() } else { format!("active;expires={expires}") }.into()),
                Header::ContentType("application/conference-info+xml".into()),
            ]),
            Some(conference_info(&room, factory).into_bytes()),
        )).await;
        if expires != 0 {
            let _ = tokio::time::timeout(Duration::from_secs(expires.into()), async {
                while state_rx.recv().await.is_some() {}
            }).await;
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
    let room = { ROOMS.lock().unwrap().get(&key).cloned() };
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
    let server = server.clone();
    tx.reply(StatusCode::OK).await?;
    tokio::spawn(async move {
        for member in room.members.iter().filter(|member| **member != sender && !super::message_webhook::is_bot_extension(member)) {
            let target = user_uri(member, factory);
            if send_pager_message_to_aor(&server, &target, Some(&room.uri), None, "message/cpim", body.as_bytes(), Duration::from_secs(5)).await.is_err() {
                tracing::warn!("Text conference message delivery failed");
            }
        }
        if ask_bot {
            if let Ok(reply) = super::message_webhook::group_reply(&prompt).await {
                if let Some(bot) = room.members.iter().find(|member| super::message_webhook::is_bot_extension(member)) {
                    let body = format!("From: <{}>\r\nTo: <{}>\r\n\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}", user_uri(bot, factory), room.uri, reply);
                    for member in room.members.iter().filter(|member| !super::message_webhook::is_bot_extension(member)) {
                        let _ = send_pager_message_to_aor(&server, &user_uri(member, factory), Some(&room.uri), None, "message/cpim", body.as_bytes(), Duration::from_secs(5)).await;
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
    fn local_members_only() {
        let factory: Uri = "sip:conference-factory@example.test".parse().unwrap();
        let xml = br#"<resource-lists xmlns="urn:ietf:params:xml:ns:resource-lists"><list><entry uri="sip:1001@example.test"/><entry uri="sip:1002@example.test"/></list></resource-lists>"#;
        assert_eq!(parse_members(xml, &factory).unwrap().len(), 2);
        assert!(parse_members(br#"<resource-lists><entry uri="sip:1002@evil.test"/></resource-lists>"#, &factory).is_err());
    }
}
