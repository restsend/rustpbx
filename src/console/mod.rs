use crate::app::AppStateInner;
use crate::callrecord::{derive_daily_url, today_string};
use crate::config::{CallRecordConfig, ConsoleAclConfig, ConsoleConfig};
use crate::console::i18n::{I18n, LocaleConfig, detect_locale};
use crate::console::middleware::RenderTemplate;
use crate::models::rbac::{role_permission, user_role};
use crate::proxy::server::SipServerRef;
use anyhow::{Context, Result};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use dashmap::DashMap;
use lru::LruCache;
use minijinja::Environment;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Instant;
use tracing::warn;

fn request_host(headers: &HeaderMap) -> Option<String> {
    ["x-forwarded-host", "host"]
        .iter()
        .filter_map(|name| headers.get(*name))
        .filter_map(|value| value.to_str().ok())
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .map(|value| value.to_string())
}

pub mod auth;
pub mod catalog;
pub mod config_helpers;
pub mod handlers;
pub mod i18n;
pub mod middleware;
pub use handlers::router;

/// Permission cache: `user_id -> (cached_at, permission set)`.
///
/// Implemented as an `LruCache` so inactive users are evicted automatically
/// instead of accumulating for the lifetime of the process. The TTL check
/// happens on read in [`ConsoleState::user_permissions`]; the LRU cap only
/// bounds memory and does not change the effective TTL.
pub type PermCache = LruCache<i64, (Instant, HashSet<String>)>;

/// Maximum number of cached permission entries. Each entry is small (a few
/// permissions strings), so 1024 covers realistic admin-console usage while
/// keeping memory bounded if many distinct users log in briefly.
pub const PERM_CACHE_CAP: usize = 1024;

#[derive(Debug, Default)]
struct MfaAttemptRecord {
    failures: u32,
    locked_until: Option<Instant>,
}

/// One brute-force bucket for console login attempts (per IP or per identifier).
#[derive(Debug, Default)]
pub struct LoginAttemptRecord {
    failures: u32,
    locked_until: Option<Instant>,
}

pub const MFA_MAX_ATTEMPTS: u32 = 5;
pub const MFA_LOCKOUT_SECS: u64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReloadTarget {
    Routes,
    Trunks,
    Queues,
    App,
    Acl,
    /// `[recording]` / `[proxy.recording]` policy (hot-applicable; pending
    /// means the last save failed to hot-apply).
    Recording,
    /// Platform & proxy settings (RTP/SIP contact, `trust_forward_headers`,
    /// `log_level`, `[ami]`, …; hot-applicable; pending means the last save
    /// failed to hot-apply).
    Platform,
}

#[derive(Clone)]
pub struct ConsoleState {
    db: DatabaseConnection,
    config: ConsoleConfig,
    /// Hot-reloadable `[console.acl]` snapshot (`reload_acl_config`). The
    /// rest of `[console]` is fixed for the process lifetime; only the ACL
    /// follows the repo's reload contract, mirroring the proxy
    /// `DataContext::acl_rules` pattern (swap under lock, readers snapshot).
    acl_config: Arc<RwLock<ConsoleAclConfig>>,
    session_key: Vec<u8>,
    http_client: reqwest::Client,
    sip_server: Arc<RwLock<Option<SipServerRef>>>,
    app_state: Arc<RwLock<Option<Weak<AppStateInner>>>>,
    i18n: Arc<I18n>,
    perm_cache: Arc<Mutex<PermCache>>,
    pub pending_reload: Arc<RwLock<BTreeSet<ReloadTarget>>>,
    /// Addon-specific state storage using http::Extensions for type-safe access
    addon_extensions: Arc<std::sync::RwLock<http::Extensions>>,
    /// Call record config (for rotation-aware CDR queries).
    callrecord_cfg: Option<CallRecordConfig>,
    /// Connection cache for daily rotated SQLite files.
    cdr_conn_cache: Arc<DashMap<String, DatabaseConnection>>,
    mfa_attempts: Arc<Mutex<HashMap<i64, MfaAttemptRecord>>>,
    /// Brute-force buckets for console logins, keyed `ip:<addr>` / `id:<identifier>`.
    login_attempts: Arc<Mutex<HashMap<String, LoginAttemptRecord>>>,
    /// Permission sets for scoped static API tokens, keyed by the synthetic
    /// (negative) user id embedded in the per-request principal. Populated by
    /// the API auth middleware and consulted before the role tables.
    api_token_permissions: Arc<Mutex<HashMap<i64, HashSet<String>>>>,
    #[cfg(test)]
    test_branding_provider: Arc<RwLock<Option<Arc<dyn crate::branding::BrandingProvider>>>>,
    /// Per-operator sliding window for the call-record reveal-phone
    /// endpoint. Bounded LRU on purpose (no unbounded global map); per-app
    /// instance, never a process global.
    reveal_rate_limiter: Arc<Mutex<lru::LruCache<String, VecDeque<std::time::Instant>>>>,
}

/// Trait for addon state types that can be stored in ConsoleState.
pub trait AddonState: std::any::Any + Send + Sync + Clone + 'static {}

impl<T: std::any::Any + Send + Sync + Clone + 'static> AddonState for T {}

/// `?next=<target>`, encoded so a target with its own query (`?a=1&b=2`)
/// stays one parameter.
fn next_query(next: &str) -> String {
    format!("?next={}", urlencoding::encode(next))
}

