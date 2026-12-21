use rsipstack::dialog::DialogId;
use rsipstack::dialog::dialog::{Dialog, DialogState, DialogStateReceiver};
use rsipstack::dialog::dialog_layer::DialogLayer;
use rsipstack::sip::uri::ParamsExt;
use std::sync::Arc;
use tokio::sync::watch;
use tracing::{debug, info, warn};

pub(crate) const CALL_LEG_EVENT_CT: &str = "application/call-leg-event+json";

pub(crate) const ADMIN_CMD_CT: &str = "application/restsend-cmd+json";
pub(crate) const ADMIN_CMD_RELAY_CT: &str = "application/restsend-admin-relay+json";
pub(crate) const ADMIN_CMD_ANSWER_CT: &str = "application/restsend-cmd-answer+json";

pub const ADMIN_CMD_ANSWER_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
pub(crate) const ADMIN_CMD_AGENT_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct AdminCmdAnswer {
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub enum AdminCmdOutcome {
    NotRegistered,
    NoAnswer,
    Answered(AdminCmdAnswer),
}

/// The capability is carried in the offer, so pager events remain call-bound after CANCEL.
pub(crate) fn ring_timeout_offer(headers: &[rsipstack::sip::Header]) -> Option<String> {
    headers.iter().find_map(|header| {
        if !header.name().eq_ignore_ascii_case("Call-Info") {
            return None;
        }
        let (uri, purpose) = header.value().split_once(';')?;
        let uri = uri.trim().strip_prefix('<')?.strip_suffix('>')?;
        (purpose.trim() == "purpose=ring-timeout" && uri.starts_with("urn:uuid:"))
            .then(|| uri.to_string())
    })
}

pub(crate) fn send_call_leg_event(
    dialog_layer: &DialogLayer,
    endpoint: Arc<rsipstack::transaction::endpoint::EndpointInner>,
    offer: Box<rsipstack::dialog::invitation::InviteOption>,
    body: Vec<u8>,
) -> anyhow::Result<()> {
    send_pager_message(dialog_layer, endpoint, offer, body, CALL_LEG_EVENT_CT)
}

pub(crate) fn send_pager_message(
    _dialog_layer: &DialogLayer,
    endpoint: Arc<rsipstack::transaction::endpoint::EndpointInner>,
    mut offer: Box<rsipstack::dialog::invitation::InviteOption>,
    body: Vec<u8>,
    content_type: &str,
) -> anyhow::Result<()> {
    use rsipstack::sip::{HeadersExt, ToTypedHeader};
    use rsipstack::transaction::{
        key::{TransactionKey, TransactionRole},
        transaction::Transaction,
    };
    offer.call_id = Some(uuid::Uuid::new_v4().to_string());
    offer.content_type = Some(content_type.into());
    let mut request = _dialog_layer.make_invite_request(&offer)?;
    request.body = body;
    request.method = rsipstack::sip::Method::Message;
    let mut cseq = request.cseq_header()?.typed()?;
    cseq.method = rsipstack::sip::Method::Message;
    request.headers.unique_push(cseq.into());
    let key = TransactionKey::from_request(&request, TransactionRole::Client)?;
    let mut tx = Transaction::new_client(key, request, endpoint, None);
    tx.destination = offer.destination;
    // A pager transaction still reaches the phone after CANCEL. Never delay teardown
    // waiting for its response, and retain the stack's normal transaction retry policy.
    crate::utils::spawn(async move {
        if let Err(error) = tx.send().await {
            warn!(%error, "Pager MESSAGE send failed");
            return;
        }
        while let Some(message) = tx.receive().await {
            if let rsipstack::sip::SipMessage::Response(response) = message
                && response.status_code.code() >= 200
            {
                break;
            }
        }
    });
    Ok(())
}

pub(crate) async fn send_pager_message_awaiting_response(
    dialog_layer: &DialogLayer,
    endpoint: Arc<rsipstack::transaction::endpoint::EndpointInner>,
    offer: Box<rsipstack::dialog::invitation::InviteOption>,
    body: Vec<u8>,
    content_type: &str,
) -> anyhow::Result<Option<rsipstack::sip::Response>> {
    send_pager_message_awaiting_response_with_to(dialog_layer, endpoint, offer, None, body, content_type)
        .await
}

pub(crate) async fn send_pager_message_awaiting_response_with_to(
    dialog_layer: &DialogLayer,
    endpoint: Arc<rsipstack::transaction::endpoint::EndpointInner>,
    mut offer: Box<rsipstack::dialog::invitation::InviteOption>,
    to_uri: Option<rsipstack::sip::Uri>,
    body: Vec<u8>,
    content_type: &str,
) -> anyhow::Result<Option<rsipstack::sip::Response>> {
    offer.call_id = Some(uuid::Uuid::new_v4().to_string());
    offer.content_type = Some(content_type.into());
    let mut request = dialog_layer.make_invite_request(&offer)?;
    request.body = body;
    if let Some(to_uri) = to_uri {
        let to = rsipstack::sip::typed::To {
            display_name: None,
            uri: to_uri,
            params: vec![],
        };
        request
            .headers
            .unique_push(rsipstack::sip::Header::To(to.into()));
    }
    send_pager_request(endpoint, request, offer.destination).await
}

async fn send_pager_request(
    endpoint: Arc<rsipstack::transaction::endpoint::EndpointInner>,
    mut request: rsipstack::sip::Request,
    destination: Option<rsipstack::transport::SipAddr>,
) -> anyhow::Result<Option<rsipstack::sip::Response>> {
    use rsipstack::sip::{HeadersExt, ToTypedHeader};
    use rsipstack::transaction::{
        key::{TransactionKey, TransactionRole},
        transaction::Transaction,
    };
    request.method = rsipstack::sip::Method::Message;
    let mut cseq = request.cseq_header()?.typed()?;
    cseq.method = rsipstack::sip::Method::Message;
    request.headers.unique_push(cseq.into());
    let key = TransactionKey::from_request(&request, TransactionRole::Client)?;
    let mut tx = Transaction::new_client(key, request, endpoint, None);
    tx.destination = destination;
    tx.send().await?;
    while let Some(message) = tx.receive().await {
        if let rsipstack::sip::SipMessage::Response(response) = message
            && response.status_code.code() >= 200
        {
            return Ok(Some(response));
        }
    }
    Ok(None)
}

/// Ask a ringing device to answer: an out-of-dialog `NOTIFY` with
/// `Event: talk` — the remote-control event several desk-phone vendors
/// implement (Yealink, Snom, Polycom/BroadSoft, Grandstream, often only after
/// enabling it on the phone). Sent the way the leg's INVITE was (same request
/// URI, destination and flow), without the INVITE's headers. Returns the
/// device's final response; `None` when the transaction ended without one.
pub(crate) async fn send_talk_notify(
    dialog_layer: &DialogLayer,
    endpoint: Arc<rsipstack::transaction::endpoint::EndpointInner>,
    mut target: Box<rsipstack::dialog::invitation::InviteOption>,
) -> anyhow::Result<Option<rsipstack::sip::Response>> {
    use rsipstack::sip::{HeadersExt, ToTypedHeader};
    use rsipstack::transaction::{
        key::{TransactionKey, TransactionRole},
        transaction::Transaction,
    };
    target.call_id = Some(uuid::Uuid::new_v4().to_string());
    target.offer = None;
    target.content_type = None;
    target.headers = Some(vec![
        rsipstack::sip::Header::Event(rsipstack::sip::headers::Event::new("talk")),
        rsipstack::sip::Header::SubscriptionState(
            rsipstack::sip::headers::SubscriptionState::new("active"),
        ),
    ]);
    let mut request = dialog_layer.make_invite_request(&target)?;
    request.body = Vec::new();
    // The INVITE builder defaults to `Content-Type: application/sdp`; the
    // talk NOTIFY has no body.
    request
        .headers
        .retain(|h| !matches!(h, rsipstack::sip::Header::ContentType(_)));
    request.method = rsipstack::sip::Method::Notify;
    let mut cseq = request.cseq_header()?.typed()?;
    cseq.method = rsipstack::sip::Method::Notify;
    request.headers.unique_push(cseq.into());
    let key = TransactionKey::from_request(&request, TransactionRole::Client)?;
    let mut tx = Transaction::new_client(key, request, endpoint, None);
    tx.destination = target.destination;
    tx.send().await?;
    while let Some(message) = tx.receive().await {
        if let rsipstack::sip::SipMessage::Response(response) = message
            && response.status_code.code() >= 200
        {
            return Ok(Some(response));
        }
    }
    Ok(None)
}

#[derive(Debug, Clone)]
pub struct PagerSendOutcome {
    pub contact: String,
    pub sip_status: u16,
}

#[derive(Debug)]
pub enum PagerSendError {
    NotRegistered(String),
    Timeout(String),
    Failed(String),
}

fn uri_transport(uri: &rsipstack::sip::Uri) -> rsipstack::sip::Transport {
    uri.transport()
        .cloned()
        .or_else(|| {
            (uri.scheme == Some(rsipstack::sip::Scheme::Sips))
                .then_some(rsipstack::sip::Transport::Tls)
        })
        .unwrap_or(rsipstack::sip::Transport::Udp)
}

fn location_transport(location: &crate::call::Location) -> rsipstack::sip::Transport {
    location
        .destination
        .as_ref()
        .and_then(|d| d.r#type)
        .or(location.transport)
        .unwrap_or_else(|| uri_transport(&location.aor))
}

fn effective_contact_string(location: &crate::call::Location) -> String {
    let Some(dest) = location.destination.as_ref() else {
        return location.aor.to_string();
    };
    let mut uri = location.aor.clone();
    uri.host_with_port = dest.addr.clone();
    uri.params.clear();
    let transport = location_transport(location);
    if transport != rsipstack::sip::Transport::Udp {
        uri.params.push(rsipstack::sip::Param::Transport(transport));
    }
    uri.to_string()
}

fn location_matches_contact(location: &crate::call::Location, contact: &str) -> bool {
    let needle = contact.trim();
    if needle.is_empty() {
        return true;
    }
    let Ok(parsed) = needle.parse::<rsipstack::sip::Uri>() else {
        return location.contact_raw.as_deref().is_some_and(|r| r.eq_ignore_ascii_case(needle));
    };
    if uri_transport(&parsed) != location_transport(location) {
        return false;
    }
    if parsed.user().is_some() && parsed.user() != location.aor.user() {
        return false;
    }
    let host = parsed.host_with_port.to_string();
    host.eq_ignore_ascii_case(&location.aor.host_with_port.to_string())
        || location
            .destination
            .as_ref()
            .is_some_and(|d| host.eq_ignore_ascii_case(&d.addr.to_string()))
}

async fn send_pager_to_location(
    server: &crate::proxy::server::SipServerInner,
    location: &crate::call::Location,
    from: rsipstack::sip::Uri,
    to: Option<rsipstack::sip::Uri>,
    content_type: &str,
    body: Vec<u8>,
    wait: std::time::Duration,
) -> anyhow::Result<Option<rsipstack::sip::Response>> {
    let offer = pager_offer(server, location, from)?;
    match tokio::time::timeout(
        wait,
        send_pager_message_awaiting_response_with_to(
            &server.dialog_layer,
            server.endpoint.inner.clone(),
            Box::new(offer),
            to,
            body,
            content_type,
        ),
    )
    .await
    {
        Ok(res) => res,
        Err(_) => Ok(None),
    }
}

fn pager_offer(
    server: &crate::proxy::server::SipServerInner,
    location: &crate::call::Location,
    from: rsipstack::sip::Uri,
) -> anyhow::Result<rsipstack::dialog::invitation::InviteOption> {
    let contact = server
        .contact_uri_for_location(location)
        .or_else(|| server.default_contact_uri())
        .ok_or_else(|| anyhow::anyhow!("No SIP Contact for pager MESSAGE delivery"))?;
    let route_set = location
        .path
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|uri| rsipstack::sip::typed::Route {
            display_name: None,
            uri,
            params: vec![],
        })
        .collect();
    Ok(rsipstack::dialog::invitation::InviteOption {
        callee: location.aor.clone(),
        caller: from,
        contact,
        destination: location.destination.clone(),
        route_set,
        ..Default::default()
    })
}

pub(crate) struct UserMessage<'a> {
    pub from: rsipstack::sip::headers::From,
    pub to: rsipstack::sip::Uri,
    pub content_type: Option<&'a str>,
    pub body: &'a [u8],
    pub max_forwards: Option<u32>,
}

