use super::locator::{
    ActiveRegistrationSnapshot, Locator, LocatorEvent, LocatorEventLock, LocatorEventSender, RealmChecker,
    UNREGISTER_GRACE_SECS, choose_registered_aor, invalid_host_fallback, is_local_realm,
    is_location_expired, locations_without_active_bindings, now_epoch_secs,
    sort_locations_by_recency,
};
use crate::call::{LOCATOR_EXPIRE_GRACE_SECS, Location};
use anyhow::Result;
use async_trait::async_trait;
use rsipstack::transport::SipAddr;
use sea_orm::{
    ActiveModelTrait, Database, QueryOrder, QuerySelect, Set, TransactionTrait, entity::prelude::*,
};
pub use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{
    big_integer, boolean, string_len, string_len_null, timestamp_with_time_zone as timestamp,
};
use sea_orm_migration::sea_query::ColumnDef as MigrationColumnDef;
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

mod mysql_locks;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
// ... (rest of the model)
#[sea_orm(table_name = "rustpbx_locations")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = true)]
    pub id: i64,
    pub aor: String,
    pub expires: i64,
    pub username: String,
    pub realm: String,
    pub destination: String,
    pub transport: String,
    pub last_modified: i64,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    pub supports_webrtc: bool,
    pub user_agent: Option<String>,
    pub instance_id: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}
impl ActiveModelBehavior for ActiveModel {}
impl Entity {}

/// Database backed Locator implementation using SeaORM
pub struct DbLocator {
    db: DatabaseConnection,
    realm_checker: Mutex<Option<RealmChecker>>,
    event_sender: Mutex<Option<LocatorEventSender>>,
    event_lock: Mutex<Option<LocatorEventLock>>,
    mysql_registrations: Option<DatabaseConnection>,
}

struct PersistedRegistration {
    row_id: i64,
    username: String,
    realm: String,
    destination: String,
    refreshed_epoch: i64,
    is_refresh: bool,
}

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(Entity)
                    .if_not_exists()
                    .col(
                        MigrationColumnDef::new(Column::Id)
                            .big_integer()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(string_len(Column::Aor, 255).not_null())
                    .col(big_integer(Column::Expires).not_null())
                    .col(string_len(Column::Username, 200).not_null())
                    .col(string_len_null(Column::Realm, 200))
                    .col(string_len(Column::Destination, 255).not_null())
                    .col(string_len(Column::Transport, 32).not_null())
                    .col(big_integer(Column::LastModified).not_null())
                    .col(
                        timestamp(Column::CreatedAt)
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .col(
                        timestamp(Column::UpdatedAt)
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .col(boolean(Column::SupportsWebrtc).not_null().default(false))
                    .col(MigrationColumnDef::new(Column::UserAgent).text().null())
                    .to_owned(),
            )
            .await?;

        if !manager
            .has_index("rustpbx_locations", "idx_locations_realm_username")
            .await?
        {
            manager
                .create_index(
                    Index::create()
                        .table(Entity)
                        .name("idx_locations_realm_username")
                        .col(Column::Realm)
                        .col(Column::Username)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .table(Entity)
                    .name("idx_locations_realm_username")
                    .to_owned(),
            )
            .await?;

        manager
            .drop_table(Table::drop().table(Entity).to_owned())
            .await
    }
}

#[derive(DeriveMigrationName)]
pub struct MigrationAddInstanceId;

#[async_trait::async_trait]
impl MigrationTrait for MigrationAddInstanceId {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if !manager
            .has_column("rustpbx_locations", "instance_id")
            .await?
        {
            manager
                .alter_table(
                    Table::alter()
                        .table(Entity)
                        .add_column(string_len_null(Column::InstanceId, 255))
                        .to_owned(),
                )
                .await?;

            if !manager
                .has_index("rustpbx_locations", "idx_locations_instance")
                .await?
            {
                manager
                    .create_index(
                        Index::create()
                            .table(Entity)
                            .name("idx_locations_instance_id")
                            .col(Column::InstanceId)
                            .to_owned(),
                    )
                    .await?;
            }
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager
            .has_column("rustpbx_locations", "instance_id")
            .await?
        {
            manager
                .alter_table(
                    Table::alter()
                        .table(Entity)
                        .drop_column(Column::InstanceId)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}

/// Widen `rustpbx_locations.user_agent` from VARCHAR(255) to TEXT (the writer
/// appends the proxy marker and AOR, overflowing the bound). Runs on every
/// startup, guarded by an information_schema lookup.
#[derive(DeriveMigrationName)]
pub struct MigrationUserAgentText;

#[async_trait::async_trait]
impl MigrationTrait for MigrationUserAgentText {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        match db.get_database_backend() {
            sea_orm::DbBackend::MySql => {
                let row = db
                    .query_one_raw(sea_orm::Statement::from_string(
                        sea_orm::DbBackend::MySql,
                        "SELECT DATA_TYPE FROM information_schema.COLUMNS \
                         WHERE TABLE_SCHEMA = DATABASE() \
                           AND TABLE_NAME = 'rustpbx_locations' \
                           AND COLUMN_NAME = 'user_agent'",
                    ))
                    .await?;
                if let Some(row) = row {
                    let data_type: String = row.try_get("", "DATA_TYPE")?;
                    if data_type.eq_ignore_ascii_case("varchar") {
                        db.execute_unprepared(
                            "ALTER TABLE rustpbx_locations MODIFY COLUMN user_agent TEXT NULL",
                        )
                        .await?;
                    }
                }
            }
            sea_orm::DbBackend::Postgres => {
                let row = db
                    .query_one_raw(sea_orm::Statement::from_string(
                        sea_orm::DbBackend::Postgres,
                        "SELECT data_type FROM information_schema.columns \
                         WHERE table_name = 'rustpbx_locations' \
                           AND column_name = 'user_agent'",
                    ))
                    .await?;
                if let Some(row) = row {
                    let data_type: String = row.try_get("", "data_type")?;
                    if data_type == "character varying" {
                        // varchar → text is metadata-only in Postgres.
                        db.execute_unprepared(
                            "ALTER TABLE rustpbx_locations ALTER COLUMN user_agent TYPE TEXT",
                        )
                        .await?;
                    }
                }
            }
            // SQLite TEXT affinity: nothing to change.
            _ => {}
        }
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // Locations rows are ephemeral — leave the column wide.
        Ok(())
    }
}

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(Migration {}),
            Box::new(MigrationAddInstanceId {}),
            Box::new(MigrationUserAgentText {}),
        ]
    }
}

impl DbLocator {
    async fn contact_rows(&self, uri: &rsipstack::sip::Uri) -> Result<Vec<Model>> {
        Entity::find()
            .filter(Column::Aor.eq(uri.to_string()))
            .order_by_desc(Column::LastModified)
            .order_by_desc(Column::UpdatedAt)
            .order_by_desc(Column::Id)
            .all(&self.db)
            .await
            .map_err(|e| anyhow::anyhow!("Database error on lookup by aor: {}", e))
    }

    async fn current_binding_query(
        &self,
        username: &str,
        realm: Option<&str>,
    ) -> Option<sea_orm::Select<Entity>> {
        let Some((username, realm)) = self.normalize_identity(username, realm).await else {
            return None;
        };
        use sea_orm::sea_query::{Expr, ExprTrait};

        let now = now_epoch_secs();
        let cutoff = now - LOCATOR_EXPIRE_GRACE_SECS;
        Some(
            Entity::find()
                .filter(Column::Username.eq(username))
                .filter(Column::Realm.eq(realm))
                .filter(
                    Condition::any().add(Column::Expires.lte(0)).add(
                        Expr::col(Column::LastModified)
                            .add(Expr::col(Column::Expires))
                            .gt(cutoff),
                    ),
                )
                // A fresh native engine creates a new Contact; renewing an older
                // Contact must not make it the current desktop again.
                .order_by_desc(Column::Id),
        )
    }

    /// Create a new DbLocator with a database connection
    pub async fn new(url: String) -> Result<Self> {
        Self::new_with_migrate(url, true).await
    }

    /// Test-only handle to the locator's own connection so tests can plant
    /// crafted binding rows (e.g. pre-expired registrations).
    #[cfg(test)]
    pub fn test_connection(&self) -> &DatabaseConnection {
        &self.db
    }

    pub async fn new_with_migrate(url: String, migrate: bool) -> Result<Self> {
        let db = Database::connect(&url)
            .await
            .map_err(|e| anyhow::anyhow!("Database connection error: {}", e))?;
        let db_locator = Self {
            mysql_registrations: mysql_locks::registration_pool(&db),
            db,
            realm_checker: Mutex::new(None),
            event_sender: Mutex::new(None),
            event_lock: Mutex::new(None),
        };
        if migrate {
            info!("Creating DbLocator with migration");
            match db_locator.migrate().await {
                Ok(_) => Ok(db_locator),
                Err(e) => {
                    warn!("migrate locator fail {}", e);
                    Err(e)
                }
            }
        } else {
            info!("Creating DbLocator without migration");
            Ok(db_locator)
        }
    }

    pub async fn migrate(&self) -> Result<()> {
        let manager = SchemaManager::new(&self.db);
        Migration
            .up(&manager)
            .await
            .map_err(|e| anyhow::anyhow!("Migration error (initial): {}", e))?;
        MigrationAddInstanceId
            .up(&manager)
            .await
            .map_err(|e| anyhow::anyhow!("Migration error (add instance_id): {}", e))?;
        MigrationUserAgentText
            .up(&manager)
            .await
            .map_err(|e| anyhow::anyhow!("Migration error (user_agent text): {}", e))?;
        Ok(())
    }