impl ConsoleState {
    pub async fn initialize(
        db: DatabaseConnection,
        config: ConsoleConfig,
        callrecord_cfg: Option<CallRecordConfig>,
    ) -> Result<Arc<Self>> {
        let key_material: [u8; 32] = Sha256::digest(config.session_secret.as_bytes()).into();
        let session_key = key_material.to_vec();
        let mut config = config;
        config.base_path = normalize_base_path(&config.base_path);
        config.api_prefix = normalize_api_prefix(&config.api_prefix);

        let locale_config = LocaleConfig::from(&config);
        let i18n = Arc::new(I18n::new(locale_config));
        let acl_config = Arc::new(RwLock::new(config.acl.clone()));

        Ok(Arc::new(Self {
            db,
            acl_config,
            config,
            session_key,
            http_client: crate::http_util::build_keepalive_client(None, None)?,
            sip_server: Arc::new(RwLock::new(None)),
            app_state: Arc::new(RwLock::new(None)),
            i18n,
            perm_cache: Arc::new(Mutex::new(LruCache::new(
                NonZeroUsize::new(PERM_CACHE_CAP).expect("non-zero cap"),
            ))),
            pending_reload: Arc::new(RwLock::new(BTreeSet::new())),
            addon_extensions: Arc::new(std::sync::RwLock::new(http::Extensions::new())),
            callrecord_cfg,
            cdr_conn_cache: Arc::new(DashMap::new()),
            mfa_attempts: Arc::new(Mutex::new(HashMap::new())),
            login_attempts: Arc::new(Mutex::new(HashMap::new())),
            api_token_permissions: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            test_branding_provider: Arc::new(RwLock::new(None)),
            reveal_rate_limiter: Arc::new(Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(4096).expect("non-zero cap"),
            ))),
        }))
    }

    /// Return a connection for querying CDRs.
    /// - When rotation is disabled: returns the main database connection.
    /// - When rotation is enabled (SQLite daily): opens/returns a connection
    ///   to the daily file for the given date (defaults to today).
    pub async fn cdr_db(&self, date: Option<&str>) -> DatabaseConnection {
        let Some(cfg) = &self.callrecord_cfg else {
            return self.db.clone();
        };
        let crate::config::CallRecordStorageConfig::Database {
            database_url: _,
            table_name,
            skip_create_table: _,
            rotate,
        } = &cfg.storage
        else {
            return self.db.clone();
        };
        if *rotate != crate::config::RotationMode::Daily {
            return self.db.clone();
        }
        // Daily rotation: derive the file path and return (or cache) the
        // connection.
        let date_str = date.unwrap_or_else(|| Box::leak(today_string().into_boxed_str()));
        let key = format!("{}{}", table_name, date_str);

        // Check cache
        if let Some(conn) = self.cdr_conn_cache.get(&key) {
            return conn.clone();
        }

        // Build the daily URL and connect
        // We reconstruct the database_url from config.
        let daily_url = {
            let base = match &cfg.storage {
                crate::config::CallRecordStorageConfig::Database { database_url, .. } => {
                    database_url
                        .as_deref()
                        .unwrap_or("sqlite:./call_records.db")
                }
                _ => "sqlite:./call_records.db",
            };
            derive_daily_url(base, date_str)
        };

        match crate::models::connect_db(&daily_url, None).await {
            Ok(conn) => {
                self.cdr_conn_cache.insert(key.clone(), conn.clone());
                conn
            }
            Err(e) => {
                warn!("Failed to open daily CDR file {}: {}", daily_url, e);
                self.db.clone()
            }
        }
    }

    // ------------------------------------------------------------------
    // Rendering
    // ------------------------------------------------------------------

    /// Render a template using the default locale.
    ///
    /// Existing call-sites that don't need i18n can keep using this signature
    /// unchanged.  For locale-aware rendering use `render_with_headers` or
    /// `render_with_locale`.
    pub fn render(&self, template: &str, ctx: serde_json::Value) -> Response {
        let locale = self.i18n.default_locale().to_string();
        self.render_with_locale(template, ctx, &locale)
    }

    /// Detect the request locale from cookie / Accept-Language and render.
    pub fn render_with_headers(
        &self,
        template: &str,
        ctx: serde_json::Value,
        headers: &HeaderMap,
    ) -> Response {
        let locale = detect_locale(
            headers,
            self.i18n.available_locales(),
            self.i18n.default_locale(),
        );
        let ctx = self.inject_request_host(ctx, headers);
        self.render_with_locale(template, ctx, &locale)
    }

    fn inject_request_host(
        &self,
        mut ctx: serde_json::Value,
        headers: &HeaderMap,
    ) -> serde_json::Value {
        if ctx.is_object()
            && let Some(map) = ctx.as_object_mut()
            && !map.contains_key("request_host")
            && let Some(host) = request_host(headers)
        {
            map.insert("request_host".to_string(), serde_json::Value::String(host));
        }
        ctx
    }

    /// Render a template with a specific locale.
    pub fn render_with_locale(
        &self,
        template: &str,
        ctx: serde_json::Value,
        locale: &str,
    ) -> Response {
        let mut ctx = ctx;
        if ctx.is_object()
            && let Some(map) = ctx.as_object_mut()
        {
            map.entry("base_path")
                .or_insert_with(|| serde_json::Value::String(self.base_path().to_string()));
            map.entry("api_prefix")
                .or_insert_with(|| serde_json::Value::String(self.api_prefix().to_string()));
            map.entry("ws_handler")
                .or_insert_with(|| serde_json::Value::String(self.ws_handler()));
            map.entry("ice_servers_path")
                .or_insert_with(|| serde_json::Value::String(self.ice_servers_path()));
            // Inject addon sidebar items
            if let Some(app_state) = self.app_state() {
                let addon_items = app_state
                    .addon_registry
                    .get_sidebar_items(app_state.clone());
                map.entry("addon_sidebar_items").or_insert_with(|| {
                    serde_json::to_value(addon_items).unwrap_or(serde_json::Value::Null)
                });
            }
            map.entry("logout_url")
                .or_insert_with(|| serde_json::Value::String(self.url_for("/logout")));
            map.entry("forgot_url")
                .or_insert_with(|| serde_json::Value::String(self.forgot_url()));
            map.entry("login_url")
                .or_insert_with(|| serde_json::Value::String(self.url_for("/login")));
            map.entry("register_url")
                .or_insert_with(|| serde_json::Value::String(self.register_url(None)));
            map.entry("username").or_insert(serde_json::Value::Null);
            map.entry("email").or_insert(serde_json::Value::Null);
            map.entry("site_version").or_insert_with(|| {
                serde_json::Value::String(env!("CARGO_PKG_VERSION").to_string())
            });
            map.entry("edition").or_insert_with(|| {
                let edition = match self.app_state() {
                    Some(app_state) if app_state.addon_registry.has_commercial() => {
                        "commercial"
                    }
                    _ => "community",
                };
                serde_json::Value::String(edition.to_string())
            });
            let brand = {
                let request_host = map
                    .get("request_host")
                    .and_then(|value| value.as_str())
                    .map(|value| value.to_string());
                #[cfg(test)]
                let test_provider = self
                    .test_branding_provider
                    .read()
                    .ok()
                    .and_then(|guard| guard.clone());
                #[cfg(not(test))]
                let test_provider: Option<Arc<dyn crate::branding::BrandingProvider>> = None;
                let provider = test_provider.or_else(|| {
                    self.app_state()
                        .and_then(|app_state| app_state.addon_registry.branding_provider())
                });
                crate::branding::resolve_for_host(provider.as_ref(), request_host.as_deref())
            };
            map.entry("site_name").or_insert_with(|| {
                serde_json::Value::String(brand.site_name.clone())
            });
            map.entry("page_title")
                .or_insert_with(|| serde_json::Value::String("RustPBX admin".to_string()));
            map.entry("site_description").or_insert_with(|| {
                serde_json::Value::String("RustPBX - A Rust-based PBX system".to_string())
            });
            map.entry("site_url")
                .or_insert_with(|| serde_json::Value::String("https://rustpbx.com".to_string()));
            map.entry("site_footer").or_insert_with(|| {
                if brand.footer_text.is_empty() {
                    serde_json::Value::String("© 2025 RustPBX. All rights reserved.".to_string())
                } else {
                    serde_json::Value::String(brand.footer_text.clone())
                }
            });
            let static_path = self.config().static_path();
            map.entry("static_path")
                .or_insert_with(|| serde_json::Value::String(static_path.clone()));
            // Brand images resolve against the static path. Unset ones stay
            // empty so the templates keep their default look.
            let brand_asset = |url: &str| -> serde_json::Value {
                match url.strip_prefix("/static") {
                    Some(rest) => format!("{}{}", static_path, rest).into(),
                    None => url.into(),
                }
            };
            let logo_mini = if brand.logo_mini_url.is_empty() {
                &brand.logo_url
            } else {
                &brand.logo_mini_url
            };
            map.entry("site_logo")
                .or_insert_with(|| brand_asset(&brand.logo_url));
            map.entry("site_logo_mini")
                .or_insert_with(|| brand_asset(logo_mini));
            map.entry("favicon_url")
                .or_insert_with(|| brand_asset(&brand.favicon_url));
            map.entry("brand_login_background")
                .or_insert_with(|| brand_asset(&brand.login_background_url));
            map.entry("login_title")
                .or_insert_with(|| brand.login_title.clone().into());
            // Only a changed, plain color value recolors the theme palette.
            map.entry("brand_primary_color").or_insert_with(|| {
                let color = brand.primary_color.trim();
                let plain = color.len() <= 64
                    && color.chars().all(|c| {
                        c.is_ascii_alphanumeric() || "#(),.% -".contains(c)
                    });
                if plain && !color.eq_ignore_ascii_case(crate::branding::DEFAULT_PRIMARY_COLOR) {
                    color.into()
                } else {
                    "".into()
                }
            });
            // Raw CSS goes inside a <style> element; it must not close it.
            map.entry("brand_custom_css")
                .or_insert_with(|| brand.custom_css.replace("</", "<\\/").into());
            map.entry("demo_mode")
                .or_insert_with(|| serde_json::Value::Bool(self.config().demo_mode));
            if let Some(ref alpine_js) = self.config.alpine_js {
                map.entry("alpine_js")
                    .or_insert_with(|| serde_json::Value::String(alpine_js.clone()));
            }
            if let Some(ref tailwind_js) = self.config.tailwind_js {
                map.entry("tailwind_js")
                    .or_insert_with(|| serde_json::Value::String(tailwind_js.clone()));
            }
            if let Some(ref chart_js) = self.config.chart_js {
                map.entry("chart_js")
                    .or_insert_with(|| serde_json::Value::String(chart_js.clone()));
            }
            if let Some(ref jssip_js) = self.config.jssip_js {
                map.entry("jssip_js")
                    .or_insert_with(|| serde_json::Value::String(jssip_js.clone()));
            }

            // ── i18n context injection ──────────────────────────────
            map.entry("locale")
                .or_insert_with(|| serde_json::Value::String(locale.to_string()));
            map.entry("t")
                .or_insert_with(|| self.i18n.get_translations_json(locale));
            map.entry("locale_version")
                .or_insert_with(|| self.i18n.version(locale).into());
            map.entry("available_locales")
                .or_insert_with(|| self.i18n.available_locales_json());
        }

        let mut tmpl_env = Environment::new();

        tmpl_env.add_filter(
            "format",
            |format_str: &str, value: minijinja::Value| -> Result<String, minijinja::Error> {
                if let Ok(num) = f64::try_from(value.clone()) {
                    if num == 0.0 {
                        return Ok("0".to_string());
                    }
                    match format_str {
                        "%.1f" => Ok(format!("{:.1}", num)),
                        "%.2f" => Ok(format!("{:.2}", num)),
                        "%.3f" => Ok(format!("{:.3}", num)),
                        "%.4f" => Ok(format!("{:.4}", num)),
                        "%.5f" => Ok(format!("{:.5}", num)),
                        _ => Ok(format!("{}", num)),
                    }
                } else {
                    Ok(value.to_string())
                }
            },
        );

        tmpl_env.add_filter(
            "json",
            |value: minijinja::Value| -> Result<String, minijinja::Error> {
                serde_json::to_string(&value).map_err(|e| {
                    minijinja::Error::new(
                        minijinja::ErrorKind::InvalidOperation,
                        format!("failed to serialize to json: {}", e),
                    )
                })
            },
        );

        // ── t filter: {{ "nav.dashboard" | t }} ──────────────────────────
        let i18n_t = self.i18n.clone();
        let locale_t = locale.to_string();
        tmpl_env.add_filter("t", move |key: &str| -> String { i18n_t.t(&locale_t, key) });

        // ── tvars filter: {{ "messages.saved" | tvars({"name": ext.name}) }} ─
        let i18n_tv = self.i18n.clone();
        let locale_tv = locale.to_string();
        tmpl_env.add_filter(
            "tvars",
            move |key: &str, vars: minijinja::Value| -> Result<String, minijinja::Error> {
                let vars_map: std::collections::HashMap<String, String> =
                    if let Ok(serde_json::Value::Object(m)) =
                        serde_json::from_str::<serde_json::Value>(
                            &serde_json::to_string(&vars).unwrap_or_default(),
                        )
                    {
                        m.into_iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                            .collect()
                    } else {
                        Default::default()
                    };
                Ok(i18n_tv.t_with_vars(&locale_tv, key, &vars_map))
            },
        );

        let base_path_for_fn = self.base_path().to_string();
        tmpl_env.add_function(
            "url_for",
            move |suffix: &str| -> Result<String, minijinja::Error> {
                let trimmed = suffix.trim();
                if trimmed.is_empty() || trimmed == "/" {
                    return Ok(format!("{}/", base_path_for_fn));
                }
                if trimmed.starts_with('/') {
                    if base_path_for_fn == "/" {
                        Ok(trimmed.to_string())
                    } else {
                        Ok(format!("{}{}", base_path_for_fn, trimmed))
                    }
                } else if base_path_for_fn == "/" {
                    Ok(format!("/{}", trimmed))
                } else {
                    Ok(format!("{}/{}", base_path_for_fn, trimmed))
                }
            },
        );

        // Run directory first (packaged images, overrides), then this crate's
        // own templates so edition binaries work from any working directory.
        let mut paths = vec![
            "templates".to_string(),
            concat!(env!("CARGO_MANIFEST_DIR"), "/templates").to_string(),
        ];
        if let Some(app_state) = self.app_state() {
            paths.extend(
                app_state
                    .addon_registry
                    .get_template_dirs(app_state.config()),
            );
        }

        tmpl_env.set_loader(move |name| {
            for base in &paths {
                let path = std::path::Path::new(base).join(name);
                if path.exists() {
                    return std::fs::read_to_string(path).map(Some).map_err(|_| {
                        minijinja::Error::new(
                            minijinja::ErrorKind::TemplateNotFound,
                            "failed to load template",
                        )
                    });
                }
            }
            Ok(None)
        });

        RenderTemplate {
            tmpl_env: &tmpl_env,
            template_name: template,
            context: &ctx,
        }
        .into_response()
    }

    pub async fn user_permissions(&self, user: &crate::models::user::Model) -> HashSet<String> {
        if user.is_superuser {
            let mut s = HashSet::new();
            s.insert("*".to_string());
            return s;
        }

        // Scoped static API tokens carry their permission set in-memory (keyed
        // by the synthetic negative user id); no role rows exist for them.
        if user.id < 0
            && let Ok(map) = self.api_token_permissions.lock()
            && let Some(perms) = map.get(&user.id)
        {
            return perms.clone();
        }

        const TTL_SECS: u64 = 300;
        if let Ok(mut cache) = self.perm_cache.lock()
            && let Some((ts, perms)) = cache.get(&user.id)
            && ts.elapsed().as_secs() < TTL_SECS
        {
            return perms.clone();
        }

        let perms = self.load_permissions_from_db(user.id).await;

        if let Ok(mut cache) = self.perm_cache.lock() {
            cache.put(user.id, (Instant::now(), perms.clone()));
        }

        perms
    }

    async fn load_permissions_from_db(&self, user_id: i64) -> HashSet<String> {
        let role_ids = match user_role::Entity::find()
            .filter(user_role::Column::UserId.eq(user_id))
            .all(&self.db)
            .await
        {
            Ok(rows) => rows.into_iter().map(|r| r.role_id).collect::<Vec<_>>(),
            Err(_) => return HashSet::new(),
        };

        if role_ids.is_empty() {
            return HashSet::new();
        }

        match role_permission::Entity::find()
            .filter(role_permission::Column::RoleId.is_in(role_ids))
            .all(&self.db)
            .await
        {
            Ok(rows) => rows
                .into_iter()
                .map(|p| format!("{}:{}", p.resource, p.action))
                .collect(),
            Err(_) => HashSet::new(),
        }
    }

    /// Register (or refresh) the permission set derived from a scoped static
    /// API token. Synthetic principals use negative ids so they never collide
    /// with real user ids; scoped tokens are never superusers.
    pub fn register_api_token_permissions(&self, synthetic_id: i64, perms: HashSet<String>) {
        if let Ok(mut map) = self.api_token_permissions.lock() {
            map.insert(synthetic_id, perms);
        }
    }

    /// Map configured API-token scopes to RBAC permission strings.
    ///
    /// Supported scope forms:
    /// - `*` — full access (equivalent to an unscoped token)
    /// - `resource:action` / `resource:*` — used verbatim as RBAC permissions
    /// - known aliases (see below) — expanded to the matching permission set
    /// - anything else — treated as a resource name granted `resource:*`
    pub fn scopes_to_permissions(scopes: &[String]) -> HashSet<String> {
        let mut perms = HashSet::new();
        for scope in scopes {
            let scope = scope.trim();
            match scope {
                "*" => {
                    perms.insert("*".to_string());
                    continue;
                }
                "" => continue,
                "call.control" | "call" | "session" => {
                    perms.insert("callcontrol:read".to_string());
                    perms.insert("callcontrol:command".to_string());
                    perms.insert("presence:read".to_string());
                }
                "recording" | "record" => {
                    perms.insert("cdr:read".to_string());
                    perms.insert("recording:read".to_string());
                }
                "media" => {
                    perms.insert("sipflow:read".to_string());
                    perms.insert("recording:read".to_string());
                }
                "system" => {
                    perms.insert("system:read".to_string());
                }
                "system.admin" => {
                    perms.insert("system:read".to_string());
                    perms.insert("system:write".to_string());
                }
                "users" => {
                    perms.insert("users:manage".to_string());
                }
                "extensions" => {
                    perms.insert("extensions:read".to_string());
                    perms.insert("extensions:write".to_string());
                    perms.insert("extensions:delete".to_string());
                }
                "trunks" => {
                    perms.insert("trunks:read".to_string());
                    perms.insert("trunks:write".to_string());
                }
                "routes" => {
                    perms.insert("routes:read".to_string());
                    perms.insert("routes:write".to_string());
                }
                "departments" => {
                    perms.insert("departments:read".to_string());
                    perms.insert("departments:write".to_string());
                }
                // CC addon: the "cc" scope grants the contact-center console
                // family (the cc_* resources the cc console handlers check).
                // A bare "cc:*" wildcard does NOT match has_permission's
                // exact/resource-wildcard lookups for cc_skill_group:write
                // etc. (the regression harness's api token carries "cc").
                "cc" => {
                    for resource in [
                        "cc_agent",
                        "cc_skill",
                        "cc_skill_group",
                        "cc_supervisor",
                        "cc_queue",
                        "cc_reports",
                        "cc_transfer",
                        "cc_conference",
                    ] {
                        perms.insert(format!("{}:read", resource));
                        perms.insert(format!("{}:write", resource));
                    }
                    perms.insert("cc_supervisor:monitor".to_string());
                    perms.insert("cc_supervisor:takeover".to_string());
                    perms.insert("cc_queue:realtime".to_string());
                    perms.insert("cc_transfer:settings".to_string());
                }
                _ => {
                    if let Some((resource, action)) = scope.split_once(':') {
                        let _ = resource;
                        let _ = action;
                        perms.insert(scope.to_string());
                    } else {
                        perms.insert(format!("{}:*", scope));
                    }
                }
            }
        }
        perms
    }

    pub async fn has_permission(
        &self,
        user: &crate::models::user::Model,
        resource: &str,
        action: &str,
    ) -> bool {
        if user.is_superuser {
            return true;
        }
        let perms = self.user_permissions(user).await;
        let exact = format!("{}:{}", resource, action);
        let resource_wildcard = format!("{}:*", resource);
        perms.contains("*") || perms.contains(&exact) || perms.contains(&resource_wildcard)
    }

    pub async fn require_permission(
        &self,
        user: &crate::models::user::Model,
        resource: &str,
        action: &str,
    ) -> Result<(), Response> {
        if self.has_permission(user, resource, action).await {
            Ok(())
        } else {
            Err(crate::console::config_helpers::permission_denied())
        }
    }

    pub async fn build_current_user_ctx(
        &self,
        user: &crate::models::user::Model,
    ) -> serde_json::Value {
        let perms = self.user_permissions(user).await;
        let perm_list: Vec<String> = if user.is_superuser {
            vec!["*".to_string()]
        } else {
            perms.iter().cloned().collect()
        };
        serde_json::json!({
            "id": user.id,
            "username": user.username,
            "email": user.email,
            "is_superuser": user.is_superuser,
            "is_staff": user.is_staff,
            "is_active": user.is_active,
            "permissions": perm_list,
            "can_manage_users": user.is_superuser || perms.contains("users:manage"),
            "can_write_system": user.is_superuser || perms.contains("system:write"),
        })
    }

    // ------------------------------------------------------------------
    // Accessors
    // ------------------------------------------------------------------

    pub fn i18n(&self) -> &Arc<I18n> {
        &self.i18n
    }

    pub fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    pub fn mark_pending_reload(&self, target: ReloadTarget) {
        self.pending_reload.write().unwrap().insert(target);
    }

    pub fn clear_pending_reload(&self, target: ReloadTarget) {
        self.pending_reload.write().unwrap().remove(&target);
    }

    pub fn clear_all_pending_reload(&self) {
        self.pending_reload.write().unwrap().clear();
    }

    pub fn pending_reload_targets(&self) -> BTreeSet<ReloadTarget> {
        self.pending_reload.read().unwrap().clone()
    }

    /// Snapshot of the active `[console.acl]`. Readers clone per request;
    /// the reload path swaps it under the lock.
    pub fn acl_config_snapshot(&self) -> ConsoleAclConfig {
        self.acl_config.read().unwrap().clone()
    }

    /// Swap the active `[console.acl]`. Startup seeds it from `config`;
    /// afterwards only `reload_acl_config` writes.
    pub fn set_acl_config(&self, acl: ConsoleAclConfig) {
        *self.acl_config.write().unwrap() = acl;
    }

    /// Re-read the configuration file and apply its `[console.acl]` section.
    ///
    /// The file is fully re-parsed before the swap: a malformed config
    /// aborts the reload and leaves the running ACL untouched (fail-closed,
    /// same contract as the proxy config reloads).
    pub async fn reload_acl_config(&self, config_path: &str) -> Result<ConsoleAclConfig> {
        let config = crate::config::Config::load_async(config_path)
            .await
            .context("failed to load configuration for console ACL reload")?;
        // No `[console]` section at all: startup would have produced the
        // default (loopback-only bootstrap), so the reload mirrors that.
        let acl = config
            .console
            .map(|console| console.acl)
            .unwrap_or_default();
        self.set_acl_config(acl.clone());
        Ok(acl)
    }

    pub fn set_sip_server(&self, server: Option<SipServerRef>) {
        if let Ok(mut slot) = self.sip_server.write() {
            *slot = server;
        }
    }

    pub fn sip_server(&self) -> Option<SipServerRef> {
        self.sip_server.read().ok().and_then(|guard| guard.clone())
    }

    pub fn set_app_state(&self, app_state: Option<Weak<AppStateInner>>) {
        if let Ok(mut slot) = self.app_state.write() {
            *slot = app_state;
        }
    }

    #[cfg(test)]
    pub fn set_test_branding_provider(
        &self,
        provider: Option<Arc<dyn crate::branding::BrandingProvider>>,
    ) {
        if let Ok(mut slot) = self.test_branding_provider.write() {
            *slot = provider;
        }
    }

    pub fn app_state(&self) -> Option<Arc<AppStateInner>> {
        self.app_state
            .read()
            .ok()
            .and_then(|opt| opt.as_ref().and_then(|weak| weak.upgrade()))
    }

    pub fn config(&self) -> Arc<crate::config::Config> {
        self.app_state()
            .map(|s| s.config().clone())
            .unwrap_or_else(|| Arc::new(crate::config::Config::default()))
    }

    pub fn http_client(&self) -> &reqwest::Client {
        &self.http_client
    }

    pub fn get_injected_scripts(&self, path: &str) -> Option<Vec<String>> {
        self.app_state().map(|app_state| {
            app_state
                .addon_registry
                .get_injected_scripts(path, app_state.config())
        })
    }

    /// Register an addon state by type.
    /// The type itself serves as the key, providing compile-time safety.
    pub fn insert_addon_state<T: AddonState>(&self, state: T) {
        let mut ext = self.addon_extensions.write().unwrap();
        ext.insert(state);
    }

    /// Get an addon state by type.
    /// Returns None if the state of this type has not been registered.
    pub fn get_addon_state<T: AddonState>(&self) -> Option<T> {
        let ext = self.addon_extensions.read().unwrap();
        ext.get::<T>().cloned()
    }

    pub fn url_for(&self, suffix: &str) -> String {
        let trimmed = suffix.trim();
        if trimmed.is_empty() || trimmed == "/" {
            return format!("{}/", self.base_path());
        }
        if trimmed.starts_with('/') {
            if self.base_path() == "/" {
                trimmed.to_string()
            } else {
                format!("{}{}", self.base_path(), trimmed)
            }
        } else if self.base_path() == "/" {
            format!("/{}", trimmed)
        } else {
            format!("{}/{}", self.base_path(), trimmed)
        }
    }

    pub fn base_path(&self) -> &str {
        &self.config.base_path
    }

    pub fn api_prefix(&self) -> &str {
        &self.config.api_prefix
    }

    /// SIP WebSocket handler path (e.g. crate::config::DEFAULT_WS_PATH or "/rustpbx/ws").
    pub fn ws_handler(&self) -> String {
        if let Some(app) = self.app_state() {
            if let Some(v) = &app.config().proxy.ws_handler {
                return v.clone();
            }
        }
        if let Some(server) = self.sip_server() {
            if let Some(v) = &server.proxy_config.load().ws_handler {
                return v.clone();
            }
        }
        crate::config::DEFAULT_WS_PATH.to_string()
    }

    /// ICE servers endpoint path (e.g. crate::config::DEFAULT_ICE_SERVERS_PATH or "/rustpbx/iceservers").
    pub fn ice_servers_path(&self) -> String {
        if let Some(app) = self.app_state() {
            if let Some(v) = &app.config().proxy.ice_servers_path {
                return v.clone();
            }
        }
        if let Some(server) = self.sip_server() {
            if let Some(v) = &server.proxy_config.load().ice_servers_path {
                return v.clone();
            }
        }
        crate::config::DEFAULT_ICE_SERVERS_PATH.to_string()
    }

    /// Build API URL with the configured api_prefix
    pub fn api_url_for(&self, suffix: &str) -> String {
        let prefix = self.api_prefix();
        let trimmed = suffix.trim();
        if trimmed.is_empty() {
            return prefix.to_string();
        }
        if trimmed.starts_with('/') {
            format!("{}{}", prefix, trimmed)
        } else {
            format!("{}/{}", prefix, trimmed)
        }
    }

    pub fn registration_allowed_by_config(&self) -> bool {
        self.config.allow_registration
    }

    /// DEVELOPMENT ONLY escape hatch: render password-reset links on the page.
    pub fn expose_reset_link_dev(&self) -> bool {
        self.config.expose_reset_link_dev
    }

    pub fn require_mfa(&self) -> bool {
        self.config.require_mfa
    }

    pub fn login_url(&self, next: Option<String>) -> String {
        let mut url = self.url_for("/login");
        if let Some(next) = next {
            url.push_str(&next_query(&next));
        }
        url
    }

    pub fn register_url(&self, next: Option<String>) -> String {
        let mut url = self.url_for("/register");
        if let Some(next) = next {
            url.push_str(&next_query(&next));
        }
        url
    }

    pub fn forgot_url(&self) -> String {
        self.url_for("/forgot")
    }

    pub fn get_sip_server(&self) -> Option<SipServerRef> {
        self.sip_server.read().unwrap().clone()
    }
}