impl UserMessage<'_> {
    pub(crate) async fn send_to(
        &self,
        server: &crate::proxy::server::SipServerInner,
        location: &crate::call::Location,
        wait: std::time::Duration,
    ) -> anyhow::Result<Option<rsipstack::sip::Response>> {
        use rsipstack::sip::{Header, HeadersExt, StatusCode, ToTypedHeader};

        let mut offer = pager_offer(server, location, self.from.typed()?.uri)?;
        offer.call_id = Some(uuid::Uuid::new_v4().to_string());
        offer.content_type = self.content_type.map(str::to_owned);
        let mut request = server.dialog_layer.make_invite_request(&offer)?;
        request.headers.unique_push(Header::From(self.from.clone()));
        request.headers.unique_push(Header::To(
            rsipstack::sip::typed::To {
                display_name: None,
                uri: self.to.clone(),
                params: vec![],
            }
            .into(),
        ));
        // RFC 3428 MESSAGE does not establish a dialog. The INVITE builder
        // inserts a Contact and an SDP content type by default.
        request.headers.retain(|h| match h {
            Header::Contact(_) => false,
            Header::ContentType(_) => self.content_type.is_some(),
            _ => true,
        });
        if let Some(max_forwards) = self.max_forwards {
            request.headers.unique_push(Header::MaxForwards(max_forwards.into()));
        }
        request.body = self.body.to_vec();

        let Ok(result) = tokio::time::timeout(
            wait,
            send_pager_request(server.endpoint.inner.clone(), request, offer.destination),
        )
        .await else {
            return Ok(None);
        };
        // rsipstack synthesizes a local 408 or 503 using the untagged request To.
        // A conforming peer's final response carries its own tag.
        Ok(result?.filter(|response| {
            !matches!(response.status_code, StatusCode::RequestTimeout | StatusCode::ServiceUnavailable)
                || response.to_header().ok().and_then(|to| to.tag().ok().flatten()).is_some()
        }))
    }
}

