use anyhow::{Context, Result, anyhow};
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, Set,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::Config;
use crate::models::config_entry;

/// Read + parse an addon TOML document (`cc.toml`, `observability.toml`, …),
/// decrypting cipher-managed values through the config cipher first so
/// credentials in these files share the main config's handling. `Ok(None)`
/// when the file does not exist.
pub async fn read_addon_toml<T: serde::de::DeserializeOwned>(
    path: &Path,
    cipher: Option<&dyn rustpbx_crypto::FieldCipher>,
    value_markers: &[String],
) -> Result<Option<T>> {
    let contents = match tokio::fs::read_to_string(path).await {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| format!("failed to read config file {}", path.display()));
        }
    };
    let mut doc: toml::Value = toml::from_str(&contents)
        .with_context(|| format!("{} is not valid TOML", path.display()))?;
    if let Some(cipher) = cipher.filter(|cipher| cipher.is_enabled()) {
        rustpbx_crypto::walk::decode_toml_values(cipher, value_markers, &mut doc).await?;
    }
    Ok(Some(doc.try_into()?))
}

#[derive(Clone)]
pub enum GeneratedConfigStore {
    FileSystem {
        root: PathBuf,
        /// Config-scoped cipher; `None` = passthrough (docs at rest stay
        /// plaintext). Callers that reach a store without an AppState must
        /// only handle categories without credentials (queue / ivr /
        /// cc_transfer today) — see `with_cipher`.
        cipher: Option<Arc<dyn rustpbx_crypto::FieldCipher>>,
        /// Substrings marking values as cipher-managed regardless of key
        /// name (e.g. `KMS_SECRET[` inside a `database_url`).
        value_markers: Vec<String>,
    },
    Database {
        db: DatabaseConnection,
        cipher: Option<Arc<dyn rustpbx_crypto::FieldCipher>>,
        value_markers: Vec<String>,
    },
}

impl GeneratedConfigStore {
    pub fn fs(root: PathBuf) -> Self {
        Self::FileSystem {
            root,
            cipher: None,
            value_markers: Vec::new(),
        }
    }

    pub fn db(db: DatabaseConnection) -> Self {
        Self::Database {
            db,
            cipher: None,
            value_markers: Vec::new(),
        }
    }

    pub fn from_config(config: &Config, db: &DatabaseConnection) -> Self {
        if config.proxy.use_db_config() {
            Self::Database {
                db: db.clone(),
                cipher: None,
                value_markers: Vec::new(),
            }
        } else {
            Self::FileSystem {
                root: config.config_dir(),
                cipher: None,
                value_markers: Vec::new(),
            }
        }
    }

    /// The configured marker substrings for the value-driven rule.
    fn value_markers(&self) -> Vec<String> {
        self.value_markers_field().clone()
    }

    fn cipher_field(&self) -> Option<Arc<dyn rustpbx_crypto::FieldCipher>> {
        match self {
            Self::FileSystem { cipher, .. } | Self::Database { cipher, .. } => cipher.clone(),
        }
    }

    fn value_markers_field(&self) -> Vec<String> {
        match self {
            Self::FileSystem { value_markers, .. } | Self::Database { value_markers, .. } => {
                value_markers.clone()
            }
        }
    }

    /// Attach the config-scoped cipher (from the app's
    /// `core.cipher.handles().config`). Every store that reads or writes
    /// categories which may carry credentials (trunk / sipflow / storage /
    /// release / acd / console settings) MUST attach it; stores for
    /// credential-free categories (queue / ivr / cc_transfer) and tests may
    /// stay passthrough.
    pub fn with_cipher(mut self, cipher: Arc<dyn rustpbx_crypto::FieldCipher>) -> Self {
        match &mut self {
            Self::FileSystem { cipher: slot, .. } | Self::Database { cipher: slot, .. } => {
                *slot = Some(cipher);
            }
        }
        self
    }