fn normalize_base_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return "/console".to_string();
    }
    let mut normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{}", trimmed)
    };
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    if normalized.is_empty() {
        "/console".to_string()
    } else {
        normalized
    }
}

fn normalize_api_prefix(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return "/api".to_string();
    }
    let mut normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{}", trimmed)
    };
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    if normalized.is_empty() {
        "/api".to_string()
    } else {
        normalized
    }
}

#[cfg(test)]
mod tests {
    use crate::console::handlers::test_helpers::setup_state;

    use super::*;
    use crate::config::ConsoleConfig;
    use crate::models::migration::Migrator;
    use crate::models::rbac::{self, user_role};
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use chrono::Utc;
    use sea_orm::{ActiveValue::Set, Database};
    use sea_orm_migration::MigratorTrait;
    use tower::ServiceExt;

    fn make_user(id: i64, is_superuser: bool) -> crate::models::user::Model {
        let now = Utc::now();
        crate::models::user::Model {
            id,
            email: format!("user{}@test.com", id),
            username: format!("user{}", id),
            password_hash: "x".into(),
            reset_token: None,
            reset_token_expires: None,
            last_login_at: None,
            last_login_ip: None,
            created_at: now,
            updated_at: now,
            is_active: true,
            is_staff: false,
            is_superuser,
            mfa_enabled: false,
            mfa_secret: None,
            session_epoch: 0,
            auth_source: "local".into(),
        }
    }