/// Send an out-of-dialog (pager) SIP MESSAGE to a registered AOR (or a specific
/// pinned contact for that AOR) from the proxy's own SIP endpoint.
pub async fn send_pager_message_to_aor(
    server: &crate::proxy::server::SipServerInner,
    aor: &str,
    from: Option<&str>,
    contact_filter: Option<&str>,
    content_type: &str,
    body: &[u8],
    timeout: std::time::Duration,
) -> Result<PagerSendOutcome, PagerSendError> {
    if aor.trim().is_empty() {
        return Err(PagerSendError::Failed("aor is required".into()));
    }
    let realm = server.proxy_config.load().select_realm("");
    let aor_uri: rsipstack::sip::Uri = crate::call::build_sip_uri(aor, &realm)
        .parse()
        .map_err(|e| PagerSendError::Failed(format!("invalid aor URI '{aor}': {e}")))?;
    let from_uri: rsipstack::sip::Uri = match from.map(str::trim).filter(|s| !s.is_empty()) {
        Some(f) => crate::call::build_sip_uri(f, &realm)
            .parse()
            .map_err(|e| PagerSendError::Failed(format!("invalid from URI '{f}': {e}")))?,
        None => aor_uri.clone(),
    };

    let locations = server
        .locator
        .lookup(&aor_uri)
        .await
        .map_err(|e| PagerSendError::NotRegistered(format!("no registration for {aor_uri}: {e}")))?;

    let contact_filter = contact_filter.map(str::trim).filter(|s| !s.is_empty());
    let targets: Vec<_> = match contact_filter {
        Some(contact) => locations
            .into_iter()
            .filter(|loc| location_matches_contact(loc, contact))
            .collect(),
        None => locations,
    };
    if targets.is_empty() {
        return Err(PagerSendError::NotRegistered(format!(
            "no registered contacts for {aor_uri}"
        )));
    }

    let results = futures::future::join_all(targets.into_iter().map(|loc| {
        let from_uri = from_uri.clone();
        let to_uri = loc.registered_aor.clone().unwrap_or_else(|| aor_uri.clone());
        let reported = effective_contact_string(&loc);
        let body = body.to_vec();
        async move {
            let resp = send_pager_to_location(
                server,
                &loc,
                from_uri,
                Some(to_uri),
                content_type,
                body,
                timeout,
            )
            .await?;
            Ok::<_, anyhow::Error>(resp.map(|r| PagerSendOutcome {
                contact: reported,
                sip_status: r.status_code.code(),
            }))
        }
    }))
    .await;

    let mut answered = Vec::new();
    let mut last_err = None;
    for res in results {
        match res {
            Ok(Some(outcome)) => answered.push(outcome),
            Ok(None) => {}
            Err(err) => {
                warn!(error = %err, "Pager MESSAGE send failed for contact");
                last_err = Some(err);
            }
        }
    }

    if let Some(winner) = answered
        .iter()
        .find(|o| (200..300).contains(&o.sip_status))
        .or_else(|| answered.first())
    {
        return Ok(winner.clone());
    }
    if let Some(err) = last_err {
        return Err(PagerSendError::Failed(format!(
            "failed to send pager MESSAGE: {err}"
        )));
    }
    Err(PagerSendError::Timeout(format!(
        "no final SIP response within {}ms for {aor_uri}",
        timeout.as_millis()
    )))
}

