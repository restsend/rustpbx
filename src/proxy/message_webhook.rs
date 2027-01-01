use super::server::SipServerInner;
use crate::call::cookie::AuthenticatedSipUser;
use crate::call::{TransactionCookie, sip::send_pager_message_to_aor};
use anyhow::Result;
use rsipstack::sip::StatusCode;
use rsipstack::transaction::transaction::Transaction;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::Semaphore;

const MAX_REQUEST_BYTES: usize = 4096;
const MAX_REPLY_BYTES: usize = 1400;

static AVAILABLE: Semaphore = Semaphore::const_new(4);
static ROUTE: LazyLock<Option<(String, reqwest::Url)>> = LazyLock::new(|| {
    let extension = std::env::var("RUSTPBX_MESSAGE_EXTENSION").ok()?;
    let endpoint = reqwest::Url::parse(&std::env::var("RUSTPBX_MESSAGE_WEBHOOK").ok()?).ok()?;
    if extension.is_empty() || !extension.bytes().all(|b| b.is_ascii_digit())
        || endpoint.scheme() != "http" || endpoint.host_str() != Some("127.0.0.1")
        || !endpoint.username().is_empty() || endpoint.password().is_some()
    {
        return None;
    }
    Some((extension, endpoint))
});
static HTTP: LazyLock<Result<reqwest::Client, reqwest::Error>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
});

pub(super) fn is_bot_extension(user: &str) -> bool {
    ROUTE.as_ref().is_some_and(|(extension, _)| extension == user)
}

pub(super) async fn group_reply(text: &str) -> Result<String> {
    let (_, endpoint) = ROUTE.as_ref().ok_or_else(|| anyhow::anyhow!("Webhook disabled"))?;
    let http = HTTP.as_ref().map_err(|error| anyhow::anyhow!("{error}"))?;
    let _permit = AVAILABLE.try_acquire()?;
    let mut response = http.post(endpoint.clone()).json(&serde_json::json!({"text": text})).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(chunk.len() <= MAX_REPLY_BYTES - bytes.len(), "Chat reply too large");
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8(bytes)?)
}

pub(super) async fn requires_authentication(
    server: &SipServerInner,
    request: &rsipstack::sip::Request,
) -> bool {
    ROUTE.as_ref().is_some_and(|(extension, _)| request.uri.user() == Some(extension.as_str()))
        && request.method == rsipstack::sip::Method::Message
        && server.is_same_realm(&request.uri.host().to_string()).await
}

fn content_is(value: &str, mime: &str) -> bool {
    value
        .split(';')
        .next()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(mime))
}

pub(super) fn message_text<'a>(content_type: &str, data: &'a str) -> Option<&'a str> {
    let text = if content_is(content_type, "text/plain") {
        data
    } else if content_is(content_type, "message/cpim") {
        // CPIM has its own addressing block. Only the authenticated SIP
        // transaction determines where to send a reply.
        let (_, mime) = data.split_once("\r\n\r\n")?;
        let (headers, body) = mime.split_once("\r\n\r\n")?;
        let mime_type = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("Content-Type"))?
            .1;
        if !content_is(mime_type, "text/plain") {
            return None;
        }
        body
    } else {
        return None;
    };
    let text = text.trim();
    (!text.is_empty()).then_some(text)
}

pub(super) async fn handle(
    server: &Arc<SipServerInner>,
    tx: &mut Transaction,
    cookie: &TransactionCookie,
    content_type: Option<&str>,
) -> Result<bool> {
    let content_type = content_type.unwrap_or_default();
    if !(content_is(content_type, "text/plain") || content_is(content_type, "message/cpim"))
        || !requires_authentication(server, &tx.original).await
    {
        return Ok(false);
    }
    let Some((extension, endpoint)) = ROUTE.as_ref() else { return Ok(false); };
    let Some(user) = cookie.get_user().filter(|user| {
        user.enabled
            && user.username != *extension
            && !user.username.is_empty()
            && user.username.bytes().all(|byte| byte.is_ascii_digit())
            && cookie.get_extension::<AuthenticatedSipUser>().is_some()
    }) else {
        tx.reply(StatusCode::Forbidden).await?;
        return Ok(true);
    };
    let bytes = tx.original.body();
    let text = (bytes.len() <= MAX_REQUEST_BYTES)
        .then(|| std::str::from_utf8(bytes).ok())
        .flatten()
        .and_then(|data| message_text(content_type, data));
    let Some(text) = text else {
        tx.reply(StatusCode::BadRequest).await?;
        return Ok(true);
    };
    let (Ok(http), Ok(permit)) = (HTTP.as_ref(), AVAILABLE.try_acquire()) else {
        tx.reply(StatusCode::ServiceUnavailable).await?;
        return Ok(true);
    };

    let local_realm = tx.original.uri.host().to_string();
    let caller = format!("sip:{}@{}", user.username, local_realm);
    let sender = format!("sip:{extension}@{local_realm}");
    let text = text.to_owned();
    tx.reply(StatusCode::OK).await?;

    let server = Arc::clone(server);
    tokio::spawn(async move {
        let _permit = permit;
        let result: Result<()> = async {
            let mut response = http
                .post(endpoint.clone())
                .json(&serde_json::json!({"text": text}))
                .send()
                .await?
                .error_for_status()?;
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                anyhow::ensure!(
                    chunk.len() <= MAX_REPLY_BYTES - body.len(),
                    "SIP message webhook reply too large"
                );
                body.extend_from_slice(&chunk);
            }
            anyhow::ensure!(
                !std::str::from_utf8(&body)?.trim().is_empty(),
                "SIP message webhook reply was empty"
            );
            let outcome = send_pager_message_to_aor(
                &server, &caller, Some(&sender), None, "text/plain; charset=utf-8",
                &body, Duration::from_secs(5),
            )
            .await
            .map_err(|error| anyhow::anyhow!("SIP delivery failed: {error:?}"))?;
            anyhow::ensure!((200..300).contains(&outcome.sip_status), "SIP reply rejected");
            Ok(())
        }
        .await;
        if result.is_err() {
            tracing::warn!("SIP message webhook reply could not be delivered");
        }
    });
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::message_text;

    #[test]
    fn accepts_plain_and_cpim_text() {
        assert_eq!(message_text("Text/Plain; charset=utf-8", " hi "), Some("hi"));
        let cpim = "From: <sip:arbitrary@example.org>\r\n\r\nContent-Type: text/plain\r\n\r\nHello";
        assert_eq!(message_text("message/cpim", cpim), Some("Hello"));
        assert_eq!(message_text("message/cpim", "invalid"), None);
        assert_eq!(message_text("text/html", "<b>hi</b>"), None);
    }
}