    /// Decrypt a stored document. Parses it as TOML first, then JSON; the
    /// walk is byte-faithful — content with nothing to decrypt is returned
    /// untouched.
    async fn decipher_content(
        &self,
        cipher: &Arc<dyn rustpbx_crypto::FieldCipher>,
        markers: &[String],
        content: String,
    ) -> Result<String> {
        if let Ok(mut doc) = toml::from_str::<toml::Value>(&content) {
            if rustpbx_crypto::walk::decode_toml_values(cipher.as_ref(), markers, &mut doc)
                .await?
            {
                return Ok(toml::to_string_pretty(&doc)?);
            }
            return Ok(content);
        }
        if let Ok(mut doc) = serde_json::from_str::<serde_json::Value>(&content) {
            if rustpbx_crypto::walk::decode_json_values(cipher.as_ref(), markers, &mut doc)
                .await?
            {
                return Ok(serde_json::to_string(&doc)?);
            }
        }
        Ok(content)
    }

    /// Encrypt sensitive values before persisting a document. Crypto
    /// failures FAIL the write: a config save must not silently store
    /// plaintext secrets (availability-first applies to CDRs, not here).
    async fn encipher_content(
        &self,
        cipher: &Arc<dyn rustpbx_crypto::FieldCipher>,
        markers: &[String],
        content: &str,
    ) -> Result<String> {
        if let Ok(mut doc) = toml::from_str::<toml::Value>(content) {
            if rustpbx_crypto::walk::encode_toml_values(cipher.as_ref(), &mut doc, markers)
                .await?
            {
                return Ok(toml::to_string_pretty(&doc)?);
            }
            return Ok(content.to_string());
        }
        if let Ok(mut doc) = serde_json::from_str::<serde_json::Value>(content) {
            if rustpbx_crypto::walk::encode_json_values(cipher.as_ref(), &mut doc, markers)
                .await?
            {
                return Ok(serde_json::to_string(&doc)?);
            }
        }
        Ok(content.to_string())
    }

    /// Parse a virtual config-store URI of the form `db://<category>/<name>`.
    /// Returns `Some((category, name))` when the prefix matches and both
    /// segments are non-empty, or `None` otherwise.
    pub fn parse_db_uri(uri: &str) -> Option<(&str, &str)> {
        let rest = uri.strip_prefix("db://")?;
        let idx = rest.find('/')?;
        let category = &rest[..idx];
        let name = &rest[idx + 1..];
        if category.is_empty() || name.is_empty() {
            return None;
        }
        Some((category, name))
    }

    pub fn is_db(&self) -> bool {
        matches!(self, Self::Database { .. })
    }

    pub async fn read(&self, category: &str, name: &str) -> Result<Option<String>> {
        let content = match self {
            Self::FileSystem { root, .. } => {
                let path = root.join(category).join(name);
                match tokio::fs::read_to_string(&path).await {
                    Ok(content) => Ok(Some(content)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e)
                        .with_context(|| format!("failed to read config file {}", path.display())),
                }
            }
            Self::Database { db, .. } => {
                let result = config_entry::Entity::find()
                    .filter(config_entry::Column::Category.eq(category))
                    .filter(config_entry::Column::EntryName.eq(name))
                    .one(db)
                    .await
                    .map_err(|e| anyhow!("db config read error: {e}"))?;
                Ok(result.map(|m| m.content))
            }
        }?;
        let markers = self.value_markers();
        match content {
            Some(content) => match self.cipher_field() {
                Some(cipher) => Ok(Some(self.decipher_content(&cipher, &markers, content).await?)),
                None => Ok(Some(content)),
            },
            None => Ok(None),
        }
    }