    #[tokio::test]
    async fn superuser_has_wildcard_permission() {
        let state = setup_state().await;
        let user = make_user(1, true);
        let perms = state.user_permissions(&user).await;
        assert!(perms.contains("*"));
        assert!(state.has_permission(&user, "extensions", "delete").await);
        assert!(state.has_permission(&user, "ami", "access").await);
    }

    #[tokio::test]
    async fn user_without_roles_has_no_permissions() {
        let state = setup_state().await;
        let user = make_user(99, false);
        let perms = state.user_permissions(&user).await;
        assert!(perms.is_empty());
        assert!(!state.has_permission(&user, "extensions", "read").await);
    }

    #[tokio::test]
    async fn user_with_viewer_role_has_read_permissions() {
        let state = setup_state().await;
        let db = state.db();

        let roles = rbac::Entity::find().all(db).await.expect("query roles");
        let viewer = roles.iter().find(|r| r.name == "viewer").expect("viewer");

        let user = make_user(200, false);
        user_role::Entity::insert(user_role::ActiveModel {
            user_id: Set(user.id),
            role_id: Set(viewer.id),
            created_at: Set(Utc::now()),
            ..Default::default()
        })
        .exec(db)
        .await
        .expect("assign viewer role");

        let perms = state.user_permissions(&user).await;
        assert!(perms.contains("extensions:read"));
        assert!(perms.contains("cdr:read"));
        assert!(!perms.contains("extensions:write"));
        assert!(!perms.contains("extensions:delete"));
    }