fn response_content_type(response: &rsipstack::sip::Response) -> Option<String> {
    response.headers.iter().find_map(|h| match h {
        rsipstack::sip::Header::ContentType(ct) => Some(ct.value().to_string()),
        _ => None,
    })
}

pub(crate) async fn resolve_agent_registration(
    server: &crate::proxy::server::SipServerInner,
    agent: &str,
) -> Option<crate::call::Location> {
    let realm = server.proxy_config.load().select_realm("");
    for candidate in [
        crate::call::build_sip_uri(agent, &realm),
        crate::call::build_sip_uri(agent, "localhost"),
    ] {
        let Ok(uri) = candidate.parse::<rsipstack::sip::Uri>() else {
            continue;
        };
        let Ok(locations) = server.locator.lookup(&uri).await else {
            continue;
        };
        if let Some(location) = locations.into_iter().find(|location| {
            location.registered_aor.is_some() && location.destination.is_some()
        }) {
            return Some(location);
        }
    }
    None
}

pub async fn deliver_admin_cmd(
    server: &crate::proxy::server::SipServerInner,
    agent: &str,
    body: &[u8],
) -> anyhow::Result<AdminCmdOutcome> {
    deliver_admin_cmd_with_wait(server, agent, body, ADMIN_CMD_ANSWER_WAIT).await
}