    pub async fn write(&self, category: &str, name: &str, content: &str) -> Result<()> {
        // No cipher attached = passthrough: only credential-free categories
        // and tests are allowed to reach this path (see `with_cipher`).
        let markers = self.value_markers();
        let content = match self.cipher_field() {
            Some(cipher) => self.encipher_content(&cipher, &markers, content).await?,
            None => content.to_string(),
        };
        match self {
            Self::FileSystem { root, .. } => {
                let path = root.join(category).join(name);
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await.with_context(|| {
                        format!("failed to create directory {}", parent.display())
                    })?;
                }
                tokio::fs::write(&path, content)
                    .await
                    .with_context(|| format!("failed to write config file {}", path.display()))?;
                Ok(())
            }
            Self::Database { db, .. } => self.write_inner(db, category, name, &content).await,
        }
    }

    pub async fn delete(&self, category: &str, name: &str) -> Result<()> {
        match self {
            Self::FileSystem { root, .. } => {
                let path = root.join(category).join(name);
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e).with_context(|| {
                        format!("failed to delete config file {}", path.display())
                    }),
                }
            }
            Self::Database { db, .. } => {
                config_entry::Entity::delete_many()
                    .filter(config_entry::Column::Category.eq(category))
                    .filter(config_entry::Column::EntryName.eq(name))
                    .exec(db)
                    .await
                    .map_err(|e| anyhow!("db config delete error: {e}"))?;
                Ok(())
            }
        }
    }

    pub async fn list_names(&self, category: &str) -> Result<Vec<String>> {
        match self {
            Self::FileSystem { root, .. } => {
                let dir = root.join(category);
                let mut entries = match tokio::fs::read_dir(&dir).await {
                    Ok(entries) => entries,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!("failed to read directory {}", dir.display())
                        });
                    }
                };
                let mut names = Vec::new();
                while let Some(entry) = entries.next_entry().await? {
                    if entry.file_type().await?.is_file() {
                        if let Some(name) = entry.file_name().to_str() {
                            names.push(name.to_string());
                        }
                    }
                }
                names.sort();
                Ok(names)
            }
            Self::Database { db, .. } => {
                let results = config_entry::Entity::find()
                    .filter(config_entry::Column::Category.eq(category))
                    .select_only()
                    .column(config_entry::Column::EntryName)
                    .order_by_asc(config_entry::Column::EntryName)
                    .into_tuple::<(String,)>()
                    .all(db)
                    .await
                    .map_err(|e| anyhow!("db config list error: {e}"))?;
                let names: Vec<String> = results.into_iter().map(|(n,)| n).collect();
                Ok(names)
            }
        }
    }

    pub async fn exists(&self, category: &str, name: &str) -> Result<bool> {
        match self {
            Self::FileSystem { root, .. } => Ok(root.join(category).join(name).exists()),
            Self::Database { db, .. } => {
                let count = config_entry::Entity::find()
                    .filter(config_entry::Column::Category.eq(category))
                    .filter(config_entry::Column::EntryName.eq(name))
                    .count(db)
                    .await
                    .map_err(|e| anyhow!("db config count error: {e}"))?;
                Ok(count > 0)
            }
        }
    }

    pub async fn cleanup_category(&self, category: &str) -> Result<()> {
        match self {
            Self::FileSystem { root, .. } => {
                let dir = root.join(category);
                if !dir.exists() {
                    return Ok(());
                }
                let mut entries = tokio::fs::read_dir(&dir)
                    .await
                    .with_context(|| format!("failed to read directory {}", dir.display()))?;
                while let Some(entry) = entries.next_entry().await? {
                    let path = entry.path();
                    if path.is_file() {
                        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                            if name.ends_with(".generated.toml") {
                                let _ = tokio::fs::remove_file(&path).await;
                            }
                        }
                    }
                }
                Ok(())
            }
            Self::Database { db, .. } => {
                config_entry::Entity::delete_many()
                    .filter(config_entry::Column::Category.eq(category))
                    .filter(config_entry::Column::EntryName.like("%.generated.toml"))
                    .exec(db)
                    .await
                    .map_err(|e| anyhow!("db config cleanup error: {e}"))?;
                Ok(())
            }
        }
    }

    async fn write_inner(
        &self,
        db: &DatabaseConnection,
        category: &str,
        name: &str,
        content: &str,
    ) -> Result<()> {
        let now = chrono::Utc::now();

        let model = config_entry::ActiveModel {
            category: Set(category.to_string()),
            entry_name: Set(name.to_string()),
            content: Set(content.to_string()),
            is_generated: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };

        if let Err(e) = config_entry::Entity::insert(model)
            .on_conflict(
                sea_orm::sea_query::OnConflict::columns([
                    config_entry::Column::Category,
                    config_entry::Column::EntryName,
                ])
                .update_columns([
                    config_entry::Column::Content,
                    config_entry::Column::IsGenerated,
                    config_entry::Column::UpdatedAt,
                ])
                .to_owned(),
            )
            .exec(db)
            .await
        {
            // No-op upsert (identical resave), not a failure.
            if !crate::db_report::is_noop_upsert(&e) {
                return Err(anyhow!("db config upsert error: {e}"));
            }
            tracing::debug!(
                category = %category,
                name = %name,
                "config upsert matched an identical row"
            );
        }

        Ok(())
    }

    /// Get the root path (only meaningful for FileSystem mode)
    pub fn root_path(&self) -> Option<&Path> {
        match self {
            Self::FileSystem { root, .. } => Some(root),
            Self::Database { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::Database;

    // ── parse_db_uri ──────────────────────────────────────────────────────────

    #[test]
    fn parse_db_uri_valid_ivr() {
        let r = GeneratedConfigStore::parse_db_uri("db://ivr/main.generated.toml");
        assert_eq!(r, Some(("ivr", "main.generated.toml")));
    }

    #[test]
    fn parse_db_uri_valid_other_categories() {
        assert_eq!(
            GeneratedConfigStore::parse_db_uri("db://routes/routes.generated.toml"),
            Some(("routes", "routes.generated.toml"))
        );
        assert_eq!(
            GeneratedConfigStore::parse_db_uri("db://queue/my_queue.toml"),
            Some(("queue", "my_queue.toml"))
        );
        assert_eq!(
            GeneratedConfigStore::parse_db_uri("db://trunks/trunks.generated.toml"),
            Some(("trunks", "trunks.generated.toml"))
        );
        assert_eq!(
            GeneratedConfigStore::parse_db_uri("db://acl/acl.generated.toml"),
            Some(("acl", "acl.generated.toml"))
        );
    }

    #[test]
    fn parse_db_uri_non_db_paths() {
        // Absolute filesystem path
        assert_eq!(
            GeneratedConfigStore::parse_db_uri("/etc/ivr/main.toml"),
            None
        );
        // Relative filesystem path
        assert_eq!(
            GeneratedConfigStore::parse_db_uri("config/ivr/main.toml"),
            None
        );
        // Random protocol
        assert_eq!(
            GeneratedConfigStore::parse_db_uri("http://example.com/x"),
            None
        );
        assert_eq!(
            GeneratedConfigStore::parse_db_uri("file:///tmp/x.toml"),
            None
        );
        // Empty
        assert_eq!(GeneratedConfigStore::parse_db_uri(""), None);
    }

    #[test]
    fn parse_db_uri_edge_cases() {
        // Just the scheme, no category/name
        assert_eq!(GeneratedConfigStore::parse_db_uri("db://"), None);
        // No name segment
        assert_eq!(GeneratedConfigStore::parse_db_uri("db://ivr"), None);
        assert_eq!(GeneratedConfigStore::parse_db_uri("db://ivr/"), None);
        // Empty category
        assert_eq!(GeneratedConfigStore::parse_db_uri("db:///x.toml"), None);
        // Extra slashes (name is everything after first slash)
        assert_eq!(
            GeneratedConfigStore::parse_db_uri("db://ivr/sub/dir/file.toml"),
            Some(("ivr", "sub/dir/file.toml"))
        );
    }

    // ── DB round-trip ─────────────────────────────────────────────────────────

    async fn setup_db() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        // Run the core migrator to create config_entries table
        let schema = sea_orm::Schema::new(db.get_database_backend());
        let stmt = schema.create_table_from_entity(config_entry::Entity);
        // Build the SQL for the current backend
        use sea_orm::{ConnectionTrait, sea_query::SqliteQueryBuilder};
        let sql = stmt.to_string(SqliteQueryBuilder);
        db.execute_unprepared(&sql).await.unwrap();
        // Create the unique index on (category, entry_name) — same as the migration
        db.execute_unprepared(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_config_entries_category_name \
             ON config_entries (category, entry_name)",
        )
        .await
        .unwrap();
        db
    }

    #[tokio::test]
    async fn db_write_read_roundtrip() {
        let db = setup_db().await;
        let store = GeneratedConfigStore::Database { db: db.clone(), cipher: None, value_markers: Vec::new() };

        store
            .write("ivr", "test.generated.toml", "some_content")
            .await
            .unwrap();

        let content = store.read("ivr", "test.generated.toml").await.unwrap();
        assert_eq!(content, Some("some_content".to_string()));
    }

    #[tokio::test]
    async fn config_content_upgrade_widens_text_and_skips_existing_mediumtext() {
        use sea_orm::{DbBackend, MockDatabase, MockExecResult, Statement, Transaction};
        use sea_orm_migration::{MigratorTrait, SchemaManager};

        for column_type in ["text", "mediumtext"] {
            let db = MockDatabase::new(DbBackend::MySql)
                .append_query_results([vec![std::collections::BTreeMap::from([(
                    "DATA_TYPE".to_string(),
                    sea_orm::Value::from(column_type),
                )])]])
                .append_exec_results([MockExecResult::default()])
                .into_connection();
            let migrations = crate::models::migration::Migrator::migrations();
            let migration = migrations
                .iter()
                .find(|migration| migration.name() == "m20261012_000001_config_entries_mediumtext")
                .unwrap();
            migration.up(&SchemaManager::new(&db)).await.unwrap();
            let statements = db.into_transaction_log();
            if column_type == "text" {
                assert_eq!(
                    statements.last(),
                    Some(&Transaction::one(Statement::from_string(
                        DbBackend::MySql,
                        "ALTER TABLE config_entries MODIFY COLUMN content MEDIUMTEXT NOT NULL",
                    )))
                );
            } else {
                assert_eq!(statements.len(), 1, "only schema inspection is needed");
            }
        }
    }

    #[tokio::test]
    async fn db_exists() {
        let db = setup_db().await;
        let store = GeneratedConfigStore::Database { db: db.clone(), cipher: None, value_markers: Vec::new() };

        store.write("ivr", "exists_test.toml", "x").await.unwrap();

        assert!(store.exists("ivr", "exists_test.toml").await.unwrap());
        assert!(!store.exists("ivr", "nonexistent.toml").await.unwrap());
    }

    #[tokio::test]
    async fn db_list_names() {
        let db = setup_db().await;
        let store = GeneratedConfigStore::Database { db: db.clone(), cipher: None, value_markers: Vec::new() };

        store.write("ivr", "a.toml", "1").await.unwrap();
        store.write("ivr", "b.toml", "2").await.unwrap();
        store.write("queue", "q.toml", "3").await.unwrap();

        let ivr_names = store.list_names("ivr").await.unwrap();
        assert_eq!(ivr_names, vec!["a.toml", "b.toml"]);

        let queue_names = store.list_names("queue").await.unwrap();
        assert_eq!(queue_names, vec!["q.toml"]);
    }

    #[tokio::test]
    async fn db_delete() {
        let db = setup_db().await;
        let store = GeneratedConfigStore::Database { db: db.clone(), cipher: None, value_markers: Vec::new() };

        store.write("ivr", "del_test.toml", "x").await.unwrap();
        assert!(store.exists("ivr", "del_test.toml").await.unwrap());

        store.delete("ivr", "del_test.toml").await.unwrap();
        assert!(!store.exists("ivr", "del_test.toml").await.unwrap());
    }

    #[tokio::test]
    async fn db_cleanup_category_preserves_non_generated() {
        let db = setup_db().await;
        let store = GeneratedConfigStore::Database { db: db.clone(), cipher: None, value_markers: Vec::new() };

        store.write("ivr", "a.generated.toml", "x").await.unwrap();
        store.write("ivr", "b.generated.toml", "y").await.unwrap();
        store.write("ivr", "handwritten.toml", "z").await.unwrap();

        store.cleanup_category("ivr").await.unwrap();

        // generated files should be removed
        assert!(!store.exists("ivr", "a.generated.toml").await.unwrap());
        assert!(!store.exists("ivr", "b.generated.toml").await.unwrap());
        // handwritten should survive
        assert!(store.exists("ivr", "handwritten.toml").await.unwrap());
    }

    #[tokio::test]
    async fn db_upsert_overwrites_content() {
        let db = setup_db().await;
        let store = GeneratedConfigStore::Database { db: db.clone(), cipher: None, value_markers: Vec::new() };

        store.write("ivr", "upsert.toml", "first").await.unwrap();
        store.write("ivr", "upsert.toml", "second").await.unwrap();

        let content = store.read("ivr", "upsert.toml").await.unwrap();
        assert_eq!(content, Some("second".to_string()));

        // Only one row should exist
        use crate::models::config_entry;
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let count = config_entry::Entity::find()
            .filter(config_entry::Column::Category.eq("ivr"))
            .filter(config_entry::Column::EntryName.eq("upsert.toml"))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn db_read_nonexistent_returns_none() {
        let db = setup_db().await;
        let store = GeneratedConfigStore::Database { db, cipher: None, value_markers: Vec::new() };
        let content = store.read("ivr", "nonexistent.toml").await.unwrap();
        assert_eq!(content, None);
    }

    // ── from_config ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn from_config_uses_db_when_generated_db_is_true() {
        let db = setup_db().await;
        let mut config = crate::config::Config::default();
        config.proxy.generated_db = true;

        let store = GeneratedConfigStore::from_config(&config, &db);

        assert!(
            store.is_db(),
            "should use Database variant when generated_db=true"
        );

        // Verify read/write works through the from_config path
        store
            .write("ivr", "from_config_test.toml", "hello from_config")
            .await
            .unwrap();
        let content = store.read("ivr", "from_config_test.toml").await.unwrap();
        assert_eq!(content, Some("hello from_config".to_string()));
    }

    #[tokio::test]
    async fn from_config_uses_fs_when_generated_db_is_false() {
        let db = setup_db().await;
        let config = crate::config::Config::default(); // generated_db = false

        let store = GeneratedConfigStore::from_config(&config, &db);

        assert!(
            !store.is_db(),
            "should use FileSystem variant when generated_db=false"
        );
    }
}

#[cfg(test)]
mod cipher_tests {
    use super::*;
    use sea_orm::Database;

    /// Config-scope envelope fake: `e1.cfg.<value>`.
    pub(crate) struct CfgCipher;

    #[async_trait::async_trait]
    impl rustpbx_crypto::FieldCipher for CfgCipher {
        fn is_encoded(&self, value: &str) -> bool {
            value.starts_with("e1.cfg.")
        }

        async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values
                .iter()
                .map(|v| {
                    if v.is_empty() {
                        String::new()
                    } else {
                        format!("e1.cfg.{v}")
                    }
                })
                .collect())
        }

        async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values
                .iter()
                .map(|v| {
                    v.strip_prefix("e1.cfg.")
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect())
        }
    }

    const TRUNK_DOC: &str = r#"