    #[tokio::test]
    async fn build_current_user_ctx_contains_expected_fields() {
        let state = setup_state().await;
        let user = make_user(1, true);
        let ctx = state.build_current_user_ctx(&user).await;
        assert_eq!(ctx["id"], 1);
        assert_eq!(ctx["is_superuser"], true);
        assert_eq!(ctx["can_manage_users"], true);
        assert_eq!(ctx["can_write_system"], true);
        let perms = ctx["permissions"].as_array().expect("permissions array");
        assert!(perms.iter().any(|p| p == "*"));
    }

    #[tokio::test]
    async fn permission_cache_is_populated() {
        let state = setup_state().await;
        let user = make_user(300, false);
        state.user_permissions(&user).await;
        let cache = state.perm_cache.lock().expect("lock cache");
        assert!(cache.contains(&300));
    }

    /// Regression: `PermCache` used to be an unbounded `HashMap` that kept
    /// inactive users forever. The LRU cap must evict least-recently-used
    /// entries so memory stays bounded regardless of how many distinct users
    /// briefly query their permissions.
    #[tokio::test]
    async fn permission_cache_evicts_lru_entries_beyond_cap() {
        let state = setup_state().await;
        // PERM_CACHE_CAP+1 distinct users must fit into a PERM_CACHE_CAP cache.
        for id in 0..(PERM_CACHE_CAP as i64 + 1) {
            let user = make_user(id, false);
            state.user_permissions(&user).await;
        }
        let cache = state.perm_cache.lock().expect("lock cache");
        assert_eq!(cache.len(), PERM_CACHE_CAP, "cache should be at capacity");
        // The very first user we inserted (id=0) must have been evicted.
        assert!(
            !cache.contains(&0),
            "least-recently-used user should have been evicted"
        );
        // The most recent user must still be present.
        assert!(cache.contains(&(PERM_CACHE_CAP as i64)));
    }