    async fn persist_registration(
        &self,
        conn: &impl ConnectionTrait,
        username: &str,
        realm: Option<&str>,
        location: &Location,
        user_agent: Option<String>,
        check_refresh: bool,
    ) -> Result<Option<PersistedRegistration>> {
        // Default implementation for standard cases:
        let aor = location.aor.to_string();
        let expires = location.expires as i64;
        let Some((username_key, realm_key)) = self.normalize_identity(username, realm).await else {
            return Err(anyhow::anyhow!("Cannot register location without username"));
        };
        let destination = match &location.destination {
            Some(dest) => dest,
            None => {
                return Err(anyhow::anyhow!(
                    "Cannot register location without destination"
                ));
            }
        };
        // Persist the actual network transport used by the destination address.
        // For WebSocket clients this preserves WSS even if Contact uses transport=ws.
        let SipAddr { r#type, addr } = destination;
        let transport = r#type
            .or(location.transport)
            .unwrap_or(rsipstack::sip::transport::Transport::Udp);
        let host = addr.to_string();

        let now = now_epoch_secs();
        let was_registered = if check_refresh && expires > 0 {
            let locations = Entity::find()
                .filter(Column::Username.eq(&username_key))
                .filter(Column::Realm.eq(&realm_key))
                .all(conn).await?;
            locations.into_iter().any(|location| {
                !is_location_expired(location.expires, location.last_modified, now)
            })
        } else {
            false
        };

        if expires <= 0 {
            Entity::delete_many()
                .filter(Column::Username.eq(&username_key))
                .filter(Column::Realm.eq(&realm_key))
                .filter(Column::Aor.eq(&aor))
                .exec(conn)
                .await
                .map_err(|e| anyhow::anyhow!("Database error on register delete: {}", e))?;
            return Ok(None);
        }

        let existing = Entity::find()
            .filter(Column::Username.eq(&username_key))
            .filter(Column::Realm.eq(&realm_key))
            .filter(Column::Aor.eq(&aor))
            .one(conn)
            .await
            .map_err(|e| anyhow::anyhow!("Database error on register lookup: {}", e))?;

        // An instance may use several Contacts for one identity. Keep the
        // previous Contact reachable for in-dialog requests, and order both
        // writes by PK just like disconnect cleanup.
        let mut sibling = if let Some(instance_id) = &location.instance_id {
            Entity::find()
                .filter(Column::InstanceId.eq(instance_id))
                .filter(Column::Username.eq(&username_key))
                .filter(Column::Realm.eq(&realm_key))
                .filter(Column::Aor.ne(&aor))
                .one(conn)
                .await?
                .filter(|row| !is_location_expired(row.expires, row.last_modified, now))
        } else {
            None
        };
        let update_sibling = async |row: Model| -> Result<()> {
            let mut model: ActiveModel = row.into();
            model.destination = Set(host.clone());
            model.transport = Set(transport.to_string());
            model.updated_at = Set(chrono::Utc::now());
            match model.update_without_returning(conn).await {
                Ok(_) | Err(sea_orm::DbErr::RecordNotUpdated) => Ok(()),
                Err(e) => Err(anyhow::anyhow!(
                    "Database error on register instance_id update: {}",
                    e
                )),
            }
        };
        if let Some(row) =
            sibling.take_if(|row| existing.as_ref().is_none_or(|current| row.id < current.id))
        {
            update_sibling(row).await?;
        }

        let now_dt = chrono::Utc::now();
        // Create a new active model with all fields except id
        let fresh_model = || {
            let mut active_model = ActiveModel::new();
            active_model.aor = Set(aor.clone());
            active_model.expires = Set(expires);
            active_model.username = Set(username_key.clone());
            active_model.realm = Set(realm_key.clone());
            active_model.destination = Set(host.clone());
            active_model.transport = Set(transport.to_string());
            active_model.last_modified = Set(now);
            active_model.created_at = Set(now_dt);
            active_model.updated_at = Set(now_dt);
            active_model.supports_webrtc = Set(location.supports_webrtc);
            active_model.user_agent = Set(user_agent.clone());
            active_model.instance_id = Set(location.instance_id.clone());
            active_model
        };

        let row_id = match existing {
            Some(model) => {
                // Update existing record
                let row_id = model.id;
                let mut active_model: ActiveModel = model.into();
                active_model.expires = Set(expires);
                active_model.username = Set(username_key.clone());
                active_model.realm = Set(realm_key.clone());
                active_model.destination = Set(host.clone());
                active_model.aor = Set(aor.clone());
                active_model.transport = Set(transport.to_string());
                active_model.last_modified = Set(now);
                active_model.updated_at = Set(chrono::Utc::now());
                active_model.supports_webrtc = Set(location.supports_webrtc);
                active_model.user_agent = Set(user_agent.clone());
                active_model.instance_id = Set(location.instance_id.clone());

                // Write-only update: MySQL lacks UPDATE RETURNING and the
                // ActiveModelTrait variant would re-select the row after the
                // write; only the id was used and it is already known.
                // RecordNotUpdated on 0 rows keeps the vanished-row fallback.
                match active_model.update_without_returning(conn).await {
                    Ok(_) => row_id,
                    // The row vanished between the lookup and this UPDATE (a
                    // concurrent goodbye/unregister — the same check-then-act
                    // race as the goodbye's lookup→delete, seen from this
                    // side). This REGISTER is a fresh registration, not a
                    // refresh: insert instead of failing the REGISTER with a
                    // 503 and waiting for the client's retry.
                    Err(sea_orm::DbErr::RecordNotUpdated) => {
                        debug!(
                            aor = %aor,
                            "registration row vanished before its refresh — inserting a fresh one"
                        );
                        Entity::insert(fresh_model())
                            .exec(conn)
                            .await
                            .map_err(|e| anyhow::anyhow!("Database error on register insert: {}", e))?
                            .last_insert_id
                    }
                    Err(e) => {
                        return Err(anyhow::anyhow!("Database error on register update: {}", e));
                    }
                }
            }
            None => {
                // Create new record - let the database assign the ID
                Entity::insert(fresh_model())
                    .exec(conn)
                    .await
                    .map_err(|e| anyhow::anyhow!("Database error on register insert: {}", e))?
                    .last_insert_id
            }
        };
        if let Some(row) = sibling {
            update_sibling(row).await?;
        }
        Ok(Some(PersistedRegistration {
            row_id,
            username: username_key,
            realm: realm_key,
            destination: host,
            refreshed_epoch: now,
            is_refresh: was_registered,
        }))
    }

    async fn write_registration(
        &self,
        username: &str,
        realm: Option<&str>,
        location: Location,
        event_lock: Option<&LocatorEventLock>,
    ) -> Result<(Option<tokio::sync::OwnedMutexGuard<()>>, bool)> {
        let user_agent = encode_location_metadata(
            location.user_agent.as_deref(),
            location.home_proxy.as_ref(),
            location.registered_aor.as_ref(),
        );
        let transaction = if let Some(db) = &self.mysql_registrations
            && location.expires > 0
        {
            let mut users = vec![username.trim().to_ascii_lowercase()];
            // Match the URI forms as stored and decoded by the all-realm reader.
            for uri in [
                location.aor.to_string().parse::<rsipstack::sip::Uri>().ok(),
                decode_location_metadata(user_agent.as_deref()).2,
            ].into_iter().flatten() {
                if let Some(user) = stored_aor_user(&uri) {
                    users.push(user.to_ascii_lowercase());
                }
            }
            users.sort_unstable();
            users.dedup();
            Some(mysql_locks::lock_registration_write(db, &users).await?)
        } else {
            None
        };
        // Waiting for a same-identity writer must not hold the node-wide event lock.
        let guard = if let Some(event_lock) = event_lock {
            Some(event_lock.clone().lock_owned().await)
        } else {
            None
        };
        let persisted = if let Some(transaction) = transaction {
            let persisted = self
                .persist_registration(
                    &transaction,
                    username,
                    realm,
                    &location,
                    user_agent,
                    guard.is_some(),
                )
                .await?;
            transaction.commit().await?;
            persisted
        } else {
            self.persist_registration(
                &self.db,
                username,
                realm,
                &location,
                user_agent,
                guard.is_some(),
            )
            .await?
        };
        let refresh = persisted.is_some_and(|registration| {
            debug!(row_id = registration.row_id, username = %registration.username,
                realm = %registration.realm, contact = %location.aor.host_with_port,
                destination = %registration.destination, expires_secs = location.expires,
                refreshed_epoch = registration.refreshed_epoch, "locator registration persisted");
            registration.is_refresh
        });
        Ok((guard, refresh))
    }

    async fn normalize_identity(
        &self,
        username: &str,
        realm: Option<&str>,
    ) -> Option<(String, String)> {
        let username = username.trim().to_ascii_lowercase();
        if username.is_empty() {
            return None;
        }
        let realm = match realm {
            Some(realm) if !realm.trim().is_empty() => {
                let realm = realm.trim();
                if self.is_local_realm(realm).await {
                    "localhost".to_string()
                } else {
                    realm.to_ascii_lowercase()
                }
            }
            _ => String::new(),
        };
        Some((username, realm))
    }
}

fn parse_transport_token(value: &str) -> Option<rsipstack::sip::transport::Transport> {
    super::routing::resolve_transport_from_str(value.trim())
}

fn encode_sip_addr(addr: &SipAddr) -> String {
    addr.to_string()
}

const HOME_PROXY_MARKER: &str = "|hp=";
const REGISTERED_AOR_MARKER: &str = "|ra=";

fn decode_sip_addr(value: &str) -> Option<SipAddr> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some((transport_raw, addr_raw)) = trimmed.split_once(' ')
        && let Some(transport) = parse_transport_token(transport_raw)
        && let Ok(addr) = rsipstack::sip::HostWithPort::try_from(addr_raw.trim())
    {
        return Some(SipAddr {
            r#type: Some(transport),
            addr,
        });
    }

    if let Ok(uri) = rsipstack::sip::Uri::try_from(trimmed)
        && let Ok(addr) = SipAddr::try_from(uri)
    {
        return Some(addr);
    }

    rsipstack::sip::HostWithPort::try_from(trimmed)
        .ok()
        .map(SipAddr::from)
}

fn encode_location_metadata(
    user_agent: Option<&str>,
    home_proxy: Option<&SipAddr>,
    registered_aor: Option<&rsipstack::sip::Uri>,
) -> Option<String> {
    let mut value = user_agent.unwrap_or("").to_string();

    if let Some(home_proxy) = home_proxy {
        value.push_str(HOME_PROXY_MARKER);
        value.push_str(encode_sip_addr(home_proxy).as_str());
    }

    if let Some(registered_aor) = registered_aor {
        value.push_str(REGISTERED_AOR_MARKER);
        value.push_str(registered_aor.to_string().as_str());
    }

    if value.is_empty() { None } else { Some(value) }
}

fn decode_location_metadata(
    value: Option<&str>,
) -> (Option<String>, Option<SipAddr>, Option<rsipstack::sip::Uri>) {
    let Some(raw) = value else {
        return (None, None, None);
    };

    let mut rest = raw;
    let mut home_proxy: Option<SipAddr> = None;
    let mut registered_aor: Option<rsipstack::sip::Uri> = None;

    loop {
        let Some((prefix, tail)) = rest.rsplit_once('|') else {
            break;
        };

        if home_proxy.is_none()
            && let Some(value) = tail.strip_prefix("hp=")
            && let Some(parsed) = decode_sip_addr(value)
        {
            home_proxy = Some(parsed);
            rest = prefix;
            continue;
        }

        if registered_aor.is_none()
            && let Some(value) = tail.strip_prefix("ra=")
            && let Ok(parsed) = rsipstack::sip::Uri::try_from(value)
        {
            registered_aor = Some(parsed);
            rest = prefix;
            continue;
        }

        break;
    }

    let user_agent = if rest.is_empty() {
        None
    } else {
        Some(rest.to_string())
    };

    (user_agent, home_proxy, registered_aor)
}

/// Convert a stored row into a [`Location`].
///
/// `now_epoch` / `now_instant` are the caller's clock view; they are used to
/// translate the epoch-based `last_modified` column into an `Instant` that is
/// consistent with the rest of the returned locations.
fn model_to_location(model: &Model, now_epoch: i64, now_instant: Instant) -> Result<Location> {
    let aor = rsipstack::sip::Uri::try_from(model.aor.as_str())
        .map_err(|e| anyhow::anyhow!("Error parsing aor: {}", e))?;

    let transport = match model.transport.to_uppercase().as_str() {
        "UDP" => rsipstack::sip::transport::Transport::Udp,
        "TCP" => rsipstack::sip::transport::Transport::Tcp,
        "TLS" => rsipstack::sip::transport::Transport::Tls,
        "WS" => rsipstack::sip::transport::Transport::Ws,
        "WSS" => rsipstack::sip::transport::Transport::Wss,
        _ => rsipstack::sip::transport::Transport::Udp, // Default to UDP
    };

    // Parse destination host to HostWithPort
    let addr: rsipstack::sip::HostWithPort = model.destination.as_str().try_into()?;

    // Create SipAddr
    let destination = SipAddr {
        r#type: Some(transport),
        addr,
    };

    let (user_agent, home_proxy, decoded_registered_aor) =
        decode_location_metadata(model.user_agent.as_deref());
    let registered_aor = choose_registered_aor(
        model.username.as_str(),
        model.realm.as_str(),
        &aor,
        decoded_registered_aor,
    );

    let age_secs = if model.last_modified >= now_epoch {
        0
    } else {
        (now_epoch - model.last_modified) as u64
    };
    let last_modified_instant = now_instant
        .checked_sub(Duration::from_secs(age_secs))
        .unwrap_or(now_instant);

    Ok(Location {
        aor,
        expires: model.expires as u32,
        destination: Some(destination),
        last_modified: Some(last_modified_instant),
        supports_webrtc: model.supports_webrtc,
        transport: Some(transport),
        registered_username: Some(model.username.clone()),
        registered_realm: (!model.realm.is_empty()).then(|| model.realm.clone()),
        registered_aor: Some(registered_aor),
        user_agent,
        home_proxy,
        instance_id: model.instance_id.clone(),
        ..Default::default()
    })
}

/// Identity predicate shared by the realm-agnostic user scans (username /
/// AoR user part / canonical-AoR metadata marker): SQL narrows candidates
/// with LIKE, [`stored_row_matches_user`] enforces exact identity on the
/// decoded URI users.
fn user_binding_filter(user: &str) -> Condition {
    use sea_orm::sea_query::{ExprTrait, Func, LikeExpr};

    let encoded_user = rsipstack::sip::Auth {
        user: user.to_string(),
        password: None,
    }
    .to_string()
    .to_ascii_lowercase();
    let escaped = encoded_user
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let aor_pattern = LikeExpr::new(format!("%:{escaped}@%")).escape('\\');
    let metadata_pattern =
        LikeExpr::new(format!("%{REGISTERED_AOR_MARKER}%:{escaped}@%")).escape('\\');
    Condition::any()
        .add(Column::Username.eq(user))
        .add(Func::lower(Expr::col(Column::Aor)).like(aor_pattern))
        .add(Func::lower(Expr::col(Column::UserAgent)).like(metadata_pattern))
}

fn active_user_bindings(identities: Condition, cutoff: i64) -> sea_orm::Select<Entity> {
    use sea_orm::sea_query::ExprTrait;

    Entity::find()
        .filter(Column::Expires.gt(0))
        .filter(identities)
        .filter(
            Expr::col((Entity, Column::LastModified))
                .add(Expr::col((Entity, Column::Expires)))
                .gt(cutoff),
        )
}

/// Exact identity on a stored row: decode URI users and compare the raw auth username.
fn stored_row_matches_user(row: &Model, user: &str) -> bool {
    stored_identity_matches_user(&row.username, &row.aor, row.user_agent.as_deref(), user)
}

fn stored_identity_matches_user(
    username: &str,
    aor: &str,
    metadata: Option<&str>,
    user: &str,
) -> bool {
    let matches_stored_aor = |aor: rsipstack::sip::Uri| {
        stored_aor_user(&aor).is_some_and(|value| value.eq_ignore_ascii_case(user))
    };
    username.eq_ignore_ascii_case(user)
        || aor
            .parse::<rsipstack::sip::Uri>()
            .ok()
            .is_some_and(matches_stored_aor)
        || decode_location_metadata(metadata)
            .2
            .is_some_and(matches_stored_aor)
}

fn stored_aor_user(aor: &rsipstack::sip::Uri) -> Option<std::borrow::Cow<'_, str>> {
    aor.user().and_then(|value| urlencoding::decode(value).ok())
}