name = "trunk-a"
host = "sip.example.com"
auth_password = "hunter2"
"#;

    /// Crypto-outage fake: encode fails, decode passthrough.
    pub(crate) struct DeadCipher;

    #[async_trait::async_trait]
    impl rustpbx_crypto::FieldCipher for DeadCipher {
        fn is_encoded(&self, value: &str) -> bool {
            value.starts_with("e1.cfg.")
        }

        async fn encode_many(&self, _values: &[&str]) -> anyhow::Result<Vec<String>> {
            anyhow::bail!("cipher service unavailable")
        }

        async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values.iter().map(|v| v.to_string()).collect())
        }
    }

    #[tokio::test]
    async fn write_enciphers_sensitive_keys_and_read_deciphers() {
        let store = GeneratedConfigStore::db(Database::connect("sqlite::memory:").await.unwrap());
        let cipher: Arc<dyn rustpbx_crypto::FieldCipher> = Arc::new(CfgCipher);

        let stored = store.encipher_content(&cipher, &[], TRUNK_DOC).await.unwrap();
        // Sensitive keys map to envelopes; structure stays plaintext.
        assert!(stored.contains("auth_password = \"e1.cfg.hunter2\""));
        assert!(stored.contains("host = \"sip.example.com\""));

        let roundtripped = store.decipher_content(&cipher, &[], stored.clone()).await.unwrap();
        assert!(roundtripped.contains("auth_password = \"hunter2\""));

        // Idempotent: re-decrypting the stored doc succeeds, and the
        // deciphered doc is semantically the original (key order may differ
        // after re-serialization).
        let again = store.decipher_content(&cipher, &[], roundtripped).await.unwrap();
        let parsed: toml::Value = toml::from_str(&again).unwrap();
        let original: toml::Value = toml::from_str(TRUNK_DOC).unwrap();
        assert_eq!(parsed, original);
    }

    #[tokio::test]
    async fn decipher_passes_legacy_plaintext_docs_through() {
        let store = GeneratedConfigStore::db(Database::connect("sqlite::memory:").await.unwrap());
        let cipher: Arc<dyn rustpbx_crypto::FieldCipher> = Arc::new(CfgCipher);
        let out = store.decipher_content(&cipher, &[], TRUNK_DOC.to_string())
            .await
            .unwrap();
        assert_eq!(out, TRUNK_DOC);
    }

    #[tokio::test]
    async fn encipher_failure_fails_the_write_closed() {
        let store = GeneratedConfigStore::db(Database::connect("sqlite::memory:").await.unwrap());
        let cipher: Arc<dyn rustpbx_crypto::FieldCipher> = Arc::new(DeadCipher);
        // Security-first policy for config docs: an outage must fail the
        // save instead of silently storing plaintext secrets.
        let result = store.encipher_content(&cipher, &[], TRUNK_DOC).await;
        assert!(result.is_err(), "doc write must fail closed on crypto outage");
    }

    #[tokio::test]
    async fn json_docs_roundtrip_through_the_same_walk() {
        let store = GeneratedConfigStore::db(Database::connect("sqlite::memory:").await.unwrap());
        let cipher: Arc<dyn rustpbx_crypto::FieldCipher> = Arc::new(CfgCipher);
        let doc = r#"{"name":"rel","storage":{"access_key":"AKIA","bucket":"cdrs"}}"#;
        let stored = store.encipher_content(&cipher, &[], doc).await.unwrap();
        assert!(stored.contains("e1.cfg.AKIA"));
        assert!(stored.contains("\"bucket\":\"cdrs\""));
        let roundtripped = store.decipher_content(&cipher, &[], stored).await.unwrap();
        assert!(roundtripped.contains("AKIA"));
    }
    #[derive(serde::Deserialize)]
    struct Addon {
        token: Option<String>,
        menu_key: String,
    }

    /// Addon TOML documents (`cc.toml`, `observability.toml`) share the main
    /// config's decryption: credentials are decrypted through the config
    /// cipher, DTMF keys stay readable, a missing file is `None`.
    #[tokio::test]
    async fn read_addon_toml_decrypts_credentials_and_leaves_dtmf_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("addon.toml");
        std::fs::write(&path, "token = \"e1.cfg.tok\"\nmenu_key = \"1\"\n").unwrap();
        let cipher: Arc<dyn rustpbx_crypto::FieldCipher> = Arc::new(CfgCipher);

        // Without a cipher the document is parsed as stored.
        let stored = read_addon_toml::<Addon>(&path, None, &[])
            .await
            .unwrap()
            .expect("file exists");
        assert_eq!(stored.token.as_deref(), Some("e1.cfg.tok"));

        let decrypted = read_addon_toml::<Addon>(&path, Some(cipher.as_ref()), &[])
            .await
            .unwrap()
            .expect("file exists");
        assert_eq!(decrypted.token.as_deref(), Some("tok"));
        assert_eq!(decrypted.menu_key, "1");

        let missing = dir.path().join("missing.toml");
        assert!(read_addon_toml::<Addon>(&missing, Some(cipher.as_ref()), &[])
            .await
            .unwrap()
            .is_none());

        std::fs::write(&path, "not = [valid").unwrap();
        assert!(read_addon_toml::<Addon>(&path, Some(cipher.as_ref()), &[])
            .await
            .is_err());
    }

}