    #[tokio::test]
    async fn pending_reload_mark_and_clear() {
        let state = setup_state().await;

        assert!(state.pending_reload_targets().is_empty());
        state.mark_pending_reload(ReloadTarget::Routes);
        assert!(
            state
                .pending_reload_targets()
                .contains(&ReloadTarget::Routes)
        );
        state.clear_pending_reload(ReloadTarget::Routes);
        assert!(state.pending_reload_targets().is_empty());

        // Multiple targets can be pending independently
        state.mark_pending_reload(ReloadTarget::Trunks);
        state.mark_pending_reload(ReloadTarget::Queues);
        assert!(
            state
                .pending_reload_targets()
                .contains(&ReloadTarget::Trunks)
        );
        assert!(
            state
                .pending_reload_targets()
                .contains(&ReloadTarget::Queues)
        );
        assert!(
            !state
                .pending_reload_targets()
                .contains(&ReloadTarget::Routes)
        );
        state.clear_all_pending_reload();
        assert!(state.pending_reload_targets().is_empty());

        // The hot-applicable sections added with the unified reload pipeline
        // participate in the same banner contract.
        state.mark_pending_reload(ReloadTarget::Recording);
        state.mark_pending_reload(ReloadTarget::Platform);
        let json = crate::console::handlers::pending_reloads_json(&state);
        assert_eq!(json["pending"]["recording"], true);
        assert_eq!(json["pending"]["platform"], true);
        assert_eq!(json["pending"]["routes"], false);
        state.clear_pending_reload(ReloadTarget::Recording);
        state.clear_pending_reload(ReloadTarget::Platform);
        let json = crate::console::handlers::pending_reloads_json(&state);
        assert_eq!(json["pending"]["recording"], false);
        assert_eq!(json["pending"]["platform"], false);
    }