impl DbLocator {
    /// Use the primary key for removal. The same socket may already have a
    /// replacement registration by the time the disconnect reaches the DB.
    async fn remove_address_bindings(
        &self,
        addr: &SipAddr,
        cutoff: Option<i64>,
    ) -> Result<Option<Vec<Location>>> {
        let host = addr.addr.to_string();
        let transport = addr
            .r#type
            .map(|t| t.to_string())
            .unwrap_or_else(|| "UDP".to_string());
        let mut query = Entity::find()
            .filter(Column::Destination.eq(&host))
            .filter(Column::Transport.eq(&transport));
        if let Some(cutoff) = cutoff {
            query = query.filter(Column::LastModified.lt(cutoff));
        }
        let candidates = query.order_by_asc(Column::Id).all(&self.db).await?;
        if candidates.is_empty() {
            return Ok(None);
        }
        let tx = self.db.begin().await?;
        let mut removed = Vec::new();
        for row in candidates {
            let result = Entity::delete_many()
                .filter(Column::Id.eq(row.id))
                .filter(Column::Destination.eq(&host))
                .filter(Column::Transport.eq(&transport))
                .filter(Column::LastModified.eq(row.last_modified))
                .filter(Column::UpdatedAt.eq(row.updated_at))
                .exec(&tx)
                .await?;
            if result.rows_affected > 0 {
                removed.push(row);
            }
        }
        tx.commit().await?;
        let mut locations = Vec::new();
        for row in removed {
            match model_to_location(&row, now_epoch_secs(), Instant::now()) {
                Ok(location) => locations.push(location),
                Err(error) => warn!(%error, aor = %row.aor, "Skipping invalid removed location"),
            }
        }
        if cutoff.is_none() {
            info!(
                count = locations.len(),
                %addr,
                "strict-unregistered locations (connection confirmed dead)"
            );
        }
        Ok((!locations.is_empty()).then(|| sort_locations_by_recency(locations)))
    }

    /// Delete only the exact expired snapshots observed by the caller.
    /// A concurrent REGISTER may refresh the same row between selection and
    /// cleanup, including from another process that cannot share our mutex.
    async fn delete_expired_snapshots(
        &self,
        candidates: Vec<Model>,
        now_epoch: i64,
        now_instant: Instant,
    ) -> Result<Vec<Location>> {
        let candidates: Vec<_> = candidates
            .into_iter()
            .filter(|model| is_location_expired(model.expires, model.last_modified, now_epoch))
            .collect();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        let mut snapshots = Condition::any();
        let candidate_ids: Vec<_> = candidates.iter().map(|model| model.id).collect();
        for model in &candidates {
            snapshots = snapshots.add(
                Condition::all()
                    .add(Column::Id.eq(model.id))
                    .add(Column::LastModified.eq(model.last_modified))
                    .add(Column::Expires.eq(model.expires)),
            );
        }

        let transaction = self
            .db
            .begin()
            .await
            .map_err(|e| anyhow::anyhow!("Database error starting expired cleanup: {}", e))?;
        Entity::delete_many()
            .filter(snapshots)
            .exec(&transaction)
            .await
            .map_err(|e| anyhow::anyhow!("Database error deleting expired locations: {}", e))?;
        let survivors: HashSet<i64> = Entity::find()
            .select_only()
            .column(Column::Id)
            .filter(Column::Id.is_in(candidate_ids))
            .into_tuple::<i64>()
            .all(&transaction)
            .await
            .map_err(|e| anyhow::anyhow!("Database error verifying expired cleanup: {}", e))?
            .into_iter()
            .collect();
        transaction
            .commit()
            .await
            .map_err(|e| anyhow::anyhow!("Database error committing expired cleanup: {}", e))?;

        let mut removed = Vec::new();
        for model in candidates {
            if survivors.contains(&model.id) {
                debug!(
                    identifier = %format!("{}/{}", model.username, model.realm),
                    binding = %model.aor,
                    "expired registration was refreshed before cleanup"
                );
                continue;
            }
            match model_to_location(&model, now_epoch, now_instant) {
                Ok(location) => removed.push(location),
                Err(e) => {
                    warn!(error = %e, aor = %model.aor, "deleted unparsable expired location row");
                }
            }
        }
        Ok(removed)
    }
}

#[async_trait]
impl Locator for DbLocator {
    async fn is_local_realm(&self, realm: &str) -> bool {
        let checker = self.realm_checker.lock().await.clone();
        if let Some(checker) = checker {
            checker(realm).await
        } else {
            is_local_realm(realm)
        }
    }

    fn set_realm_checker(&self, checker: RealmChecker) {
        let mut lock = self
            .realm_checker
            .try_lock()
            .expect("failed to lock realm_checker");
        *lock = Some(checker);
    }

    fn set_event_sender(&self, sender: Option<LocatorEventSender>) {
        let mut lock = self
            .event_sender
            .try_lock()
            .expect("failed to lock event_sender");
        *lock = sender;
    }

    fn set_event_lock(&self, event_lock: Option<LocatorEventLock>) {
        let mut lock = self
            .event_lock
            .try_lock()
            .expect("failed to lock event_lock");
        *lock = event_lock;
    }

    /// Periodically sweep expired registrations that would otherwise linger —
    /// e.g. browsers that vanish without a REGISTER expires=0. Returns the
    /// removed bindings; the caller (the sweep task in `server.rs`) is
    /// responsible for broadcasting `LocatorEvent::Offline` for them.
    async fn sweep_expired(&self) -> Result<Vec<Location>> {
        let now_epoch = now_epoch_secs();
        let now_instant = Instant::now();

        // Coarse SQL prefilter: a row can only be expired once
        // `last_modified + expires + grace <= now`. With `expires > 0` that
        // implies `last_modified < now - grace`, so anything at or after the
        // cutoff is still fresh. `expires == 0` means "never expire".
        let cutoff = now_epoch - LOCATOR_EXPIRE_GRACE_SECS;
        let candidates = Entity::find()
            .filter(Column::Expires.gt(0))
            .filter(Column::LastModified.lt(cutoff))
            .all(&self.db)
            .await
            .map_err(|e| anyhow::anyhow!("Database error on sweep_expired lookup: {}", e))?;

        let mut expired = Vec::new();
        for model in candidates {
            if is_location_expired(model.expires, model.last_modified, now_epoch) {
                expired.push(model);
            }
        }
        if expired.is_empty() {
            return Ok(vec![]);
        }

        let removed = self
            .delete_expired_snapshots(expired, now_epoch, now_instant)
            .await?;
        for location in &removed {
            info!(binding = %location.aor, "swept expired registration");
        }
        Ok(removed)
    }

    async fn register(&self, username: &str, realm: Option<&str>, location: Location) -> Result<()> {
        self.write_registration(username, realm, location, None).await?;
        Ok(())
    }

    async fn register_serialized(
        &self,
        username: &str,
        realm: Option<&str>,
        location: Location,
        event_lock: &LocatorEventLock,
    ) -> Result<(tokio::sync::OwnedMutexGuard<()>, bool)> {
        let (guard, refresh) = self.write_registration(username, realm, location, Some(event_lock)).await?;
        Ok((guard.expect("event lock supplied"), refresh))
    }

    async fn unregister_with_address(&self, addr: &SipAddr) -> Result<Option<Vec<Location>>> {
        self.remove_address_bindings(addr, Some(now_epoch_secs() - UNREGISTER_GRACE_SECS))
            .await
    }

    async fn unregister_with_address_now(&self, addr: &SipAddr) -> Result<Option<Vec<Location>>> {
        self.remove_address_bindings(addr, None).await
    }

