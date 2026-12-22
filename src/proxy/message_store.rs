use super::{
    auth::AuthError,
    locator::StreamBindingLiveness,
    server::{SipServerInner, SipServerRef},
};
use crate::{
    call::{Location, TrunkContext, sip::UserMessage},
    config::MessageStoreConfig,
    models::stored_message::{ActiveModel, Column, Entity, Model},
};
use anyhow::Result;
use dashmap::{DashMap, mapref::entry::Entry};
use futures::{StreamExt, stream::FuturesUnordered};
use rsipstack::{
    sip::{HeadersExt, Response, StatusCode, ToTypedHeader, Uri},
    transaction::transaction::Transaction,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr,
    EntityTrait, ExprTrait, IsolationLevel, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
    Set, TransactionTrait, sea_query::Expr,
};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// The inbound relay must persist and return 202 within the incoming
/// transaction, so live delivery gets a short response budget.
const INBOUND_RELAY_TIMEOUT: Duration = Duration::from_secs(5);

/// A drain re-originates a fresh transaction that nothing waits on. A handset
/// whose SIP stack is still booting after an app restart can take longer than
/// the inbound budget to answer; a wider window avoids kept-but-delivered
/// duplicates.
const DRAIN_DELIVERY_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Recipient {
    user: String,
    domain: String,
}

impl Recipient {
    fn from_uri(uri: &Uri) -> Option<Self> {
        Some(Self {
            user: uri.user().filter(|user| !user.is_empty())?.to_owned(),
            domain: uri.host().to_string().to_ascii_lowercase(),
        })
    }

    fn filter(&self) -> sea_orm::Condition {
        sea_orm::Condition::all()
            .add(Column::ToUser.eq(&self.user))
            .add(Column::ToDomain.eq(&self.domain))
    }
}

pub(crate) struct MessageStore {
    db: DatabaseConnection,
    // A second fresh registration during a drain requests one more pass.
    // Only the registration's node drains its contacts. The DB is shared
    // across nodes and instance_id records the enqueuing node for future sweeps.
    draining: DashMap<Recipient, bool>,
}