    #[tokio::test]
    async fn base_path_and_api_prefix_work_correctly() {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("connect sqlite memory");
        Migrator::up(&db, None).await.expect("run migrations");

        // Test with custom paths
        let mut config = ConsoleConfig::default();
        config.base_path = "/admin".to_string();
        config.api_prefix = "/v1/api".to_string();

        let state = ConsoleState::initialize(db, config, None)
            .await
            .expect("initialize console state");

        // Test base_path
        assert_eq!(state.base_path(), "/admin");
        assert_eq!(state.url_for("/login"), "/admin/login");
        assert_eq!(state.url_for("/extensions"), "/admin/extensions");
        assert_eq!(state.url_for(""), "/admin/");

        // Test api_prefix
        assert_eq!(state.api_prefix(), "/v1/api");
        assert_eq!(state.api_url_for("/notifications"), "/v1/api/notifications");
        assert_eq!(
            state.api_url_for("/pending-reloads"),
            "/v1/api/pending-reloads"
        );
        assert_eq!(state.api_url_for(""), "/v1/api");
    }

    #[test]
    fn request_host_prefers_forwarded_host_and_falls_back() {
        let mut headers = HeaderMap::new();
        assert!(request_host(&headers).is_none());
        headers.insert("host", "pbx.example.com".parse().unwrap());
        assert_eq!(request_host(&headers).as_deref(), Some("pbx.example.com"));
        headers.insert("x-forwarded-host", "proxy.example.com".parse().unwrap());
        assert_eq!(request_host(&headers).as_deref(), Some("proxy.example.com"));
        headers.insert("x-forwarded-host", "   ".parse().unwrap());
        assert_eq!(request_host(&headers).as_deref(), Some("pbx.example.com"));
    }

    #[tokio::test]
    async fn inject_request_host_adds_and_preserves() {
        let state = setup_state().await;
        let mut headers = HeaderMap::new();
        headers.insert("host", "pbx.example.com:8443".parse().unwrap());

        let ctx = state.inject_request_host(serde_json::json!({}), &headers);
        assert_eq!(ctx["request_host"], "pbx.example.com:8443");

        let reserved = state.inject_request_host(
            serde_json::json!({"request_host": "explicit.example.com"}),
            &headers,
        );
        assert_eq!(reserved["request_host"], "explicit.example.com");

        let non_object = state.inject_request_host(serde_json::json!("plain"), &headers);
        assert_eq!(non_object, serde_json::json!("plain"));
    }