pub async fn deliver_admin_cmd_with_wait(
    server: &crate::proxy::server::SipServerInner,
    agent: &str,
    body: &[u8],
    wait: std::time::Duration,
) -> anyhow::Result<AdminCmdOutcome> {
    let Some(location) = resolve_agent_registration(server, agent).await else {
        return Ok(AdminCmdOutcome::NotRegistered);
    };
    let home_is_self = location.home_proxy.as_ref().is_none_or(|home| {
        server
            .cluster_self_addr
            .clone()
            // Single-node registrations use the listener Contact as their home.
            .or_else(|| {
                server.default_contact_uri().and_then(|uri| uri.try_into().ok())
            })
            .as_ref()
            .is_some_and(|self_addr| home.addr == self_addr.addr)
    });
    if home_is_self {
        deliver_admin_cmd_at(server, &location, body, wait).await
    } else {
        relay_admin_cmd_to_home(server, &location, body, wait).await
    }
}

pub async fn deliver_admin_cmd_relayed(
    server: &crate::proxy::server::SipServerInner,
    agent: &str,
    body: &[u8],
) -> anyhow::Result<AdminCmdOutcome> {
    let Some(location) = resolve_agent_registration(server, agent).await else {
        return Ok(AdminCmdOutcome::NotRegistered);
    };
    let home_is_self = location.home_proxy.as_ref().is_none_or(|home| {
        server
            .cluster_self_addr
            .clone()
            .or_else(|| {
                server.default_contact_uri().and_then(|uri| uri.try_into().ok())
            })
            .as_ref()
            .is_some_and(|self_addr| home.addr == self_addr.addr)
    });
    if !home_is_self {
        return Ok(AdminCmdOutcome::NotRegistered);
    }
    deliver_admin_cmd_at(server, &location, body, ADMIN_CMD_AGENT_WAIT).await
}

async fn deliver_admin_cmd_at(
    server: &crate::proxy::server::SipServerInner,
    location: &crate::call::Location,
    body: &[u8],
    wait: std::time::Duration,
) -> anyhow::Result<AdminCmdOutcome> {
    let caller = location
        .registered_aor
        .clone()
        .unwrap_or_else(|| location.aor.clone());
    let response = send_pager_to_location(
        server,
        location,
        caller,
        None,
        ADMIN_CMD_CT,
        body.to_vec(),
        wait,
    )
    .await?;
    match response {
        Some(response) if response.status_code.code() == 200 => {
            Ok(AdminCmdOutcome::Answered(AdminCmdAnswer {
                content_type: response_content_type(&response),
                body: response.body().to_vec(),
            }))
        }
        Some(response) => {
            warn!(
                status = response.status_code.code(),
                "admin cmd answered with non-200; treating as no answer"
            );
            Ok(AdminCmdOutcome::NoAnswer)
        }
        None => {
            warn!(wait = ?wait, "admin cmd: agent did not answer in time");
            Ok(AdminCmdOutcome::NoAnswer)
        }
    }
}

async fn relay_admin_cmd_to_home(
    server: &crate::proxy::server::SipServerInner,
    location: &crate::call::Location,
    body: &[u8],
    wait: std::time::Duration,
) -> anyhow::Result<AdminCmdOutcome> {
    let Some(home) = location.home_proxy.clone() else {
        anyhow::bail!("relay requested but location has no home_proxy");
    };
    let caller = location
        .registered_aor
        .clone()
        .unwrap_or_else(|| location.aor.clone());
    let contact = server
        .contact_uri_for_location(location)
        .ok_or_else(|| anyhow::anyhow!("No SIP Contact for admin cmd relay"))?;
    let offer = Box::new(rsipstack::dialog::invitation::InviteOption {
        callee: location.aor.clone(),
        caller,
        contact,
        destination: Some(home),
        ..Default::default()
    });
    let response = match tokio::time::timeout(
        wait,
        send_pager_message_awaiting_response(
            &server.dialog_layer,
            server.endpoint.inner.clone(),
            offer,
            body.to_vec(),
            ADMIN_CMD_RELAY_CT,
        ),
    )
    .await
    {
        Ok(Ok(Some(response))) => Some(response),
        Ok(Ok(None)) | Err(_) => {
            warn!("admin cmd relay: home node did not answer in time");
            return Ok(AdminCmdOutcome::NoAnswer);
        }
        Ok(Err(error)) => return Err(error),
    };
    match response {
        Some(response) if response.status_code.code() == 200 => {
            Ok(AdminCmdOutcome::Answered(AdminCmdAnswer {
                content_type: response_content_type(&response),
                body: response.body().to_vec(),
            }))
        }
        Some(response) if response.status_code.code() == 404 => Ok(AdminCmdOutcome::NotRegistered),
        Some(response) => {
            warn!(
                status = response.status_code.code(),
                "admin cmd relay answered with unexpected status"
            );
            Ok(AdminCmdOutcome::NoAnswer)
        }
        None => Ok(AdminCmdOutcome::NoAnswer),
    }
}