impl MessageStore {
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self {
            db,
            draining: DashMap::new(),
        }
    }

    async fn enqueue(
        &self,
        recipient: &Recipient,
        message: &UserMessage<'_>,
        config: &MessageStoreConfig,
        received_at: i64,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        let ttl_ms = config.expiration_secs.saturating_mul(1_000);
        let expires_at = received_at.saturating_add(i64::try_from(ttl_ms).unwrap_or(i64::MAX));

        // Keep expiry, eviction and acceptance in one transaction, including
        // writers using the same database from other PBX nodes.
        // SQLite's default is serializable and its isolation level cannot be
        // set per transaction. The expiry delete acquires its writer lock.
        let isolation = (self.db.get_database_backend() != DbBackend::Sqlite)
            .then_some(IsolationLevel::Serializable);
        let tx = self.db.begin_with_config(isolation, None).await?;
        Entity::delete_many()
            .filter(recipient.filter())
            .filter(Column::ExpiresAt.lte(now))
            .exec(&tx)
            .await?;
        let count = Entity::find().filter(recipient.filter()).count(&tx).await?;
        if count >= config.max_messages_per_user as u64 {
            self.drop_oldest_for(
                &tx,
                recipient,
                count + 1 - config.max_messages_per_user as u64,
            )
            .await?;
        }
        ActiveModel {
            instance_id: Set(crate::utils::instance_id()),
            to_user: Set(recipient.user.clone()),
            to_domain: Set(recipient.domain.clone()),
            from_uri: Set(message.from.value().to_owned()),
            to_uri: Set(message.to.to_string()),
            content_type: Set(message.content_type.map(str::to_owned)),
            body: Set(message.body.to_vec()),
            received_at: Set(received_at),
            expires_at: Set(expires_at),
            ..Default::default()
        }
        .insert(&tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn pending_for(&self, recipient: &Recipient) -> Result<Vec<Model>, DbErr> {
        Entity::find()
            .filter(recipient.filter())
            .filter(Column::ExpiresAt.gt(chrono::Utc::now().timestamp_millis()))
            .order_by_asc(Column::ReceivedAt)
            .order_by_asc(Column::Id)
            .all(&self.db)
            .await
    }

    async fn delete(&self, id: i64) -> Result<(), DbErr> {
        Entity::delete_by_id(id).exec(&self.db).await?;
        Ok(())
    }

    async fn bump_attempt(&self, id: i64) -> Result<(), DbErr> {
        Entity::update_many()
            .col_expr(Column::Attempts, Expr::col(Column::Attempts).add(1))
            .col_expr(
                Column::LastAttemptAt,
                Expr::value(chrono::Utc::now().timestamp_millis()),
            )
            .filter(Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    async fn purge_expired(&self, now: i64) -> Result<(), DbErr> {
        Entity::delete_many()
            .filter(Column::ExpiresAt.lte(now))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    async fn count_for(&self, recipient: &Recipient) -> Result<u64, DbErr> {
        Entity::find()
            .filter(recipient.filter())
            .count(&self.db)
            .await
    }

    async fn drop_oldest_for(
        &self,
        tx: &DatabaseTransaction,
        recipient: &Recipient,
        count: u64,
    ) -> Result<(), DbErr> {
        let oldest = Entity::find()
            .select_only()
            .column(Column::Id)
            .filter(recipient.filter())
            .order_by_asc(Column::ReceivedAt)
            .order_by_asc(Column::Id)
            .limit(count)
            .into_tuple::<i64>()
            .all(tx)
            .await?;
        Entity::delete_many()
            .filter(Column::Id.is_in(oldest))
            .exec(tx)
            .await?;
        Ok(())
    }
}

pub(super) fn is_control_content_type(content_type: Option<&str>) -> bool {
    let mime = content_type
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    [
        crate::call::sip::ADMIN_CMD_CT,
        crate::call::sip::ADMIN_CMD_RELAY_CT,
        crate::call::sip::ADMIN_CMD_ANSWER_CT,
        crate::call::sip::CALL_LEG_EVENT_CT,
    ]
    .iter()
    .any(|control| mime.is_some_and(|mime| mime.eq_ignore_ascii_case(control)))
}

pub(super) async fn handle_message(
    server: &SipServerInner,
    tx: &mut Transaction,
    cookie: &crate::call::TransactionCookie,
    content_type: Option<&str>,
) -> Result<bool> {
    let config = server.proxy_config.load_full();
    let Some(config) = config
        .message_store
        .as_ref()
        .filter(|config| config.enabled)
    else {
        return Ok(false);
    };
    if is_control_content_type(content_type) || cookie.get_extension::<TrunkContext>().is_some() {
        return Ok(false);
    }

    let received_at = chrono::Utc::now().timestamp_millis();
    let uri = &tx.original.uri;
    let Some(recipient) = Recipient::from_uri(uri) else {
        return Ok(false);
    };
    if !server.is_same_realm(&uri.host_with_port.to_string()).await {
        return Ok(false);
    }
    match server
        .user_backend
        .get_user(&recipient.user, Some(&recipient.domain), Some(&tx.original))
        .await
    {
        Ok(Some(user)) if user.enabled => {}
        Ok(_) | Err(AuthError::NotFound | AuthError::Disabled) => return Ok(false),
        Err(error) => return Err(error.into()),
    }

    let max_forwards = tx
        .original
        .max_forwards_header()
        .ok()
        .and_then(|h| h.value().parse::<u32>().ok());
    if max_forwards == Some(0) {
        tx.reply(StatusCode::TooManyHops).await?;
        return Ok(true);
    }
    let from = tx.original.from_header()?;
    from.typed()?;
    let message = UserMessage {
        from: from.clone(),
        to: uri.clone(),
        content_type,
        body: tx.original.body(),
        max_forwards: max_forwards.map(|value| value - 1),
    };
    if let Some(response) = deliver(server, &recipient, &message, false).await? {
        tx.reply(response.status_code).await?;
        return Ok(true);
    }

    if message.body.len() > config.max_body_bytes {
        tx.reply(StatusCode::RequestEntityTooLarge).await?;
        return Ok(true);
    }
    let Some(store) = server
        .message_store
        .as_ref()
        .filter(|_| config.max_messages_per_user > 0)
    else {
        tx.reply(StatusCode::ServiceUnavailable).await?;
        return Ok(true);
    };
    let bytes = message.body.len();
    store
        .enqueue(&recipient, &message, config, received_at)
        .await?;
    info!(
        to_user = %recipient.user,
        to_domain = %recipient.domain,
        bytes,
        "Queued SIP MESSAGE for offline delivery"
    );
    tx.reply(StatusCode::Accepted).await?;
    Ok(true)
}

fn owns_contact(server: &SipServerInner, location: &Location) -> bool {
    server.cluster_self_addr.as_ref().is_none_or(|local| {
        location
            .home_proxy
            .as_ref()
            .is_none_or(|home| home.addr == local.addr)
    })
}

async fn deliver(
    server: &SipServerInner,
    recipient: &Recipient,
    message: &UserMessage<'_>,
    local_only: bool,
) -> Result<Option<Response>> {
    let wait = if local_only {
        DRAIN_DELIVERY_TIMEOUT
    } else {
        INBOUND_RELAY_TIMEOUT
    };
    let liveness = StreamBindingLiveness::attached(server.endpoint.inner.clone());
    let mut attempts = FuturesUnordered::new();
    for location in server.locator.lookup(&message.to).await? {
        let Some(destination) = location.destination.as_ref() else {
            continue;
        };
        if location.is_expired_at(Instant::now())
            || location.outbound_trunk.is_some()
            || location
                .registered_aor
                .as_ref()
                .and_then(Recipient::from_uri)
                .as_ref()
                != Some(recipient)
            || (local_only && !owns_contact(server, &location))
            || liveness.has_live_stream_connection(destination) == Some(false)
        {
            continue;
        }
        attempts.push(async move { message.send_to(server, &location, wait).await });
    }

    let mut rejection = None;
    while let Some(result) = attempts.next().await {
        match result {
            Ok(Some(response)) if (200..300).contains(&response.status_code.code()) => {
                return Ok(Some(response));
            }
            Ok(Some(response)) if rejection.is_none() => rejection = Some(response),
            Err(error) => warn!(%error, "SIP MESSAGE delivery transport failed"),
            _ => {}
        }
    }
    Ok(rejection)
}

pub(super) fn on_registration(server: &SipServerRef, location: &Location) {
    let config = server.proxy_config.load();
    if !config
        .message_store
        .as_ref()
        .is_some_and(|config| config.enabled)
        || !owns_contact(server, location)
    {
        return;
    }
    let (Some(store), Some(recipient)) = (
        &server.message_store,
        location
            .registered_aor
            .as_ref()
            .and_then(Recipient::from_uri),
    ) else {
        return;
    };

    match store.draining.entry(recipient.clone()) {
        Entry::Occupied(mut entry) => {
            entry.insert(true);
            return;
        }
        Entry::Vacant(entry) => {
            entry.insert(false);
        }
    }

    let server = server.clone();
    crate::utils::spawn(async move {
        let store = server.message_store.as_ref().expect("message store exists");
        loop {
            let config = server.proxy_config.load_full();
            if let Some(config) = config
                .message_store
                .as_ref()
                .filter(|config| config.enabled)
            {
                let result = tokio::select! {
                    _ = server.cancel_token.cancelled() => Ok(()),
                    result = drain(&server, store, &recipient, config) => result,
                };
                if let Err(error) = result {
                    warn!(to_user = %recipient.user, to_domain = %recipient.domain, %error, "SIP MESSAGE drain failed");
                }
            }
            if let Entry::Occupied(mut entry) = store.draining.entry(recipient.clone()) {
                if *entry.get() && !server.cancel_token.is_cancelled() {
                    entry.insert(false);
                    continue;
                }
                entry.remove();
            }
            break;
        }
    });
}

async fn drain(
    server: &SipServerInner,
    store: &MessageStore,
    recipient: &Recipient,
    config: &MessageStoreConfig,
) -> Result<()> {
    if store.count_for(recipient).await? == 0 {
        return Ok(());
    }
    tokio::time::sleep(Duration::from_millis(config.delivery_delay_ms)).await;
    store
        .purge_expired(chrono::Utc::now().timestamp_millis())
        .await?;
    let pending = store.pending_for(recipient).await?;
    if pending.is_empty() {
        return Ok(());
    }
    info!(to_user = %recipient.user, to_domain = %recipient.domain, pending = pending.len(), "Draining stored SIP messages");
    let mut delivered = 0;
    for row in pending {
        if delivered > 0 {
            tokio::time::sleep(Duration::from_millis(config.delivery_pace_ms)).await;
        }
        if row.expires_at <= chrono::Utc::now().timestamp_millis() {
            store.delete(row.id).await?;
            continue;
        }
        // A concurrent enqueue may have evicted this row while we paced.
        if Entity::find_by_id(row.id).count(&store.db).await? == 0 {
            continue;
        }
        let message = UserMessage {
            from: row.from_uri.into(),
            to: row.to_uri.parse()?,
            content_type: row.content_type.as_deref(),
            body: &row.body,
            max_forwards: None,
        };
        let response = deliver(server, recipient, &message, true).await;
        if matches!(&response, Ok(Some(r)) if (200..300).contains(&r.status_code.code())) {
            store.delete(row.id).await?;
            delivered += 1;
            info!(message_id = row.id, to_user = %recipient.user, to_domain = %recipient.domain, "Delivered stored SIP MESSAGE");
        } else {
            store.bump_attempt(row.id).await?;
            if let Err(error) = response {
                warn!(message_id = row.id, %error, "Could not resolve stored SIP MESSAGE delivery");
            }
            break;
        }
    }
    let kept = store.count_for(recipient).await?;
    info!(to_user = %recipient.user, to_domain = %recipient.domain, delivered, kept, "Finished stored SIP MESSAGE drain");
    Ok(())
}

#[cfg(test)]
mod tests;