    async fn unregister_user_with_address_now(
        &self,
        username: &str,
        addr: &SipAddr,
    ) -> Result<Option<Vec<Location>>> {
        let user = username.trim().to_ascii_lowercase();
        let host = addr.addr.to_string();
        let transport = addr
            .r#type
            .map(|t| t.to_string())
            .unwrap_or_else(|| "UDP".to_string());

        let candidates = Entity::find()
            .filter(Column::Destination.eq(&host))
            .filter(Column::Transport.eq(&transport))
            .filter(user_binding_filter(&user))
            .all(&self.db)
            .await
            .map_err(|e| {
                anyhow::anyhow!("Database error on user-scoped strict unregister: {}", e)
            })?;
        if candidates.is_empty() {
            return Ok(None);
        }

        // Delete only the exact bindings the lookup observed. `register()`
        // updates a replacement REGISTER in place, so between the lookup and
        // this statement the row behind a candidate id may already be the
        // seat's NEW connection: its address no longer matches, it belongs to
        // the replacement, and it must not be reported as removed either
        // (production 2026-12-02, vendor D: a stale goodbye deleted the
        // freshly registered replacement and the agent became unreachable).
        // An IN-PLACE renewal moves only `last_modified` (same address, same
        // transport) — the timestamp rides the snapshot for that shape
        // (vendor review 2026-12-28: the renewed binding was deleted).
        // Same shape as `delete_expired_snapshots`: snapshot predicate, then
        // a survivors read inside the transaction.
        let mut snapshots = Condition::any();
        let candidate_ids: Vec<i64> = candidates.iter().map(|model| model.id).collect();
        for model in &candidates {
            snapshots = snapshots.add(
                Condition::all()
                    .add(Column::Id.eq(model.id))
                    .add(Column::Destination.eq(&host))
                    .add(Column::Transport.eq(&transport))
                    .add(Column::LastModified.eq(model.last_modified))
                    .add(Column::UpdatedAt.eq(model.updated_at)),
            );
        }
        let transaction = self
            .db
            .begin()
            .await
            .map_err(|e| {
                anyhow::anyhow!("Database error starting user-scoped strict unregister: {}", e)
            })?;
        Entity::delete_many()
            .filter(snapshots)
            .exec(&transaction)
            .await
            .map_err(|e| {
                anyhow::anyhow!("Database error on user-scoped strict unregister: {}", e)
            })?;
        let survivors: HashSet<i64> = Entity::find()
            .select_only()
            .column(Column::Id)
            .filter(Column::Id.is_in(candidate_ids))
            .into_tuple::<i64>()
            .all(&transaction)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Database error verifying user-scoped strict unregister: {}",
                    e
                )
            })?
            .into_iter()
            .collect();
        transaction
            .commit()
            .await
            .map_err(|e| {
                anyhow::anyhow!("Database error committing user-scoped strict unregister: {}", e)
            })?;

        let now_epoch = now_epoch_secs();
        let now_instant = Instant::now();
        let mut locations = Vec::new();
        for loc in candidates {
            if survivors.contains(&loc.id) {
                debug!(
                    aor = %loc.aor,
                    id = loc.id,
                    %user,
                    %addr,
                    "binding moved to another connection before its goodbye landed (replacement registration, kept)"
                );
                continue;
            }
            match model_to_location(&loc, now_epoch, now_instant) {
                Ok(location) => locations.push(location),
                Err(e) => {
                    warn!(error = %e, aor = %loc.aor, "skipping unparsable unregistered location row");
                }
            }
        }
        if locations.is_empty() {
            return Ok(None);
        }
        info!(
            count = locations.len(),
            %user,
            %addr,
            "strict-unregistered the user's locations (connection confirmed dead)"
        );
        Ok(Some(sort_locations_by_recency(locations)))
    }

    /// Same identity scope as [`Locator::has_active_binding_for_user`]
    /// (username / AoR user part / canonical-AoR metadata marker), enumerated
    /// under any realm key and filtered to unexpired rows.
    async fn active_bindings_for_user(&self, username: &str) -> Result<Vec<Location>> {
        let user = username.trim().to_ascii_lowercase();
        if user.is_empty() {
            return Ok(Vec::new());
        }
        let now_epoch = now_epoch_secs();
        let cutoff = now_epoch - LOCATOR_EXPIRE_GRACE_SECS;
        let rows = active_user_bindings(user_binding_filter(&user), cutoff)
            .all(&self.db)
            .await
            .map_err(|e| anyhow::anyhow!("Database error on active_bindings_for_user: {}", e))?;
        Ok(rows
            .iter()
            .filter(|row| stored_row_matches_user(row, &user))
            .filter_map(|row| model_to_location(row, now_epoch, Instant::now()).ok())
            .collect())
    }

    async fn unregister(&self, username: &str, realm: Option<&str>) -> Result<()> {
        // Standard implementation for other cases
        let Some((username_key, realm_key)) = self.normalize_identity(username, realm).await else {
            return Ok(());
        };

        Entity::delete_many()
            .filter(Column::Username.eq(username_key))
            .filter(Column::Realm.eq(realm_key))
            .exec(&self.db)
            .await
            .map_err(|e| anyhow::anyhow!("Database error on unregister: {}", e))?;

        Ok(())
    }

    async fn has_active_bindings(&self, username: &str, realm: Option<&str>) -> Result<bool> {
        let Some((username, realm)) = self.normalize_identity(username, realm).await else {
            return Ok(false);
        };
        let locations = Entity::find()
            .filter(Column::Username.eq(username))
            .filter(Column::Realm.eq(realm))
            .all(&self.db)
            .await
            .map_err(|e| anyhow::anyhow!("Database error on active binding lookup: {}", e))?;
        let now = now_epoch_secs();
        Ok(locations
            .into_iter()
            .any(|location| !is_location_expired(location.expires, location.last_modified, now)))
    }

    /// Same identity scope as [`Self::has_active_bindings`], enumerated and
    /// filtered to currently-active bindings so callers can judge each
    /// binding's reachability.
    async fn active_bindings(&self, username: &str, realm: Option<&str>) -> Result<Vec<Location>> {
        let Some((username, realm)) = self.normalize_identity(username, realm).await else {
            return Ok(Vec::new());
        };
        let rows = Entity::find()
            .filter(Column::Username.eq(username))
            .filter(Column::Realm.eq(realm))
            .all(&self.db)
            .await
            .map_err(|e| anyhow::anyhow!("Database error on binding enumeration: {}", e))?;
        let now_epoch = now_epoch_secs();
        let now_instant = std::time::Instant::now();
        Ok(rows
            .iter()
            .filter(|row| !is_location_expired(row.expires, row.last_modified, now_epoch))
            .filter_map(|row| model_to_location(row, now_epoch, now_instant).ok())
            .collect())
    }

    /// Realm-agnostic "is this user still registered" check for the CC
    /// offline watchdog. Matches BOTH identity forms a row can carry —
    /// the authenticated username key and the registered AOR user part —
    /// across every realm, so a registration under `user@<any-domain>` or
    /// an AOR like `sip:<ext>@<domain>` both count as alive.
    ///
    /// The expiry cutoff uses the application clock, like the final locking read.
    async fn has_active_binding_for_user(&self, username: &str) -> Result<bool> {
        let user = username.trim().to_ascii_lowercase();
        if user.is_empty() {
            return Ok(false);
        }
        let cutoff = now_epoch_secs() - LOCATOR_EXPIRE_GRACE_SECS;
        let active = active_user_bindings(user_binding_filter(&user), cutoff)
            .select_only()
            .columns([Column::Username, Column::Aor, Column::UserAgent])
            .into_tuple::<(String, String, Option<String>)>()
            .all(&self.db)
            .await
            .map_err(|e| anyhow::anyhow!("Database error on has_active_binding_for_user: {}", e))?;
        Ok(active.into_iter().any(|(username, aor, metadata)| {
            stored_identity_matches_user(&username, &aor, metadata.as_deref(), &user)
        }))
    }

    /// Realm-agnostic removal: same identity matching as
    /// [`Self::has_active_binding_for_user`] (username / AoR user part /
    /// metadata marker — SQL narrows candidates, decoded URI users enforce
    /// exact identity), deleting every match regardless of which realm key
    /// it was registered under. Removes BOTH live and grace-lagged rows: a
    /// publish-offline logout must not leave a sibling that a later sweep
    /// would resurrect as an Offline event.
    async fn unregister_all_for_user(&self, username: &str) -> Result<Vec<Location>> {
        use sea_orm::sea_query::{ExprTrait, Func, LikeExpr};

        let user = username.trim().to_ascii_lowercase();
        if user.is_empty() {
            return Ok(Vec::new());
        }
        let encoded_user = rsipstack::sip::Auth {
            user: user.clone(),
            password: None,
        }
        .to_string()
        .to_ascii_lowercase();
        let escaped = encoded_user
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let aor_pattern = LikeExpr::new(format!("%:{escaped}@%")).escape('\\');
        let metadata_pattern =
            LikeExpr::new(format!("%{REGISTERED_AOR_MARKER}%:{escaped}@%")).escape('\\');
        let candidates = Entity::find()
            .filter(
                sea_orm::Condition::any()
                    .add(Column::Username.eq(user.as_str()))
                    .add(Func::lower(Expr::col(Column::Aor)).like(aor_pattern))
                    .add(Func::lower(Expr::col(Column::UserAgent)).like(metadata_pattern)),
            )
            .all(&self.db)
            .await
            .map_err(|e| anyhow::anyhow!("Database error on unregister_all_for_user: {}", e))?;
        // Persistence serializes URI users, while the SIP parser retains percent
        // escapes: decode stored AoRs once and enforce exact identity matching.
        let matches_stored_aor = |aor: rsipstack::sip::Uri| {
            aor.user()
                .and_then(|value| urlencoding::decode(value).ok())
                .is_some_and(|value| value.eq_ignore_ascii_case(&user))
        };
        let victims: Vec<Model> = candidates
            .into_iter()
            .filter(|row| {
                row.username.eq_ignore_ascii_case(&user)
                    || row.aor.parse::<rsipstack::sip::Uri>().ok().is_some_and(matches_stored_aor)
                    || decode_location_metadata(row.user_agent.as_deref())
                        .2
                        .is_some_and(matches_stored_aor)
            })
            .collect();
        if victims.is_empty() {
            return Ok(Vec::new());
        }
        let mut removed = Vec::new();
        for row in &victims {
            let result = Entity::delete_by_id(row.id.clone()).exec(&self.db).await;
            match result {
                Ok(_) => match model_to_location(row, now_epoch_secs(), Instant::now()) {
                    Ok(location) => removed.push(location),
                    Err(e) => {
                        warn!(error = %e, aor = %row.aor, "skipping unparsable unregistered location row")
                    }
                },
                Err(e) => {
                    warn!(error = %e, aor = %row.aor, "publish-offline logout: binding delete failed")
                }
            }
        }
        info!(
            user = %user,
            count = removed.len(),
            "unregistered all bindings for user (publish-offline logout)"
        );
        Ok(removed)
    }

    async fn current_binding(
        &self,
        username: &str,
        realm: Option<&str>,
        _local_lock: &LocatorEventLock,
    ) -> Result<Option<Location>> {
        let Some(query) = self.current_binding_query(username, realm).await else {
            return Ok(None);
        };
        let row = query.one(&self.db).await?;
        let now = now_epoch_secs();
        row.filter(|row| !is_location_expired(row.expires, row.last_modified, now))
            .map(|row| model_to_location(&row, now, Instant::now()))
            .transpose()
    }

    async fn lock_active_registrations(
        &self,
        username: &str,
        realm: Option<&str>,
        local_lock: &LocatorEventLock,
    ) -> Result<ActiveRegistrationSnapshot> {
        let Some(query) = self.current_binding_query(username, realm).await else {
            return Ok(ActiveRegistrationSnapshot::default());
        };
        let mut snapshot = ActiveRegistrationSnapshot::default();
        let binding = if self.db.get_database_backend() == sea_orm::DbBackend::Sqlite {
            snapshot._local_lock = Some(local_lock.clone().try_lock_owned()?);
            query.one(&self.db).await?
        } else {
            // Pin the identity, not just the latest row: a replacement
            // REGISTER can insert a different Contact. Never queue behind
            // a registrar while an authorized writer holds its own locks.
            let transaction = if let Some(pool) = &self.mysql_registrations {
                let users = [username.trim().to_ascii_lowercase()];
                mysql_locks::try_lock_identities(pool, &users)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("registration identity lock busy"))?
            } else {
                let tx = self.db.begin().await?;
                if self.db.get_database_backend() == sea_orm::DbBackend::Postgres {
                    tx.execute_unprepared("LOCK TABLE rustpbx_locations IN SHARE MODE NOWAIT").await?;
                }
                tx
            };
            let binding = query.one(&transaction).await?;
            snapshot._database_lock = Some(transaction);
            binding
        };
        let now = now_epoch_secs();
        if let Some(binding) = binding
            && !is_location_expired(binding.expires, binding.last_modified, now)
        {
            snapshot
                .bindings
                .push(model_to_location(&binding, now, Instant::now())?);
        }
        Ok(snapshot)
    }

    async fn lock_active_registrations_for_users(
        &self,
        users: &[String],
        local_lock: &LocatorEventLock,
    ) -> Result<ActiveRegistrationSnapshot> {
        use sea_orm::DbBackend;

        let mut users: Vec<_> = users
            .iter()
            .map(|user| user.trim().to_ascii_lowercase())
            .filter(|user| !user.is_empty())
            .collect();
        anyhow::ensure!(!users.is_empty(), "no registration identities to lock");
        users.sort_unstable();
        users.dedup();
        let identities = users.iter().fold(Condition::any(), |condition, user| {
            condition.add(user_binding_filter(user))
        });
        let cutoff = now_epoch_secs() - LOCATOR_EXPIRE_GRACE_SECS;
        let query = active_user_bindings(identities, cutoff);
        let mut snapshot = ActiveRegistrationSnapshot::default();
        let rows = match self.db.get_database_backend() {
            DbBackend::Sqlite => {
                snapshot._local_lock = Some(local_lock.clone().try_lock_owned()?);
                query.all(&self.db).await?
            }
            DbBackend::MySql => {
                // A nonlocking writer read covers absent alias keys. Hold the
                // same identity locks taken by actual registrations through
                // the caller's decision, without locking the locator table.
                let db = self.mysql_registrations.as_ref().ok_or_else(|| anyhow::anyhow!("MySQL registration locks unavailable"))?;
                let transaction = mysql_locks::try_lock_identities(db, &users)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("registration identity lock busy"))?;
                let rows = query.all(&transaction).await?;
                snapshot._database_lock = Some(transaction);
                rows
            }
            DbBackend::Postgres => {
                // PostgreSQL row locks cannot pin absence. Bound contention
                // by skipping the decision if a registration write is active.
                let transaction = self.db.begin().await?;
                transaction
                    .execute_unprepared("LOCK TABLE rustpbx_locations IN SHARE MODE NOWAIT")
                    .await?;
                let rows = query.all(&transaction).await?;
                snapshot._database_lock = Some(transaction);
                rows
            }
            _ => anyhow::bail!("database does not support locking registration absence"),
        };
        let now = now_epoch_secs();
        for row in rows {
            if !is_location_expired(row.expires, row.last_modified, now)
                && users.iter().any(|user| stored_row_matches_user(&row, user))
            {
                debug!(row_id = row.id, username = %row.username, realm = %row.realm,
                    destination = %row.destination, expires_secs = row.expires,
                    refreshed_epoch = row.last_modified, "locator confirmed live registration");
                snapshot.bindings.push(model_to_location(&row, now, Instant::now())?);
                break;
            }
        }
        Ok(snapshot)
    }

    async fn diagnostic_lookup(&self, uri: &rsipstack::sip::Uri) -> Result<Vec<Location>> {
        let realm = uri.host().to_string();
        let Some((username, realm)) = self
            .normalize_identity(uri.user().unwrap_or_default(), Some(&realm))
            .await
        else {
            return Ok(Vec::new());
        };
        // Registration canonicalizes configured local realms to localhost.
        // Share that identity rule without cleanup or presence-event side effects.
        let rows = Entity::find()
            .filter(Column::Username.eq(username))
            .filter(Column::Realm.eq(realm))
            .order_by_desc(Column::LastModified)
            .all(&self.db)
            .await?;
        let now = now_epoch_secs();
        let instant = Instant::now();
        rows.iter()
            .filter(|row| !is_location_expired(row.expires, row.last_modified, now))
            .map(|row| model_to_location(row, now, instant))
            .collect()
    }

    async fn observe_contact(&self, uri: &rsipstack::sip::Uri) -> Result<Vec<Location>> {
        let rows = self.contact_rows(uri).await?;
        let now = now_epoch_secs();
        let instant = Instant::now();
        rows.iter()
            .filter(|row| !is_location_expired(row.expires, row.last_modified, now))
            .map(|row| model_to_location(row, now, instant))
            .collect()
    }

    async fn lookup(&self, uri: &rsipstack::sip::Uri) -> Result<Vec<Location>> {
        let now_epoch = now_epoch_secs();

        let mut models = self.contact_rows(uri).await?;

        if models.is_empty() {
            if let Some(fb) = invalid_host_fallback(uri) {
                // 1. AoR-pattern match — handles WebRTC (JsSIP) clients where
                //    the Contact user part (e.g. "qn27nogk") differs from the
                //    authenticated username stored in Column::Username (e.g.
                //    "alice"), and extra params like ";ob" that break exact
                //    AoR match.
                models = Entity::find()
                    .filter(Column::Aor.like(fb.aor_like_pattern()))
                    .order_by_desc(Column::LastModified)
                    .order_by_desc(Column::UpdatedAt)
                    .order_by_desc(Column::Id)
                    .all(&self.db)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Database error on lookup by aor pattern for .invalid host: {}",
                            e
                        )
                    })?;

                // 2. Username fallback — original behaviour, useful when the
                //    Contact user part equals the auth username.
                if models.is_empty() {
                    models = Entity::find()
                        .filter(Column::Username.eq(&fb.user))
                        .order_by_desc(Column::LastModified)
                        .order_by_desc(Column::UpdatedAt)
                        .order_by_desc(Column::Id)
                        .all(&self.db)
                        .await
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "Database error on lookup by username for .invalid host: {}",
                                e
                            )
                        })?;
                }
            }
        }

        if models.is_empty() {
            let realm_raw = uri.host().to_string();
            let mut realm_key = realm_raw.trim().to_ascii_lowercase();
            if self.is_local_realm(&realm_key).await {
                realm_key = "localhost".to_string();
            }
            let username_raw = uri.user().unwrap_or("");
            let username_trimmed = username_raw.trim();
            let username_key = username_trimmed.to_ascii_lowercase();

            if !username_key.is_empty() {
                models = Entity::find()
                    .filter(Column::Username.eq(&username_key))
                    .filter(Column::Realm.eq(&realm_key))
                    .order_by_desc(Column::LastModified)
                    .order_by_desc(Column::UpdatedAt)
                    .order_by_desc(Column::Id)
                    .all(&self.db)
                    .await
                    .map_err(|e| anyhow::anyhow!("Database error on lookup: {}", e))?;

                if models.is_empty()
                    && (realm_key.is_empty() || self.is_local_realm(&realm_key).await)
                {
                    models = Entity::find()
                        .filter(Column::Username.eq(&username_key))
                        .order_by_desc(Column::LastModified)
                        .order_by_desc(Column::UpdatedAt)
                        .order_by_desc(Column::Id)
                        .all(&self.db)
                        .await
                        .map_err(|e| anyhow::anyhow!("Database error on username lookup: {}", e))?;
                }
            }
        }

        if models.is_empty() {
            return Ok(vec![]);
        }

        let mut locations = Vec::new();
        let mut expired = Vec::new();
        let now_instant = Instant::now();
        for model in models {
            if is_location_expired(model.expires, model.last_modified, now_epoch) {
                expired.push(model);
                continue;
            }
            locations.push(model_to_location(&model, now_epoch, now_instant)?);
        }

        // Best-effort cleanup of expired bindings so they don't shadow live
        // registrations in subsequent .invalid username lookups (which order by
        // recency).
        if !expired.is_empty() {
            let event_lock = self.event_lock.lock().await.clone();
            let _event_guard = match event_lock {
                Some(lock) => Some(lock.lock_owned().await),
                None => None,
            };
            match self
                .delete_expired_snapshots(expired, now_epoch, now_instant)
                .await
            {
                Err(e) => {
                    crate::db_report::report_db_write_failure("locator", "delete", None, &e);
                }
                Ok(expired_locations) if !expired_locations.is_empty() => {
                    // The backend removed these bindings on its own (no explicit
                    // unregister arrived). Broadcast Offline so downstream
                    // consumers observe the transition.
                    let offline = locations_without_active_bindings(self, expired_locations).await;
                    if !offline.is_empty()
                        && let Some(sender) = self.event_sender.lock().await.clone().as_ref()
                    {
                        let _ = sender.send(LocatorEvent::Offline(
                            offline,
                            crate::proxy::locator::LocatorOfflineReason::Expired,
                        ));
                    }
                }
                Ok(_) => {}
            }
        }

        Ok(sort_locations_by_recency(locations))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::locator::sweep_offline_locations;
    use rsipstack::sip::{Auth, HostWithPort, Scheme, transport::Transport};
    use rsipstack::transport::SipAddr;
    use sea_orm::{DbBackend, MockDatabase, MockExecResult};

    #[tokio::test]
    async fn register_succeeds_when_inserted_row_is_not_immediately_visible() {
        let db = MockDatabase::new(DbBackend::MySql)
            .append_query_results([Vec::<Model>::new(), Vec::<Model>::new()])
            .append_exec_results([MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();
        let locator = DbLocator {
            mysql_registrations: None,
            db,
            realm_checker: Mutex::new(None),
            event_sender: Mutex::new(None),
            event_lock: Mutex::new(None),
        };
        let location = Location {
            aor: rsipstack::sip::Uri {
                scheme: Some(Scheme::Sip),
                auth: Some(Auth {
                    user: "alice".to_string(),
                    password: None,
                }),
                host_with_port: HostWithPort::try_from("client.example.com")
                    .expect("valid aor host"),
                params: vec![],
                headers: vec![],
            },
            expires: 60,
            destination: Some(SipAddr {
                r#type: Some(Transport::Udp),
                addr: "192.0.2.10:5060".try_into().expect("valid destination"),
            }),
            ..Default::default()
        };

        locator
            .register("alice", Some("pbx.example.com"), location)
            .await
            .expect("successful insert must complete registration");
    }

    #[tokio::test]
    async fn register_refresh_updates_without_readback_on_mysql() {
        // MySQL has no UPDATE ... RETURNING: `ActiveModelTrait::update`
        // re-selects the registration row by primary key after the UPDATE.
        // Registration refreshes are the hottest write in the system, and on
        // a read/write-split proxy that extra SELECT lands on a lagging
        // replica (stale read at best, spurious failure at worst). The
        // contract: a refresh of an existing row is exactly one SELECT
        // (the existence lookup) plus one UPDATE — nothing else.
        let existing = Model {
            id: 11,
            aor: "sip:alice@client.example.com".to_string(),
            expires: 60,
            username: "alice".to_string(),
            realm: "pbx.example.com".to_string(),
            destination: "192.0.2.10:5060".to_string(),
            transport: "UDP".to_string(),
            last_modified: now_epoch_secs() - 10,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            supports_webrtc: false,
            user_agent: None,
            instance_id: None,
        };
        let db = MockDatabase::new(DbBackend::MySql)
            .append_query_results([vec![existing]])
            .append_exec_results([MockExecResult {
                last_insert_id: 11,
                rows_affected: 1,
            }])
            .into_connection();
        let log_db = db.clone();
        let locator = DbLocator {
            mysql_registrations: None,
            db,
            realm_checker: Mutex::new(None),
            event_sender: Mutex::new(None),
            event_lock: Mutex::new(None),
        };
        let location = Location {
            aor: rsipstack::sip::Uri {
                scheme: Some(Scheme::Sip),
                auth: Some(Auth {
                    user: "alice".to_string(),
                    password: None,
                }),
                host_with_port: HostWithPort::try_from("client.example.com")
                    .expect("valid aor host"),
                params: vec![],
                headers: vec![],
            },
            expires: 60,
            destination: Some(SipAddr {
                r#type: Some(Transport::Udp),
                addr: "192.0.2.10:5060".try_into().expect("valid destination"),
            }),
            ..Default::default()
        };

        locator
            .register("alice", Some("pbx.example.com"), location)
            .await
            .expect("refresh of an existing row must complete registration");

        let log = log_db.into_transaction_log();
        assert_eq!(log.len(), 2, "one SELECT then one UPDATE: {log:?}");
        assert!(
            format!("{:?}", log[0]).contains("SELECT"),
            "expected the existence lookup first, got: {log:?}"
        );
        assert!(
            format!("{:?}", log[1]).contains("UPDATE"),
            "expected a bare UPDATE with no trailing SELECT, got: {log:?}"
        );
    }

    #[tokio::test]
    async fn binding_lookup_matches_registered_aor_with_ephemeral_contact() {
        use crate::proxy::tests::common::{
            create_register_request, create_test_server_with_config_and_locator, create_transaction,
        };
        use crate::proxy::{ProxyModule, registrar::RegistrarModule};
        use rsipstack::sip::{HeadersExt, ToTypedHeader};

        for (extension, query, unknown, stored_canonical) in [
            ("7001", "7001", "7002", "|ra=sip:7001@127.0.0.1"),
            (
                "Agent_%", "agent_%", "agent_xy", "|ra=sip:Agent_%25@127.0.0.1",
            ),
        ] {
            let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
                .await
                .unwrap();
            let db = locator.test_connection().clone();
            let locator = std::sync::Arc::new(Box::new(locator) as Box<dyn Locator>);
            let (server, config) = create_test_server_with_config_and_locator(
                crate::config::ProxyConfig::default(),
                locator.clone(),
            )
            .await;
            let registrar = RegistrarModule::new(server, config);
            let mut request = create_register_request("alice", "127.0.0.1", Some(600));
            // The authenticated account, registered extension and WebRTC Contact are distinct.
            request.headers.unique_push(rsipstack::sip::Header::To(
                format!("<sip:{extension}@127.0.0.1>").into(),
            ));
            request.headers.unique_push(rsipstack::sip::Header::Contact(
                "<sip:hvd34mgb@phone.invalid;transport=ws>".into(),
            ));
            assert_eq!(
                request.to_header().unwrap().typed().unwrap().uri.user(),
                Some(extension)
            );
            let (mut transaction, _) = create_transaction(request).await;
            registrar
                .on_transaction_begin(
                    tokio_util::sync::CancellationToken::new(),
                    &mut transaction,
                    crate::call::TransactionCookie::default(),
                )
                .await
                .unwrap();
            let stored = Entity::find().one(&db).await.unwrap().unwrap();
            assert!(stored.user_agent.as_deref().unwrap().ends_with(stored_canonical));
            assert!(locator.has_active_binding_for_user("alice").await.unwrap());
            assert!(
                locator.has_active_binding_for_user(query).await.unwrap(),
                "registered extension {extension} must remain alive despite an ephemeral Contact"
            );
            assert!(!locator.has_active_binding_for_user(unknown).await.unwrap());
        }
    }

    #[tokio::test]
    async fn register_prefers_destination_transport_for_websocket_connections() {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
            .await
            .expect("create db locator");

        let aor: rsipstack::sip::Uri = "sip:hvd34mgb@tvuug6sjfcbi.invalid;transport=ws"
            .try_into()
            .expect("valid aor");

        let destination = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "122.235.198.105:24534"
                .try_into()
                .expect("valid destination"),
        };

        let location = Location {
            aor: aor.clone(),
            expires: 600,
            destination: Some(destination),
            // Contact transport remains ws, but destination is WSS.
            transport: Some(Transport::Ws),
            ..Default::default()
        };

        locator
            .register("bob", Some("kefutest.xiaojukeji.com"), location)
            .await
            .expect("register location");

        let locations = locator.lookup(&aor).await.expect("lookup location");
        assert_eq!(locations.len(), 1);

        let stored = &locations[0];
        assert_eq!(stored.transport, Some(Transport::Wss));
        assert_eq!(
            stored.destination.as_ref().and_then(|d| d.r#type),
            Some(Transport::Wss)
        );
    }

    /// Helper: create an in-memory DbLocator and register a WebRTC binding.
    async fn make_locator_with_webrtc_binding(
        auth_username: &str,
        contact_uri: &str,
        dest_addr: &str,
    ) -> DbLocator {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
            .await
            .expect("create db locator");

        let aor: rsipstack::sip::Uri = contact_uri.try_into().expect("valid aor");
        let destination = SipAddr {
            r#type: Some(Transport::Wss),
            addr: dest_addr.try_into().expect("valid destination"),
        };
        let location = Location {
            aor: aor.clone(),
            expires: 600,
            destination: Some(destination),
            transport: Some(Transport::Ws),
            ..Default::default()
        };
        locator
            .register(auth_username, Some("pbx.example.com"), location)
            .await
            .expect("register location");
        locator
    }

    /// Regression: JsSIP generates a random Contact user part (e.g. "qn27nogk")
    /// that differs from the authenticated username (e.g. "xwork_5g_test").
    /// A BYE's Request-URI uses the Contact from the INVITE, so the lookup must
    /// resolve the random user part back to the stored registration.
    #[tokio::test]
    async fn invalid_host_lookup_finds_binding_when_contact_user_differs_from_auth_username() {
        let locator = make_locator_with_webrtc_binding(
            "xwork_5g_test",
            "sip:qn27nogk@2kbkhn3beiif.invalid;transport=ws",
            "58.40.134.154:41428",
        )
        .await;

        // Lookup with the same Contact as the INVITE (has ";ob" — exact AoR miss,
        // and user part "qn27nogk" ≠ stored username "xwork_5g_test").
        let lookup_uri: rsipstack::sip::Uri = "sip:qn27nogk@2kbkhn3beiif.invalid;transport=ws;ob"
            .try_into()
            .expect("valid lookup uri");

        let locations = locator.lookup(&lookup_uri).await.expect("lookup location");

        assert_eq!(
            locations.len(),
            1,
            "AoR pattern match should find the WebRTC binding despite \
             user-part / username mismatch and extra ;ob param"
        );

        let dest = locations[0].destination.as_ref().expect("has destination");
        assert_eq!(dest.addr.to_string(), "58.40.134.154:41428");
    }

    /// Regression: the BYE Request-URI may carry extra params (;ob) that the
    /// stored AoR does not have.  The AoR-pattern match must bridge this gap.
    #[tokio::test]
    async fn invalid_host_lookup_with_ob_param_finds_exact_aor_without_ob() {
        let locator = make_locator_with_webrtc_binding(
            "alice",
            "sip:abc123@xyz.invalid;transport=ws",
            "10.0.0.1:5060",
        )
        .await;

        let lookup_uri: rsipstack::sip::Uri = "sip:abc123@xyz.invalid;transport=ws;ob"
            .try_into()
            .expect("valid lookup uri");

        let locations = locator.lookup(&lookup_uri).await.expect("lookup location");

        assert_eq!(
            locations.len(),
            1,
            ";ob param should not break AoR pattern match"
        );
    }

    /// The original Username-based fallback must still work for .invalid hosts
    /// where the Contact user part equals the auth username.
    #[tokio::test]
    async fn invalid_host_lookup_username_fallback_still_works() {
        let locator = make_locator_with_webrtc_binding(
            "agent42",
            "sip:agent42@webrtc.invalid;transport=ws",
            "192.168.1.100:443",
        )
        .await;

        // Lookup with a *different* contact user part that does NOT match any AoR
        // pattern, but shares the same .invalid host. Username fallback should kick in.
        // (In practice this is rare — both paths exist for defence-in-depth.)
        let lookup_uri: rsipstack::sip::Uri = "sip:agent42@different.invalid;transport=ws"
            .try_into()
            .expect("valid lookup uri");

        let locations = locator.lookup(&lookup_uri).await.expect("lookup location");

        // The host is different so AoR LIKE won't match, but the general
        // username/realm fallback (line 558+) should find it.
        assert_eq!(
            locations.len(),
            1,
            "username/realm fallback should still work"
        );
    }

    /// Negative test: a completely unrelated .invalid URI must return empty.
    #[tokio::test]
    async fn invalid_host_lookup_returns_empty_for_unknown_contact() {
        let locator = make_locator_with_webrtc_binding(
            "alice",
            "sip:abc123@xyz.invalid;transport=ws",
            "10.0.0.1:5060",
        )
        .await;

        let lookup_uri: rsipstack::sip::Uri = "sip:nobody@noreg.invalid;transport=ws"
            .try_into()
            .expect("valid lookup uri");

        let locations = locator.lookup(&lookup_uri).await.expect("lookup location");

        assert!(
            locations.is_empty(),
            "unknown .invalid contact should return empty"
        );
    }

    /// Rapid reconnect: client re-registers with a new AoR (Contact URI) but the
    /// same +sip.instance. The old location should have its destination updated
    /// to the new WebSocket connection, while retaining the old AoR so that
    /// in-dialog BYE requests using the old remote_uri can still match.
    #[tokio::test]
    async fn same_instance_id_updates_old_location_destination() {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
            .await
            .expect("create db locator");

        let instance_id = "urn:uuid:b8c9e0d0-1234-5678-9abc-def012345678".to_string();

        // First registration: old AoR + old destination
        let old_aor: rsipstack::sip::Uri = "sip:olduser@oldhost.invalid;transport=ws"
            .try_into()
            .expect("valid old aor");
        let old_dest = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "192.168.1.100:443"
                .try_into()
                .expect("valid old destination"),
        };
        let old_location = Location {
            aor: old_aor.clone(),
            expires: 120,
            destination: Some(old_dest.clone()),
            transport: Some(Transport::Ws),
            last_modified: Some(Instant::now()),
            instance_id: Some(instance_id.clone()),
            ..Default::default()
        };
        locator
            .register("alice", Some("pbx.example.com"), old_location)
            .await
            .expect("first register should succeed");

        // Second registration: new AoR (different user@host) but same instance_id
        let new_aor: rsipstack::sip::Uri = "sip:newuser@newhost.invalid;transport=ws"
            .try_into()
            .expect("valid new aor");
        let new_dest = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "10.0.0.1:8443".try_into().expect("valid new destination"),
        };
        let new_location = Location {
            aor: new_aor.clone(),
            expires: 120,
            destination: Some(new_dest),
            transport: Some(Transport::Ws),
            last_modified: Some(Instant::now()),
            instance_id: Some(instance_id.clone()),
            ..Default::default()
        };
        locator
            .register("alice", Some("pbx.example.com"), new_location)
            .await
            .expect("second register should succeed");

        // Lookup with old AoR (simulating BYE using old remote_uri) must find
        // the old location with its destination updated to the new WS address.
        let locations = locator
            .lookup(&old_aor)
            .await
            .expect("lookup with old aor should succeed");
        assert_eq!(
            locations.len(),
            1,
            "old AoR must still resolve to a location"
        );
        assert_eq!(
            locations[0]
                .destination
                .as_ref()
                .map(|d| d.addr.to_string()),
            Some("10.0.0.1:8443".to_string()),
            "old location's destination must be updated to new WebSocket address"
        );

        // Lookup with new AoR must also succeed
        let locations_new = locator
            .lookup(&new_aor)
            .await
            .expect("lookup with new aor should succeed");
        assert_eq!(locations_new.len(), 1, "new AoR must resolve");
        assert_eq!(
            locations_new[0]
                .destination
                .as_ref()
                .map(|d| d.addr.to_string()),
            Some("10.0.0.1:8443".to_string()),
            "new location has correct destination"
        );
    }

    /// The publish-offline logout removes bindings WITHOUT knowing the
    /// REGISTER's auth realm: `unregister(username, None)` normalizes the
    /// realm to "" and would miss every production row. The removal matches
    /// the user across realm keys and AOR forms, and takes grace-lagged rows
    /// together with the live one (a survivor would be resurrected as an
    /// Offline event by the expiry sweep).
    #[tokio::test]
    async fn db_locator_unregister_all_for_user_spans_realms_and_aor_forms() {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
            .await
            .expect("create db locator");

        let mk_binding = |port: u16| Location {
            aor: "sip:1001@pbx.example.com".try_into().unwrap(),
            expires: 120,
            destination: Some(SipAddr {
                r#type: Some(Transport::Wss),
                addr: format!("192.168.10.50:{port}").try_into().unwrap(),
            }),
            transport: Some(Transport::Wss),
            registered_username: Some("1001".into()),
            ..Default::default()
        };

        // The same user under TWO different realm keys (an auth-realm
        // migration shape), plus a row stored under a DIFFERENT username
        // column whose registered AoR carries the user — the AoR user part
        // is the identity the matcher must honor.
        locator
            .register("1001", Some("pbx.example.com"), mk_binding(6060))
            .await
            .unwrap();
        locator
            .register("1001", Some("other.corp"), mk_binding(6061))
            .await
            .unwrap();
        let mut aor_form = mk_binding(6062);
        aor_form.registered_username = None;
        locator
            .register("1001-web", Some("other.corp"), aor_form)
            .await
            .unwrap();
        assert!(locator.has_active_binding_for_user("1001").await.unwrap());

        let removed = locator
            .unregister_all_for_user("1001")
            .await
            .expect("identity-scoped removal supported");
        assert_eq!(removed.len(), 3, "every realm key and AOR form goes");
        assert!(
            !locator.has_active_binding_for_user("1001").await.unwrap(),
            "every binding for the user is gone"
        );

        // A DIFFERENT user's binding is untouched.
        locator
            .register(
                "1002",
                Some("pbx.example.com"),
                Location {
                    aor: "sip:1002@pbx.example.com".try_into().unwrap(),
                    expires: 120,
                    destination: Some(SipAddr {
                        r#type: Some(Transport::Wss),
                        addr: "192.168.10.50:6070".try_into().unwrap(),
                    }),
                    transport: Some(Transport::Wss),
                    registered_username: Some("1002".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(locator.has_active_binding_for_user("1002").await.unwrap());
    }

    fn goodbye_race_binding(aor: &rsipstack::sip::Uri, dest: SipAddr) -> Location {
        Location {
            aor: aor.clone(),
            expires: 3600,
            destination: Some(dest),
            transport: Some(Transport::Ws),
            registered_username: Some("1001".into()),
            ..Default::default()
        }
    }

    /// A WAL-mode SQLite file locator plus a second connection to the same
    /// file: the writer's open transaction parks the locator's next write on
    /// the file lock, which pins a concurrent commit between two statements
    /// of one locator call (sqlx busy_timeout = 5s).
    async fn goodbye_race_locator(
        dir: &tempfile::TempDir,
    ) -> (std::sync::Arc<DbLocator>, DatabaseConnection) {
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("locator.db").display());
        let writer = Database::connect(&url).await.unwrap();
        writer.execute_unprepared("PRAGMA journal_mode=WAL").await.unwrap();
        let locator = std::sync::Arc::new(DbLocator::new_with_migrate(url, true).await.unwrap());
        (locator, writer)
    }

    /// Premise of the two races below: a replacement REGISTER over a new
    /// connection updates the SAME row in place (`register()`'s
    /// `existing => Some(model)` branch) — the primary key alone no longer
    /// names "the old binding".
    #[tokio::test]
    async fn register_keeps_the_row_id_when_the_address_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (locator, _writer) = goodbye_race_locator(&dir).await;
        let aor: rsipstack::sip::Uri = "sip:1001@pbx.example.com".try_into().unwrap();
        let old: SipAddr = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "10.0.0.1:40001".try_into().unwrap(),
        };
        let new: SipAddr = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "10.0.0.2:40002".try_into().unwrap(),
        };

        locator
            .register("1001", Some("pbx.example.com"), goodbye_race_binding(&aor, old))
            .await
            .unwrap();
        let first = Entity::find().all(locator.test_connection()).await.unwrap();
        locator
            .register("1001", Some("pbx.example.com"), goodbye_race_binding(&aor, new))
            .await
            .unwrap();
        let second = Entity::find().all(locator.test_connection()).await.unwrap();

        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_eq!(first[0].id, second[0].id, "replacement REGISTER reuses the row");
        assert_eq!(second[0].destination, "10.0.0.2:40002");
    }

    /// Vendor D (P1, publish blocking) regression: a stale goodbye must not
    /// delete the replacement registration that already committed.
    ///
    /// Between `unregister_user_with_address_now`'s candidate lookup and its
    /// DELETE, the in-place UPDATE of a replacement REGISTER commits (same
    /// primary key, new address) — a DELETE keyed by primary key lands on the
    /// replacement and reports the old binding as removed. Orchestration
    /// (SQLite WAL): a writer transaction moves the row to the new address
    /// without committing → the goodbye's SELECT reads the old address → its
    /// DELETE parks on the writer's lock → the writer commits (the
    /// replacement lands) → the snapshot-predicated DELETE matches 0 rows and
    /// the survivors read keeps the row.
    #[tokio::test]
    async fn stale_goodbye_cannot_delete_a_replacement_registered_between_select_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let (locator, writer) = goodbye_race_locator(&dir).await;
        let aor: rsipstack::sip::Uri = "sip:1001@pbx.example.com".try_into().unwrap();
        let old: SipAddr = SipAddr {
            r#type: Some(Transport::Ws),
            addr: "10.0.0.1:40001".try_into().unwrap(),
        };
        let new: SipAddr = SipAddr {
            r#type: Some(Transport::Ws),
            addr: "10.0.0.2:40002".try_into().unwrap(),
        };
        locator
            .register("1001", Some("pbx.example.com"), goodbye_race_binding(&aor, old.clone()))
            .await
            .unwrap();

        // A replacement REGISTER over a NEW connection, in flight: the same
        // in-place UPDATE `register()` issues, holding the write lock, not yet
        // committed.
        let tx = writer.begin().await.unwrap();
        let row = Entity::find().one(&tx).await.unwrap().expect("the seat's row");
        let mut replacement: ActiveModel = row.into();
        replacement.destination = Set(new.addr.to_string());
        replacement.update(&tx).await.unwrap();

        // The OLD connection's goodbye arrives now (presence_hook →
        // unregister_user_with_address_now(identity, source)).
        let goodbye = {
            let locator = locator.clone();
            let old = old.clone();
            tokio::spawn(async move {
                locator.unregister_user_with_address_now("1001", &old).await
            })
        };
        // Its SELECT has read the old address; its DELETE is parked on the
        // writer's lock.
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;

        // The replacement registration commits — BEFORE the goodbye's DELETE lands.
        tx.commit().await.unwrap();
        let removed = goodbye.await.unwrap().unwrap();
        assert!(
            removed.is_none(),
            "the moved row is the replacement's — nothing to report as removed: {removed:?}"
        );

        let left = locator.lookup(&aor).await.unwrap();
        assert_eq!(
            left.len(),
            1,
            "the replacement binding (10.0.0.2:40002, committed before the delete) survives"
        );
        assert_eq!(
            left[0].destination.as_ref().map(|d| d.addr.to_string()),
            Some("10.0.0.2:40002".to_string())
        );
        assert!(locator.has_active_binding_for_user("1001").await.unwrap());

        // Control: the replacement commits first and the stale goodbye
        // arrives later — kept as well.
        let removed = locator
            .unregister_user_with_address_now("1001", &old)
            .await
            .unwrap();
        assert!(removed.is_none(), "a late goodbye finds nothing of its own");
        assert!(locator.has_active_binding_for_user("1001").await.unwrap());
        assert_eq!(Entity::find().all(locator.test_connection()).await.unwrap().len(), 1);
    }

    /// Vendor review 2026-12-28 (locator residual): the goodbye loses the
    /// race against an IN-PLACE renewal — same address, same transport, only
    /// `last_modified` moves — so the `Id + Destination + Transport` snapshot
    /// still named the row and the DELETE removed the renewed binding (their
    /// experiment: 1 row deleted, the grace path's `LastModified < cutoff`
    /// already protected). Both grace-free paths now carry `LastModified` in
    /// the snapshot: the DELETE matches 0 rows, the survivors read keeps the
    /// binding and nothing is reported as removed. Same orchestration as the
    /// replacement race above; only the committed change differs.
    async fn assert_in_place_renewal_survives_stale_goodbye(user_scoped: bool) {
        let dir = tempfile::tempdir().unwrap();
        let (locator, writer) = goodbye_race_locator(&dir).await;
        let aor: rsipstack::sip::Uri = "sip:1001@pbx.example.com".try_into().unwrap();
        let addr: SipAddr = SipAddr {
            r#type: Some(Transport::Ws),
            addr: "10.0.0.1:40001".try_into().unwrap(),
        };
        locator
            .register("1001", Some("pbx.example.com"), goodbye_race_binding(&aor, addr.clone()))
            .await
            .unwrap();

        // The renewal `register()` issues for the SAME connection: the same
        // in-place UPDATE, only `last_modified` moves. In flight, holding the
        // write lock, not yet committed.
        let tx = writer.begin().await.unwrap();
        let row = Entity::find().one(&tx).await.unwrap().expect("the seat's row");
        let stale_modified = row.last_modified;
        let mut renewal: ActiveModel = row.into();
        renewal.last_modified = Set(stale_modified + 10);
        renewal.update(&tx).await.unwrap();

        // The old connection's goodbye arrives now: its SELECT reads the
        // pre-renewal row, its DELETE parks on the writer's lock.
        let goodbye = tokio::spawn({
            let locator = locator.clone();
            let addr = addr.clone();
            async move {
                if user_scoped {
                    locator.unregister_user_with_address_now("1001", &addr).await
                } else {
                    locator.unregister_with_address_now(&addr).await
                }
            }
        });
        // Lower bound on the ordering only (SELECT before the commit); the
        // outcome is decided by the lock, never by this wait.
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;

        // The renewal commits — BEFORE the goodbye's DELETE lands.
        tx.commit().await.unwrap();
        let removed = goodbye.await.unwrap().unwrap();
        assert!(
            removed.is_none(),
            "the row is the renewal's — nothing to report as removed: {removed:?}"
        );

        let left = locator.lookup(&aor).await.unwrap();
        assert_eq!(
            left.len(),
            1,
            "the binding renewed in place before the delete survives"
        );
        assert!(locator.has_active_binding_for_user("1001").await.unwrap());
    }

    #[tokio::test]
    async fn stale_goodbye_cannot_delete_a_binding_renewed_in_place_user_scoped() {
        assert_in_place_renewal_survives_stale_goodbye(true).await;
    }

    #[tokio::test]
    async fn stale_goodbye_cannot_delete_a_binding_renewed_in_place_address_scoped() {
        assert_in_place_renewal_survives_stale_goodbye(false).await;
    }

    #[tokio::test]
    async fn stale_goodbye_spares_same_address_renewal() {
        let dir = tempfile::tempdir().unwrap();
        let (locator, writer) = goodbye_race_locator(&dir).await;
        let aor: rsipstack::sip::Uri = "sip:1001@pbx.example.com".try_into().unwrap();
        let old: SipAddr = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "10.0.0.1:40001".try_into().unwrap(),
        };
        locator
            .register(
                "1001",
                Some("pbx.example.com"),
                goodbye_race_binding(&aor, old.clone()),
            )
            .await
            .unwrap();

        let tx = writer.begin().await.unwrap();
        let row = Entity::find()
            .one(&tx)
            .await
            .unwrap()
            .expect("the seat's row");
        let renewed = row.last_modified + 1;
        let mut replacement: ActiveModel = row.into();
        replacement.last_modified = Set(renewed);
        replacement.update(&tx).await.unwrap();

        let goodbye = {
            let locator = locator.clone();
            let old = old.clone();
            tokio::spawn(
                async move { locator.unregister_user_with_address_now("1001", &old).await },
            )
        };
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        tx.commit().await.unwrap();
        assert!(goodbye.await.unwrap().unwrap().is_none());
        assert!(locator.has_active_binding_for_user("1001").await.unwrap());
    }

    /// The same check-then-act race seen from REGISTER's side: the row
    /// vanishes between `register()`'s lookup and its UPDATE (a concurrent
    /// goodbye/unregister commits). The UPDATE then hits 0 rows — a fresh
    /// registration must be inserted, not a 503 for the client to retry
    /// (the registrar maps a storage error to ServiceUnavailable).
    #[tokio::test]
    async fn register_refresh_survives_a_row_removed_between_lookup_and_update() {
        let dir = tempfile::tempdir().unwrap();
        let (locator, writer) = goodbye_race_locator(&dir).await;
        let aor: rsipstack::sip::Uri = "sip:1001@pbx.example.com".try_into().unwrap();
        let old: SipAddr = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "10.0.0.1:40001".try_into().unwrap(),
        };
        let new: SipAddr = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "10.0.0.2:40002".try_into().unwrap(),
        };
        locator
            .register("1001", Some("pbx.example.com"), goodbye_race_binding(&aor, old))
            .await
            .unwrap();
        let row_id = Entity::find()
            .all(locator.test_connection())
            .await
            .unwrap()[0]
            .id;

        // A concurrent goodbye deletes the row and holds the write lock (its
        // transaction still open).
        let tx = writer.begin().await.unwrap();
        Entity::delete_by_id(row_id).exec(&tx).await.unwrap();

        // The seat's refresh REGISTER: its lookup still sees the row (the
        // delete is not committed), its UPDATE parks on the writer's lock.
        let refresh = {
            let locator = locator.clone();
            let aor = aor.clone();
            let new = new.clone();
            tokio::spawn(async move {
                locator
                    .register("1001", Some("pbx.example.com"), goodbye_race_binding(&aor, new))
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        // The goodbye's delete lands first.
        tx.commit().await.unwrap();

        refresh
            .await
            .unwrap()
            .expect("a vanished row turns the refresh into a fresh registration, not an error");
        let left = locator.lookup(&aor).await.unwrap();
        assert_eq!(left.len(), 1, "the refresh inserted a fresh binding");
        assert_eq!(
            left[0].destination.as_ref().map(|d| d.addr.to_string()),
            Some("10.0.0.2:40002".to_string())
        );
        assert!(locator.has_active_binding_for_user("1001").await.unwrap());
    }

    #[tokio::test]
    async fn db_contention_refresh_takes_the_same_row_order_as_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let (locator, _) = goodbye_race_locator(&dir).await;
        let addr = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "192.0.2.10:6000".try_into().unwrap(),
        };
        let binding = |name: &str| {
            let mut location = goodbye_race_binding(&name.parse().unwrap(), addr.clone());
            location.instance_id = Some("shared-device".into());
            location
        };
        let first = binding("sip:first@pbx.example.com");
        locator
            .register("alice", None, first.clone())
            .await
            .unwrap();
        locator
            .register("alice", None, binding("sip:second@pbx.example.com"))
            .await
            .unwrap();
        let db = locator.test_connection();
        db.execute_unprepared(
            "CREATE TABLE lock_order (id INTEGER);
             CREATE TRIGGER log_updates BEFORE UPDATE ON rustpbx_locations
             BEGIN INSERT INTO lock_order VALUES(OLD.id); END",
        )
        .await
        .unwrap();
        locator.register("alice", None, first).await.unwrap();
        let ids = db
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Sqlite,
                "SELECT id FROM lock_order ORDER BY rowid",
            ))
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.try_get::<i64>("", "id").unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 2);
        assert!(
            ids[0] < ids[1],
            "REGISTER and disconnect must both lock in ascending order: {ids:?}"
        );
    }

    #[tokio::test]
    async fn db_contention_disconnect_only_reports_removed_bindings() {
        let addr = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "192.0.2.20:6000".try_into().unwrap(),
        };
        let locator = make_locator_with_webrtc_binding(
            "alice",
            "sip:alice@pbx.example.com",
            "192.0.2.20:6000",
        )
        .await;
        locator
            .db
            .execute_unprepared(&format!(
                "UPDATE rustpbx_locations SET last_modified = last_modified - 60, transport = '{}'",
                Transport::Wss
            ))
            .await
            .unwrap();
        locator
            .db
            .execute_unprepared(
                "CREATE TRIGGER keep_live BEFORE DELETE ON rustpbx_locations
             BEGIN SELECT RAISE(IGNORE); END",
            )
            .await
            .unwrap();
        assert!(
            locator
                .unregister_with_address(&addr)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            locator
                .unregister_with_address_now(&addr)
                .await
                .unwrap()
                .is_none()
        );
        locator
            .db
            .execute_unprepared("DROP TRIGGER keep_live")
            .await
            .unwrap();
        assert_eq!(
            locator
                .unregister_with_address(&addr)
                .await
                .unwrap()
                .unwrap()
                .len(),
            1
        );
    }

    /// The other half of the vendor D fix: scoping the removal to one user +
    /// connection keeps sibling identities on the same connection (a browser
    /// holding a seat and a plain user, two extensions behind one NAT).
    #[tokio::test]
    async fn unregister_user_with_address_now_keeps_sibling_identities_on_the_connection() {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
            .await
            .unwrap();
        let shared: SipAddr = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "192.168.10.50:6060".try_into().unwrap(),
        };
        for user in ["1001", "1002"] {
            locator
                .register(
                    user,
                    Some("pbx.example.com"),
                    Location {
                        aor: format!("sip:{user}@pbx.example.com").try_into().unwrap(),
                        expires: 3600,
                        destination: Some(shared.clone()),
                        transport: Some(Transport::Wss),
                        registered_username: Some(user.into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }

        let removed = locator
            .unregister_user_with_address_now("1001", &shared)
            .await
            .unwrap()
            .expect("1001 rode this connection");
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].registered_username.as_deref(), Some("1001"));
        assert!(!locator.has_active_binding_for_user("1001").await.unwrap());
        assert!(
            locator.has_active_binding_for_user("1002").await.unwrap(),
            "a sibling identity on the same connection keeps its binding"
        );
        assert!(
            locator
                .unregister_user_with_address_now("1001", &shared)
                .await
                .unwrap()
                .is_none(),
            "a replayed goodbye reports nothing"
        );
    }

    /// The Db side of the vendor A (P2, delayed explicit logout) fix:
    /// enumerate a user's unexpired bindings across any realm key / AoR form
    /// (same identity matching as `has_active_binding_for_user`) so the
    /// offline-PUBLISH residual sweep can judge each one's reachability.
    #[tokio::test]
    async fn db_locator_active_bindings_for_user_spans_realms_and_aor_forms() {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
            .await
            .unwrap();
        let mk_binding = |aor_user: &str, port: u16| Location {
            aor: format!("sip:{aor_user}@pbx.example.com").try_into().unwrap(),
            expires: 3600,
            destination: Some(SipAddr {
                r#type: Some(Transport::Wss),
                addr: format!("192.168.10.50:{port}").try_into().unwrap(),
            }),
            transport: Some(Transport::Wss),
            registered_username: Some(aor_user.into()),
            ..Default::default()
        };
        locator
            .register("1001", Some("pbx.example.com"), mk_binding("1001", 6060))
            .await
            .unwrap();
        locator
            .register("1001", Some("other.corp"), mk_binding("1001", 6061))
            .await
            .unwrap();
        // Stored under a DIFFERENT username column; its AoR carries the user.
        locator
            .register("1001-web", Some("other.corp"), mk_binding("1001", 6062))
            .await
            .unwrap();
        locator
            .register("1002", Some("pbx.example.com"), mk_binding("1002", 6070))
            .await
            .unwrap();
        // An expired row of the same user is not "active".
        ActiveModel {
            id: Set(900),
            aor: Set("sip:legacy@pbx.example.com".into()),
            username: Set("1001".into()),
            realm: Set("pbx.example.com".into()),
            expires: Set(60),
            last_modified: Set(now_epoch_secs() - 3600),
            destination: Set("192.168.10.50:6090".into()),
            transport: Set("WSS".into()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            supports_webrtc: Set(false),
            user_agent: Set(None),
            instance_id: Set(None),
        }
        .insert(&locator.db)
        .await
        .unwrap();

        let mut ports: Vec<String> = locator
            .active_bindings_for_user("1001")
            .await
            .unwrap()
            .iter()
            .filter_map(|loc| loc.destination.as_ref().map(|d| d.addr.to_string()))
            .collect();
        ports.sort();
        assert_eq!(
            ports,
            [
                "192.168.10.50:6060".to_string(),
                "192.168.10.50:6061".to_string(),
                "192.168.10.50:6062".to_string(),
            ],
            "every realm key and AoR form, only unexpired rows"
        );
        assert_eq!(locator.active_bindings_for_user("1002").await.unwrap().len(), 1);
        assert!(locator.active_bindings_for_user("1003").await.unwrap().is_empty());
        assert!(locator.active_bindings_for_user("  ").await.unwrap().is_empty());
    }

    /// Regression for issue #248: a multi-line ATA (e.g. Grandstream HT8xx)
    /// reuses ONE +sip.instance UUID across all lines. Registering line 104
    /// must NOT overwrite line 103's destination, because the instance-id
    /// destination refresh is scoped to the same username/realm.
    #[tokio::test]
    async fn db_locator_instance_id_does_not_cross_clobber_other_extension() {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
            .await
            .expect("create db locator");

        let instance_id = "urn:uuid:grandstream-ht8xx-shared".to_string();
        let realm = Some("pbx.example.com");

        // Line 103 registers on port 6060 with the shared instance_id.
        let aor_103: rsipstack::sip::Uri = "sip:103@lan.invalid".try_into().expect("valid aor 103");
        let dest_103 = SipAddr {
            r#type: Some(Transport::Udp),
            addr: "192.168.10.50:6060".try_into().expect("valid dest 103"),
        };
        locator
            .register(
                "103",
                realm,
                Location {
                    aor: aor_103.clone(),
                    expires: 120,
                    destination: Some(dest_103.clone()),
                    instance_id: Some(instance_id.clone()),
                    ..Default::default()
                },
            )
            .await
            .expect("register 103");

        // Line 104 registers on port 6062 with the SAME instance_id.
        let aor_104: rsipstack::sip::Uri = "sip:104@lan.invalid".try_into().expect("valid aor 104");
        let dest_104 = SipAddr {
            r#type: Some(Transport::Udp),
            addr: "192.168.10.50:6062".try_into().expect("valid dest 104"),
        };
        locator
            .register(
                "104",
                realm,
                Location {
                    aor: aor_104.clone(),
                    expires: 120,
                    destination: Some(dest_104.clone()),
                    instance_id: Some(instance_id.clone()),
                    ..Default::default()
                },
            )
            .await
            .expect("register 104");

        // 103 must still point at 6060 — not have been overwritten by 104.
        let locations_103 = locator.lookup(&aor_103).await.expect("lookup 103");
        assert_eq!(locations_103.len(), 1, "103 must still resolve");
        assert_eq!(
            locations_103[0]
                .destination
                .as_ref()
                .map(|d| d.addr.to_string()),
            Some("192.168.10.50:6060".to_string()),
            "103 destination must remain its own port (no cross-clobber)"
        );

        // 104 must point at 6062.
        let locations_104 = locator.lookup(&aor_104).await.expect("lookup 104");
        assert_eq!(locations_104.len(), 1, "104 must resolve");
        assert_eq!(
            locations_104[0]
                .destination
                .as_ref()
                .map(|d| d.addr.to_string()),
            Some("192.168.10.50:6062".to_string()),
            "104 destination must be its own port"
        );
    }

    /// Backdate every row of `username` by `age_secs` so it looks registered
    /// in the past (simulating a client that vanished without unregistering).
    async fn backdate_rows(locator: &DbLocator, username: &str, age_secs: i64) {
        let backdated = now_epoch_secs() - age_secs;
        Entity::update_many()
            .col_expr(Column::LastModified, Expr::value(backdated))
            .filter(Column::Username.eq(username))
            .exec(&locator.db)
            .await
            .expect("backdate rows");
    }

    /// The client never sent unregister and the WS connection dropped without
    /// a Close frame. The sweep must remove the expired binding and return it
    /// so the caller (sweep task in server.rs) can broadcast Offline. Rows
    /// with expires == 0 ("never expire") must be kept. The backend itself
    /// must NOT emit an Offline event for swept rows — that is the sweep
    /// task's job; emitting here as well would duplicate the event.
    #[tokio::test]
    async fn sweep_expired_removes_and_returns_expired_rows() {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
            .await
            .expect("create db locator");
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        locator.set_event_sender(Some(tx));

        let aor: rsipstack::sip::Uri = "sip:alice@pbx.example.com".try_into().expect("aor");
        locator
            .register(
                "alice",
                Some("pbx.example.com"),
                Location {
                    aor: aor.clone(),
                    expires: 60,
                    destination: Some(SipAddr {
                        r#type: Some(Transport::Udp),
                        addr: "192.0.2.10:5060".try_into().expect("destination"),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("register alice");

        // A never-expire binding (expires == 0) inserted directly, older than
        // any grace period — must survive the sweep.
        let now = now_epoch_secs();
        Entity::insert(ActiveModel {
            aor: Set("sip:carol@pbx.example.com".to_string()),
            expires: Set(0),
            username: Set("carol".to_string()),
            realm: Set("pbx.example.com".to_string()),
            destination: Set("192.0.2.30:5060".to_string()),
            transport: Set("UDP".to_string()),
            last_modified: Set(now - 7200),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            supports_webrtc: Set(false),
            user_agent: Set(None),
            instance_id: Set(None),
            id: sea_orm::ActiveValue::NotSet,
        })
        .exec(&locator.db)
        .await
        .expect("insert never-expire row");

        // Alice's old binding expired, but a newer binding for the same
        // registered identity is still active. Removing the old binding must
        // not report Alice offline.
        backdate_rows(&locator, "alice", 3600).await;
        let fresh_alice_aor: rsipstack::sip::Uri =
            format!("sip:{}@{}", "alice-new", "pbx.example.com")
                .try_into()
                .expect("fresh alice aor");
        locator
            .register(
                "alice",
                Some("pbx.example.com"),
                Location {
                    aor: fresh_alice_aor.clone(),
                    expires: 60,
                    destination: Some(SipAddr {
                        r#type: Some(Transport::Udp),
                        addr: "192.0.2.11:5060".try_into().expect("fresh destination"),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("register fresh alice binding");

        // Bob has no replacement binding and therefore really becomes
        // offline when his expired binding is swept.
        let bob_aor: rsipstack::sip::Uri = format!("sip:{}@{}", "bob", "pbx.example.com")
            .try_into()
            .expect("bob aor");
        locator
            .register(
                "bob",
                Some("pbx.example.com"),
                Location {
                    aor: bob_aor.clone(),
                    expires: 60,
                    destination: Some(SipAddr {
                        r#type: Some(Transport::Udp),
                        addr: "192.0.2.20:5060".try_into().expect("bob destination"),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("register bob");
        backdate_rows(&locator, "bob", 3600).await;

        let swept = sweep_offline_locations(&locator)
            .await
            .expect("sweep expired");
        assert_eq!(
            swept.len(),
            1,
            "only the fully offline identity is reported"
        );
        assert_eq!(swept[0].aor, bob_aor);
        assert_eq!(
            swept[0].transport,
            Some(Transport::Udp),
            "swept location keeps its transport"
        );

        // Sweep must not emit Offline itself (server.rs sweep task does).
        assert!(
            rx.try_recv().is_err(),
            "sweep_expired must not emit Offline events"
        );

        // Alice's stale row is gone while her fresh binding and Carol's
        // never-expire row survive.
        let stale_alice = Entity::find()
            .filter(Column::Aor.eq(aor.to_string()))
            .one(&locator.db)
            .await
            .expect("query stale alice");
        assert!(stale_alice.is_none(), "expired binding must be removed");
        let fresh_alice_lookup = locator
            .lookup(&fresh_alice_aor)
            .await
            .expect("lookup fresh alice");
        assert_eq!(fresh_alice_lookup.len(), 1, "fresh binding must survive");
        assert!(
            locator
                .has_active_bindings("carol", Some("pbx.example.com"))
                .await
                .expect("carol active bindings"),
            "expires == 0 means never expire — carol must stay active after the sweep"
        );
        let carol_rows = Entity::find()
            .filter(Column::Username.eq("carol"))
            .all(&locator.db)
            .await
            .expect("query carol rows");
        assert_eq!(carol_rows.len(), 1, "never-expire row must not be swept");
    }

    /// Regression for the DB offline chain: a client that stops refreshing
    /// REGISTER must surface as Offline carrying its registration identity and
    /// pass the active-binding gate. Mirrors the RedisLocator test so both
    /// backends stay in lockstep.
    #[tokio::test]
    async fn sweep_expired_location_keeps_registered_identity() {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
            .await
            .expect("create db locator");

        let aor: rsipstack::sip::Uri = "sip:46ih70eb@adu5tvgvvbah.invalid;transport=ws"
            .try_into()
            .expect("contact aor");
        locator
            .register(
                "carol",
                Some("pbx.example.com"),
                Location {
                    aor: aor.clone(),
                    expires: 30,
                    destination: Some(SipAddr {
                        r#type: Some(Transport::Wss),
                        addr: "192.0.2.10:5060".try_into().expect("destination"),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("register carol");

        // Client vanished: no unregister, binding is far past expiry+grace.
        backdate_rows(&locator, "carol", 3600).await;

        let swept = sweep_offline_locations(&locator)
            .await
            .expect("sweep expired");
        assert_eq!(swept.len(), 1, "stale DB binding must be swept");
        assert_eq!(
            swept[0].registered_username.as_deref(),
            Some("carol"),
            "swept location must keep the registration identity"
        );
        assert_eq!(
            swept[0].registered_realm.as_deref(),
            Some("pbx.example.com"),
        );
        assert_eq!(swept[0].aor, aor);
    }

    /// When `lookup` opportunistically deletes expired rows, the backend must
    /// broadcast LocatorEvent::Offline for them — the client vanished without
    /// unregistering, so this is the only offline signal downstream consumers
    /// (presence, CC agent state, cluster peers, locator_webhook) get.
    #[tokio::test]
    async fn lookup_emits_offline_event_for_expired_rows() {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
            .await
            .expect("create db locator");
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        locator.set_event_sender(Some(tx));

        let aor: rsipstack::sip::Uri = "sip:bob@pbx.example.com".try_into().expect("aor");
        locator
            .register(
                "bob",
                Some("pbx.example.com"),
                Location {
                    aor: aor.clone(),
                    expires: 60,
                    destination: Some(SipAddr {
                        r#type: Some(Transport::Ws),
                        addr: "192.0.2.20:8080".try_into().expect("destination"),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("register bob");

        backdate_rows(&locator, "bob", 3600).await;

        // The lookup finds the (now expired) row, deletes it and reports it.
        let locations = locator.lookup(&aor).await.expect("lookup bob");
        assert!(locations.is_empty(), "expired binding must not resolve");

        let event = rx
            .try_recv()
            .expect("lookup must emit Offline for expired rows");
        match event {
            LocatorEvent::Offline(removed, reason) => {
                assert_eq!(reason, crate::proxy::locator::LocatorOfflineReason::Expired);
                assert_eq!(removed.len(), 1);
                assert_eq!(removed[0].aor, aor);
            }
            other => panic!("expected LocatorEvent::Offline, got {other:?}"),
        }

        // Row is gone — a second lookup neither resolves nor emits again.
        let locations = locator.lookup(&aor).await.expect("second lookup");
        assert!(locations.is_empty());
        assert!(rx.try_recv().is_err(), "no duplicate Offline event");
    }

    /// Without an attached sender (e.g. standalone use in tests) lookup must
    /// still delete expired rows silently and keep working.
    #[tokio::test]
    async fn lookup_without_event_sender_still_cleans_expired_rows() {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
            .await
            .expect("create db locator");

        let aor: rsipstack::sip::Uri = "sip:dave@pbx.example.com".try_into().expect("aor");
        locator
            .register(
                "dave",
                Some("pbx.example.com"),
                Location {
                    aor: aor.clone(),
                    expires: 60,
                    destination: Some(SipAddr {
                        r#type: Some(Transport::Udp),
                        addr: "192.0.2.40:5060".try_into().expect("destination"),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("register dave");

        backdate_rows(&locator, "dave", 3600).await;

        let locations = locator.lookup(&aor).await.expect("lookup dave");
        assert!(locations.is_empty(), "expired binding must not resolve");

        let remaining = Entity::find()
            .filter(Column::Username.eq("dave"))
            .all(&locator.db)
            .await
            .expect("query dave rows");
        assert!(remaining.is_empty(), "expired row must be deleted");
    }

    #[tokio::test]
    async fn expired_snapshot_cleanup_preserves_a_refreshed_binding() {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".to_string(), true)
            .await
            .expect("create db locator");
        let aor: rsipstack::sip::Uri = format!("sip:{}@{}", "alice", "pbx.example.com")
            .try_into()
            .expect("valid aor");
        let location = Location {
            aor: aor.clone(),
            expires: 60,
            destination: Some(SipAddr {
                r#type: Some(Transport::Udp),
                addr: "192.0.2.10:5060".try_into().expect("destination"),
            }),
            ..Default::default()
        };
        locator
            .register("alice", Some("pbx.example.com"), location.clone())
            .await
            .expect("register stale snapshot");
        backdate_rows(&locator, "alice", 3600).await;
        let stale = Entity::find()
            .filter(Column::Username.eq("alice"))
            .one(&locator.db)
            .await
            .expect("read stale snapshot")
            .expect("stale row");

        locator
            .register("alice", Some("pbx.example.com"), location)
            .await
            .expect("refresh binding");
        let removed = locator
            .delete_expired_snapshots(vec![stale], now_epoch_secs(), Instant::now())
            .await
            .expect("compare-and-delete stale snapshot");

        assert!(removed.is_empty(), "the refreshed row was not removed");
        assert_eq!(
            locator
                .lookup(&aor)
                .await
                .expect("lookup refreshed binding")
                .len(),
            1,
            "the refreshed binding must remain routable"
        );
    }
}

#[cfg(test)]
mod reception_diagnostics_tests {
    use super::*;

    #[tokio::test]
    async fn reception_diagnostics_locator_read_is_strict_and_never_cleans_expired_rows() {
        let locator = DbLocator::new_with_migrate("sqlite::memory:".into(), false)
            .await
            .unwrap();
        let uri: rsipstack::sip::Uri = "sip:489220@127.0.0.1".parse().unwrap();
        assert!(
            locator.diagnostic_lookup(&uri).await.is_err(),
            "missing schema is not an empty registration list"
        );
        locator.migrate().await.unwrap();
        let now = chrono::Utc::now();
        for (id, realm, age) in [
            (1, "localhost", 0),
            (2, "localhost", 200),
            (3, "other.invalid", 0),
        ] {
            ActiveModel {
                id: Set(id),
                aor: Set(format!("sip:489220@{realm}")),
                username: Set("489220".into()),
                realm: Set(realm.into()),
                expires: Set(60),
                last_modified: Set(now_epoch_secs() - age),
                destination: Set("127.0.0.1:5060".into()),
                transport: Set("UDP".into()),
                created_at: Set(now),
                updated_at: Set(now),
                supports_webrtc: Set(false),
                user_agent: Set(None),
                instance_id: Set(None),
            }
            .insert(&locator.db)
            .await
            .unwrap();
        }
        let rows = locator.diagnostic_lookup(&uri).await.unwrap();
        assert_eq!(
            rows.len(),
            1,
            "only live binding in requested realm qualifies"
        );
        assert_eq!(
            Entity::find().count(&locator.db).await.unwrap(),
            3,
            "diagnosis must not delete expired or unrelated registrations"
        );
    }

    #[tokio::test]
    async fn reception_diagnostics_uses_the_real_registration_identity_normalization() {
        let locator = DbLocator::new("sqlite::memory:".into()).await.unwrap();
        locator.set_realm_checker(std::sync::Arc::new(|realm| {
            let local = realm.eq_ignore_ascii_case("pbx.example.test");
            Box::pin(async move { local })
        }));
        let contact: rsipstack::sip::Uri = "sip:device-token@browser.invalid;transport=ws"
            .parse()
            .unwrap();
        locator
            .register(
                "Agent-X",
                Some("PBX.EXAMPLE.TEST"),
                Location {
                    aor: contact.clone(),
                    expires: 120,
                    destination: Some(SipAddr {
                        r#type: Some(rsipstack::sip::transport::Transport::Wss),
                        addr: "192.0.2.10:443".try_into().unwrap(),
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let target: rsipstack::sip::Uri = "sip:AGENT-X@pbx.example.test".parse().unwrap();
        assert_eq!(locator.lookup(&target).await.unwrap().len(), 1);
        let rows_before = Entity::find().all(&locator.db).await.unwrap();
        let diagnosed = locator.diagnostic_lookup(&target).await.unwrap();
        assert_eq!(
            diagnosed.len(),
            1,
            "a valid configured-realm registration must not be reported offline"
        );
        assert_eq!(diagnosed[0].aor, contact);
        let unrelated: rsipstack::sip::Uri = "sip:agent-x@other.example.test".parse().unwrap();
        assert!(
            locator
                .diagnostic_lookup(&unrelated)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            Entity::find().all(&locator.db).await.unwrap(),
            rows_before,
            "diagnosis must preserve registration rows"
        );
    }
}