pub struct DialogStateReceiverGuard {
    pub(super) dialog_layer: Arc<DialogLayer>,
    pub(super) receiver: Option<DialogStateReceiver>,
    pub(super) dialog_id: Option<DialogId>,
}

impl DialogStateReceiverGuard {
    pub fn new(dialog_layer: Arc<DialogLayer>, receiver: DialogStateReceiver) -> Self {
        Self {
            dialog_layer,
            receiver: Some(receiver),
            dialog_id: None,
        }
    }
    pub async fn recv(&mut self) -> Option<DialogState> {
        let receiver = self.receiver.as_mut()?;
        let state = receiver.recv().await;
        if let Some(ref s) = state {
            self.dialog_id = Some(s.id().clone());
        }
        state
    }

    pub fn take_receiver(&mut self) -> Option<DialogStateReceiver> {
        self.receiver.take()
    }

    pub fn disarm(&mut self) {
        self.dialog_id = None;
    }

    pub fn set_dialog_id(&mut self, dialog_id: DialogId) {
        self.dialog_id = Some(dialog_id);
    }

    fn take_dialog(&mut self) -> Option<Dialog> {
        let id = self.dialog_id.take()?;

        if let Some(dialog) = self.dialog_layer.get_dialog(&id) {
            info!(%id, "dialog removed on  drop");
            self.dialog_layer.remove_dialog(&id);
            return Some(dialog);
        }
        None
    }

}

impl Drop for DialogStateReceiverGuard {
    fn drop(&mut self) {
        if let Some(dialog) = self.take_dialog() {
            if tokio::runtime::Handle::try_current().is_ok() {
                crate::utils::spawn(async move {
                    if let Err(e) = dialog.hangup().await {
                        warn!(id=%dialog.id(), "error hanging up dialog on drop: {}", e);
                    }
                });
            }
        }
    }
}

pub struct ServerDialogGuard {
    pub dialog_layer: Arc<DialogLayer>,
    pub id: DialogId,
}

impl ServerDialogGuard {
    pub fn new(dialog_layer: Arc<DialogLayer>, id: DialogId) -> Self {
        Self { dialog_layer, id }
    }
}

impl Drop for ServerDialogGuard {
    fn drop(&mut self) {
        let dlg = match self.dialog_layer.get_dialog(&self.id) {
            Some(dlg) => {
                self.dialog_layer.remove_dialog(&self.id);
                match dlg {
                    Dialog::Invite(dlg) => dlg,
                    _ => return,
                }
            }
            _ => return,
        };
        let state = dlg.state();
        if state.is_terminated() {
            return;
        }

        if tokio::runtime::Handle::try_current().is_ok() {
            crate::utils::spawn(async move {
                if state.can_cancel() {
                    dlg.reject(None, None).ok();
                } else {
                    dlg.bye_with_headers(None).await.ok();
                }
            });
        }
    }
}

pub struct ClientDialogGuard {
    pub dialog_layer: Arc<DialogLayer>,
    pub id: DialogId,
}

impl ClientDialogGuard {
    pub fn new(dialog_layer: Arc<DialogLayer>, id: DialogId) -> Self {
        Self { dialog_layer, id }
    }

    pub fn id(&self) -> &DialogId {
        &self.id
    }
}

impl Drop for ClientDialogGuard {
    fn drop(&mut self) {
        let dlg = match self.dialog_layer.get_dialog(&self.id) {
            Some(dlg) => {
                debug!(call_id = %self.id.call_id, leg_id = %self.id, %self.id, state = %dlg.state(), "client dialog removed on drop");
                self.dialog_layer.remove_dialog(&self.id);
                dlg
            }
            None => return,
        };

        if dlg.state().is_terminated() {
            return;
        }

        // Guard like the sibling Drop impls: `tokio::spawn` panics outside a
        // runtime (unit tests, process teardown ordering).
        if tokio::runtime::Handle::try_current().is_ok() {
            crate::utils::spawn(async move {
                if let Err(e) = dlg.hangup().await {
                    warn!(call_id = %dlg.id().call_id, leg_id = %dlg.id(), id=%dlg.id(), "error hanging up client dialog on drop: {}", e);
                }
            });
        }
    }
}