    async fn login_cookie(app: &axum::Router, base_path: &str) -> String {
        let request = Request::builder()
            .method("POST")
            .uri(format!("{base_path}/login"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("identifier=admin&password=password123"))
            .expect("build login request");
        let response = app.clone().oneshot(request).await.expect("login request");
        assert!(
            response.status().is_redirection(),
            "expected login redirect, got {}",
            response.status()
        );
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .map(|part| part.trim())
            .find(|part| part.starts_with("rustpbx_session="))
            .map(|part| part.to_string())
            .expect("session cookie set on login")
    }

    async fn response_body(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read response body");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[tokio::test]
    async fn login_then_render_dashboard_over_http() {
        let state = setup_state().await;
        state
            .create_user("admin@example.com", "admin", "password123")
            .await
            .expect("seed admin user");
        let app = router(state.clone());
        let cookie = login_cookie(&app, state.base_path()).await;

        let request = Request::builder()
            .uri(format!("{}/", state.base_path()))
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .expect("build dashboard request");
        let response = app.oneshot(request).await.expect("dashboard request");
        assert_eq!(response.status(), StatusCode::OK);
        let html = response_body(response).await;
        assert!(!html.is_empty(), "dashboard body should not be empty");
        assert!(html.contains("<html"), "expected an HTML document");
    }

    #[tokio::test]
    async fn edition_defaults_to_community_without_app_state() {
        let state = setup_state().await;
        state
            .create_user("edition@example.com", "admin", "password123")
            .await
            .expect("seed admin user");
        assert!(state.app_state().is_none());
        let app = router(state.clone());
        let cookie = login_cookie(&app, state.base_path()).await;

        let request = Request::builder()
            .uri(format!("{}/", state.base_path()))
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .expect("build dashboard request");
        let response = app.oneshot(request).await.expect("dashboard request");
        assert_eq!(response.status(), StatusCode::OK);
        let html = response_body(response).await;
        assert!(
            html.contains("edition=community"),
            "edition should render as community without a commercial addon"
        );
    }

    #[tokio::test]
    async fn host_branding_renders_tenant_brand() {
        use crate::branding::{BrandContext, BrandingProvider};
        use std::sync::Arc as StdArc;

        struct TestBranding;

        impl BrandingProvider for TestBranding {
            fn brand(&self) -> BrandContext {
                BrandContext {
                    site_name: "Global Site".to_string(),
                    ..Default::default()
                }
            }

            fn brand_for_host(&self, host: &str) -> Option<BrandContext> {
                if host == "tenant.example.com" {
                    Some(BrandContext {
                        site_name: "Tenant Site".to_string(),
                        ..Default::default()
                    })
                } else {
                    None
                }
            }
        }

        let state = setup_state().await;
        state.set_test_branding_provider(Some(StdArc::new(TestBranding)));
        state
            .create_user("admin@example.com", "admin", "password123")
            .await
            .expect("seed admin user");
        let app = router(state.clone());
        let cookie = login_cookie(&app, state.base_path()).await;

        let tenant = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("{}/", state.base_path()))
                    .header(header::COOKIE, cookie.clone())
                    .header(header::HOST, "tenant.example.com")
                    .body(Body::empty())
                    .expect("build tenant request"),
            )
            .await
            .expect("tenant request");
        assert_eq!(tenant.status(), StatusCode::OK);
        let tenant_html = response_body(tenant).await;
        assert!(
            tenant_html.contains("Tenant Site"),
            "tenant host should render the tenant brand"
        );

        let other = app
            .oneshot(
                Request::builder()
                    .uri(format!("{}/", state.base_path()))
                    .header(header::COOKIE, cookie)
                    .header(header::HOST, "other.example.com")
                    .body(Body::empty())
                    .expect("build fallback request"),
            )
            .await
            .expect("fallback request");
        assert_eq!(other.status(), StatusCode::OK);
        let other_html = response_body(other).await;
        assert!(
            other_html.contains("Global Site"),
            "unmatched host should fall back to the global brand"
        );
        assert!(
            !other_html.contains("Tenant Site"),
            "unmatched host must not render the tenant brand"
        );
    }

    #[tokio::test]
    async fn brand_settings_reach_console_and_login_pages() {
        use crate::branding::{BrandContext, BrandingProvider};
        use std::sync::Arc as StdArc;

        struct FullBranding;

        impl BrandingProvider for FullBranding {
            fn brand(&self) -> BrandContext {
                BrandContext {
                    site_name: "Acme PBX".to_string(),
                    logo_url: "https://cdn.example.com/acme-logo.png".to_string(),
                    favicon_url: "https://cdn.example.com/acme.ico".to_string(),
                    primary_color: "#e11d48".to_string(),
                    login_background_url: "https://cdn.example.com/acme-bg.jpg".to_string(),
                    login_title: "Welcome to Acme".to_string(),
                    custom_css: ".acme-marker { color: red; }</style>".to_string(),
                    ..Default::default()
                }
            }
        }

        async fn login_page(app: axum::Router, base_path: &str) -> String {
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(format!("{base_path}/login"))
                        .body(Body::empty())
                        .expect("build login request"),
                )
                .await
                .expect("login request");
            response_body(response).await
        }

        let state = setup_state().await;
        let app = router(state.clone());

        // Without a brand, pages keep the stock palette and no brand images.
        let plain = login_page(app.clone(), state.base_path()).await;
        assert!(!plain.contains("--brand-primary"));
        assert!(!plain.contains("rel=\"icon\""));

        state.set_test_branding_provider(Some(StdArc::new(FullBranding)));
        let html = login_page(app, state.base_path()).await;
        for expected in [
            "--brand-primary: #e11d48",
            ".acme-marker { color: red; }",
            "acme-logo.png",
            "acme.ico",
            "acme-bg.jpg",
            "Welcome to Acme",
        ] {
            assert!(html.contains(expected), "login page should render {expected}");
        }
        assert!(
            !html.contains("red; }</style>"),
            "custom CSS must not close its style element"
        );
    }

    #[tokio::test]
    async fn login_url_keeps_next_as_one_encoded_parameter() {
        let state = setup_state().await;
        assert_eq!(
            state.login_url(Some("/console/e911?tab=report&page=2".to_string())),
            "/console/login?next=%2Fconsole%2Fe911%3Ftab%3Dreport%26page%3D2"
        );
        assert_eq!(state.login_url(None), "/console/login");
    }

    /// Logged out on a nested page with a query: redirected to login, and
    /// after logging in, back to the same page and query.
    #[tokio::test]
    async fn login_returns_to_the_nested_page_and_query() {
        let state = setup_state().await;
        state
            .create_user("admin@example.com", "admin", "password123")
            .await
            .expect("seed admin user");
        let app = router(state.clone());
        let page = format!("{}/extensions/new?from=test&step=2", state.base_path());

        let response = app
            .clone()
            .oneshot(Request::builder().uri(&page).body(Body::empty()).unwrap())
            .await
            .expect("page request");
        assert!(response.status().is_redirection());
        let login = response.headers()[header::LOCATION].to_str().unwrap().to_string();
        assert_eq!(
            login,
            format!(
                "{}/login?next={}",
                state.base_path(),
                urlencoding::encode(&page)
            )
        );

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&login)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("identifier=admin&password=password123"))
                    .unwrap(),
            )
            .await
            .expect("login request");
        assert!(response.status().is_redirection());
        assert_eq!(response.headers()[header::LOCATION].to_str().unwrap(), page);
    }
}