pub fn spawn_client_dialog_guard(
    dialog_layer: Arc<DialogLayer>,
    dialog_id: DialogId,
    mut watch_rx: watch::Receiver<Option<DialogState>>,
) {
    crate::utils::spawn(async move {
        let _guard = ClientDialogGuard::new(dialog_layer, dialog_id);
        loop {
            if watch_rx.changed().await.is_err() {
                break;
            }
            let state = watch_rx.borrow();
            if state
                .as_ref()
                .map_or(true, |s| matches!(s, DialogState::Terminated(..)))
            {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dialog_guard_log_correlation_preserves_complete_sip_call_id() {
        use crate::proxy::tests::common::{create_test_request, create_test_server, create_transaction};
        use rsipstack::sip::prelude::HeadersExt;

        let (logs, _log_guard, _interest) = crate::log_capture::LogCapture::start();
        let (server, _) = create_test_server().await;
        let request = create_test_request(rsipstack::sip::Method::Invite, "alice", None, "example.test", None);
        let call_id = request.call_id_header().unwrap().value().to_string();
        let (tx, _endpoint) = create_transaction(request).await;
        let (state_tx, _state_rx) = server.dialog_layer.new_dialog_state_channel();
        let dialog = server.dialog_layer.get_or_create_server_invite(&tx, state_tx, None, None).unwrap();
        let id = dialog.id();
        drop(ClientDialogGuard::new(server.dialog_layer.clone(), id.clone()));
        assert!(server.dialog_layer.get_dialog(&id).is_none());
        let text = logs.text();
        let removed = text.lines().find(|line| line.contains("client dialog removed on drop")).unwrap();
        assert!(removed.contains(&format!("call_id={call_id}")), "{removed}");
        assert!(logs.search(&call_id).await.iter()
            .any(|line| line.contains("client dialog removed on drop")));
        server.cancel_token.cancel();
    }

    #[tokio::test]
    async fn send_pager_message_to_aor_delivers_out_of_dialog_and_pins_contact() {
        use crate::call::Location;
        use crate::proxy::tests::common::create_test_server;
        use rsipstack::sip::prelude::{HeadersExt, ToTypedHeader};
        use rsipstack::sip::{Header, Method, Response, SipMessage, StatusCode, Transport, Version};
        use rsipstack::transport::SipAddr;

        let (server, _rx) = create_test_server().await;
        for addr in server.endpoint.inner.transport_layer.get_addrs() {
            server.endpoint.inner.transport_layer.del_transport(&addr);
        }
        let transport = rsipstack::transport::udp::UdpConnection::create_connection(
            "127.0.0.1:0".parse().unwrap(),
            None,
            None,
        )
        .await
        .unwrap();
        server
            .endpoint
            .inner
            .transport_layer
            .add_transport(transport.into());
        let server_task = {
            let server = server.clone();
            tokio::spawn(async move {
                server.endpoint.serve().await;
            })
        };

        let phone_a = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let phone_a_addr = phone_a.local_addr().unwrap();
        let phone_b = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let phone_b_addr = phone_b.local_addr().unwrap();

        let aor: rsipstack::sip::Uri = "sip:1001@pbx.example.org".parse().unwrap();
        let loc_a = Location {
            aor: "sip:1001@192.168.1.20:5060;ob".parse().unwrap(),
            expires: 300,
            destination: Some(SipAddr {
                r#type: Some(Transport::Udp),
                addr: phone_a_addr.into(),
            }),
            registered_aor: Some(aor.clone()),
            ..Default::default()
        };
        let loc_b = Location {
            aor: "sip:1001@192.168.1.21:5060;ob".parse().unwrap(),
            expires: 300,
            destination: Some(SipAddr {
                r#type: Some(Transport::Udp),
                addr: phone_b_addr.into(),
            }),
            registered_aor: Some(aor.clone()),
            ..Default::default()
        };
        server.locator.register("1001", Some("pbx.example.org"), loc_a).await.unwrap();
        server.locator.register("1001", Some("pbx.example.org"), loc_b).await.unwrap();

        // Responder for phone A: verify out-of-dialog MESSAGE and reply 200 OK.
        let phone_a_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let (n, peer) = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                phone_a.recv_from(&mut buf),
            )
            .await
            .expect("phone A should receive MESSAGE")
            .unwrap();
            let SipMessage::Request(req) = SipMessage::try_from(&buf[..n]).unwrap() else {
                panic!("expected SIP request");
            };
            assert_eq!(req.method, Method::Message);
            assert_eq!(req.cseq_header().unwrap().typed().unwrap().method, Method::Message);
            assert_eq!(req.uri.to_string(), "sip:1001@192.168.1.20:5060;ob");
            let from = req.from_header().unwrap().typed().unwrap();
            assert_eq!(from.uri.to_string(), "sip:ussd@pbx.example.org");
            assert!(from.tag().is_some(), "From must have a tag");
            let to = req.to_header().unwrap().typed().unwrap();
            assert_eq!(to.uri.to_string(), "sip:1001@pbx.example.org");
            assert!(to.tag().is_none(), "Out-of-dialog MESSAGE To must not have a tag");
            assert_eq!(std::str::from_utf8(&req.body).unwrap(), "Balans 3.09 grn");

            let resp = Response {
                status_code: StatusCode::OK,
                version: Version::V2,
                headers: vec![
                    Header::Via(req.via_header().unwrap().clone()),
                    Header::From(req.from_header().unwrap().clone()),
                    Header::To(req.to_header().unwrap().clone()),
                    Header::CallId(req.call_id_header().unwrap().clone()),
                    Header::CSeq(req.cseq_header().unwrap().clone()),
                    Header::ContentLength(0u32.into()),
                ]
                .into(),
                body: vec![],
                wire_reason: None,
            };
            phone_a
                .send_to(resp.to_string().as_bytes(), peer)
                .await
                .unwrap();
        });

        let pinned = format!("sip:1001@{phone_a_addr}");
        let outcome = send_pager_message_to_aor(
            &server,
            "sip:1001@pbx.example.org",
            Some("sip:ussd@pbx.example.org"),
            Some(&pinned),
            "text/plain; charset=utf-8",
            b"Balans 3.09 grn",
            std::time::Duration::from_secs(3),
        )
        .await
        .expect("pager message should succeed");

        phone_a_task.await.unwrap();
        assert_eq!(outcome.sip_status, 200);
        assert_eq!(outcome.contact, pinned);

        // Phone B must NOT have received anything when pinned to phone A.
        let mut buf_b = vec![0u8; 512];
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(150),
                phone_b.recv_from(&mut buf_b),
            )
            .await
            .is_err(),
            "phone B should not receive MESSAGE pinned to phone A"
        );

        // Unregistered AOR returns NotRegistered.
        let err = send_pager_message_to_aor(
            &server,
            "sip:9999@pbx.example.org",
            None,
            None,
            "text/plain",
            b"hi",
            std::time::Duration::from_millis(200),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PagerSendError::NotRegistered(_)));

        // Unresponsive contact returns Timeout.
        let pinned_b = format!("sip:1001@{phone_b_addr}");
        let err = send_pager_message_to_aor(
            &server,
            "sip:1001@pbx.example.org",
            None,
            Some(&pinned_b),
            "text/plain",
            b"hi",
            std::time::Duration::from_millis(200),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PagerSendError::Timeout(_)));

        server.cancel_token.cancel();
        server_task.abort();
    }

    #[test]
    fn location_matches_contact_respects_transport() {
        use crate::call::Location;
        use rsipstack::sip::Transport;
        use rsipstack::transport::SipAddr;

        let udp_loc = Location {
            aor: "sip:1001@192.168.1.20:5060".parse().unwrap(),
            destination: Some(SipAddr {
                r#type: Some(Transport::Udp),
                addr: "203.0.113.10:5060".parse::<std::net::SocketAddr>().unwrap().into(),
            }),
            ..Default::default()
        };
        let tcp_loc = Location {
            aor: "sip:1001@192.168.1.20:5060;transport=tcp".parse().unwrap(),
            destination: Some(SipAddr {
                r#type: Some(Transport::Tcp),
                addr: "203.0.113.10:5060".parse::<std::net::SocketAddr>().unwrap().into(),
            }),
            ..Default::default()
        };

        assert_eq!(effective_contact_string(&udp_loc), "sip:1001@203.0.113.10:5060");
        assert!(
            effective_contact_string(&tcp_loc)
                .eq_ignore_ascii_case("sip:1001@203.0.113.10:5060;transport=tcp")
        );

        assert!(location_matches_contact(&tcp_loc, "sip:1001@203.0.113.10:5060;transport=tcp"));
        assert!(location_matches_contact(&tcp_loc, "SIP:1001@203.0.113.10:5060;TRANSPORT=TCP"));
        assert!(!location_matches_contact(&udp_loc, "sip:1001@203.0.113.10:5060;transport=tcp"));
        assert!(location_matches_contact(&udp_loc, "sip:1001@203.0.113.10:5060;transport=udp"));
        assert!(location_matches_contact(&udp_loc, "sip:1001@203.0.113.10:5060"));
        assert!(!location_matches_contact(&tcp_loc, "sip:1001@203.0.113.10:5060"));
        assert!(!location_matches_contact(&tcp_loc, "sip:1001@203.0.113.10:5060;transport=udp"));
        assert!(!location_matches_contact(&udp_loc, "sips:1001@203.0.113.10:5060"));
    }
}
