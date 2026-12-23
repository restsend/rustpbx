use crate::app::AppStateInner;
use crate::config::{
    CallRecordConfig, CallRecordStorageConfig, Config, HttpRouterConfig, IvrFallbackConfig,
    LocatorWebhookConfig, NetworkProfile, ProxyConfig, UserBackendConfig,
};
#[cfg(feature = "console")]
use crate::console::ReloadTarget;
use crate::console::config_helpers::{
    ensure_table_mut, find_or_404, get_config_path, json_error, load_document,
    parse_config_from_str, persist_document,
};
use crate::console::handlers::forms;
use crate::console::{ConsoleState, middleware::AuthRequired};
use crate::models::department::{
    ActiveModel as DepartmentActiveModel, Column as DepartmentColumn, Entity as DepartmentEntity,
};
use crate::models::rbac::{
    ActiveModel as RoleActiveModel, Column as RoleColumn, Entity as RoleEntity, role_permission,
    user_role,
};
use crate::models::user::{
    ActiveModel as UserActiveModel, Column as UserColumn, Entity as UserEntity, Model as UserModel,
};
use crate::rwi::auth::RwiConfig;
use argon2::Argon2;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use futures::stream;
use sea_orm::sea_query::Condition;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration as StdDuration;
use tokio::time;
use toml_edit::{Array, DocumentMut, Item, Table, Value, value};
use tracing::warn;

#[derive(Debug, Clone, Deserialize, Default)]
struct QueryDepartmentFilters {
    pub q: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct QueryUserFilters {
    pub q: Option<String>,
    pub active: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct LogRecentQuery {
    pub limit: Option<usize>,
    pub node: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct LogFollowQuery {
    pub file_identity: Option<String>,
    pub position: Option<u64>,
    pub limit: Option<usize>,
    pub node: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct LogStreamQuery {
    pub file_identity: Option<String>,
    pub position: Option<u64>,
    pub limit: Option<usize>,
    pub node: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct DepartmentPayload {
    pub name: String,
    pub display_label: Option<String>,
    pub slug: Option<String>,
    pub description: Option<String>,
    pub color: Option<String>,
    pub manager_contact: Option<String>,
    #[serde(default)]
    pub metadata: Option<JsonValue>,
}

#[derive(Debug, Clone, Deserialize)]
struct UserPayload {
    pub email: String,
    pub username: String,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub is_active: Option<bool>,
    #[serde(default)]
    pub is_staff: Option<bool>,
    #[serde(default)]
    pub is_superuser: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
struct RolePayload {
    pub name: String,
    pub description: Option<String>,
    #[serde(default)]
    pub permissions: Vec<PermissionEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct PermissionEntry {
    pub resource: String,
    pub action: String,
}

#[derive(Debug, Clone, Deserialize)]
struct AssignRolesPayload {
    pub role_ids: Vec<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ProxySettingsPayload {
    pub quality: Option<crate::call::quality::QualityConfig>,
    pub realms: Option<Vec<String>>,
    pub registrar_expires: Option<u32>,
    pub max_registrar_expires: Option<u32>,
    pub locator_webhook: Option<LocatorWebhookConfig>,
    pub rwi_webhook: Option<LocatorWebhookConfig>,
    pub user_backends: Option<Vec<UserBackendConfig>>,
    pub http_router: Option<HttpRouterConfig>,
    pub jwt_auth: Option<Option<JwtAuthPayload>>,
    /// Global default max ring time (seconds); 0 disables the ring timeout.
    pub max_ring_time: Option<u64>,
    /// Step-IVR session fallback (`[proxy.ivr_fallback]`). `None` keeps the
    /// current value; an inner `None`/empty config removes the section.
    pub ivr_fallback: Option<Option<IvrFallbackConfig>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct JwtAuthPayload {
    pub enabled: bool,
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub user_id_claim: Option<String>,
    #[serde(default)]
    pub issuer: Option<String>,
    #[serde(default)]
    pub audience: Option<String>,
    #[serde(default)]
    pub sip_header_name: Option<String>,
    #[serde(default)]
    pub check_local_user: Option<bool>,
    #[serde(default)]
    pub ws_token_param: Option<String>,
    #[serde(default)]
    pub dev_mint_enabled: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TestLocatorWebhookPayload {
    pub url: String,
    pub headers: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TestRwiWebhookPayload {
    pub url: String,
    pub headers: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TestHttpRouterPayload {
    pub url: String,
    pub headers: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TestUserBackendPayload {
    pub backend: UserBackendConfig,
}

#[derive(Debug, Clone, Serialize)]
struct UserView {
    pub id: i64,
    pub email: String,
    pub username: String,
    pub last_login_at: Option<DateTime<Utc>>,
    pub last_login_ip: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub is_active: bool,
    pub is_staff: bool,
    pub is_superuser: bool,
    pub mfa_enabled: bool,
}

impl From<UserModel> for UserView {
    fn from(model: UserModel) -> Self {
        Self {
            id: model.id,
            email: model.email,
            username: model.username,
            last_login_at: model.last_login_at,
            last_login_ip: model.last_login_ip,
            created_at: model.created_at,
            updated_at: model.updated_at,
            is_active: model.is_active,
            is_staff: model.is_staff,
            is_superuser: model.is_superuser,
            mfa_enabled: model.mfa_enabled,
        }
    }
}

pub fn urls() -> Router<Arc<ConsoleState>> {
    let router = Router::new()
        .route("/settings", get(page_settings))
        .route("/settings/logs/nodes", get(logs_nodes))
        .route("/settings/logs/recent", get(fetch_recent_logs))
        .route("/settings/logs/follow", get(follow_logs))
        .route("/settings/logs/search", get(search_logs))
        .route("/settings/logs/stream", get(stream_logs))
        .route("/settings/config/platform", patch(update_platform_settings))
        .route(
            "/settings/config/platform/auto-external-ip/test",
            post(test_auto_external_ip),
        )
        .route(
            "/settings/config/network-profiles",
            patch(update_network_profiles),
        )
        .route("/settings/config/proxy", patch(update_proxy_settings))
        .route("/settings/config/storage", patch(update_storage_settings))
        .route(
            "/settings/config/storage/test",
            post(test_storage_connection),
        )
        .route(
            "/settings/config/proxy/locator-webhook/test",
            post(test_locator_webhook),
        )
        .route(
            "/settings/config/proxy/rwi-webhook/test",
            post(test_rwi_webhook),
        )
        .route(
            "/settings/config/proxy/http-router/test",
            post(test_http_router),
        )
        .route(
            "/settings/config/proxy/user-backend/test",
            post(test_user_backend),
        )
        .route("/settings/config/security", patch(update_security_settings))
        .route("/settings/config/rwi", patch(update_rwi_settings));

    #[cfg(feature = "commerce")]
    let router = router
        .route("/settings/config/cluster", patch(update_cluster_settings))
        .route(
            "/settings/config/cluster/reload",
            get(cluster_reload_sse_handler),
        )
        .route(
            "/settings/config/cluster/reload-addons",
            get(list_reload_addons_handler),
        );

    router
        .route(
            "/settings/departments",
            post(query_departments).put(create_department),
        )
        .route(
            "/settings/departments/{id}",
            get(get_department)
                .patch(update_department)
                .delete(delete_department),
        )
        .route("/settings/users", post(query_users).put(create_user))
        .route(
            "/settings/users/{id}",
            get(get_user).patch(update_user).delete(delete_user),
        )
        .route(
            "/settings/users/{id}/roles",
            get(get_user_roles).post(assign_user_roles),
        )
        .route(
            "/settings/users/{id}/mfa/reset",
            post(reset_user_mfa),
        )
        .route("/settings/roles", get(list_roles).post(create_role))
        .route(
            "/settings/roles/{id}",
            get(get_role).patch(update_role).delete(delete_role_handler),
        )
}

pub fn api_urls() -> Router<Arc<ConsoleState>> {
    let router = Router::new()
        .route("/settings/logs/nodes", get(logs_nodes))
        .route("/settings/logs/recent", get(fetch_recent_logs))
        .route("/settings/logs/follow", get(follow_logs))
        .route("/settings/logs/search", get(search_logs))
        .route("/settings/logs/stream", get(stream_logs))
        .route("/settings/config/platform", patch(update_platform_settings))
        .route(
            "/settings/config/platform/auto-external-ip/test",
            post(test_auto_external_ip),
        )
        .route(
            "/settings/config/network-profiles",
            patch(update_network_profiles),
        )
        .route("/settings/config/proxy", patch(update_proxy_settings))
        .route("/settings/config/storage", patch(update_storage_settings))
        .route(
            "/settings/config/storage/test",
            post(test_storage_connection),
        )
        .route(
            "/settings/config/proxy/locator-webhook/test",
            post(test_locator_webhook),
        )
        .route(
            "/settings/config/proxy/rwi-webhook/test",
            post(test_rwi_webhook),
        )
        .route(
            "/settings/config/proxy/http-router/test",
            post(test_http_router),
        )
        .route(
            "/settings/config/proxy/user-backend/test",
            post(test_user_backend),
        )
        .route("/settings/config/security", patch(update_security_settings))
        .route("/settings/config/rwi", patch(update_rwi_settings));

    #[cfg(feature = "commerce")]
    let router = router
        .route("/settings/config/cluster", patch(update_cluster_settings))
        .route(
            "/settings/config/cluster/reload",
            get(cluster_reload_sse_handler),
        )
        .route(
            "/settings/config/cluster/reload-addons",
            get(list_reload_addons_handler),
        );

    router
        .route(
            "/settings/departments",
            post(query_departments).put(create_department),
        )
        .route(
            "/settings/departments/{id}",
            get(get_department)
                .patch(update_department)
                .delete(delete_department),
        )
        .route("/settings/users", post(query_users).put(create_user))
        .route(
            "/settings/users/{id}",
            get(get_user).patch(update_user).delete(delete_user),
        )
        .route(
            "/settings/users/{id}/roles",
            get(get_user_roles).post(assign_user_roles),
        )
        .route(
            "/settings/users/{id}/mfa/reset",
            post(reset_user_mfa),
        )
        .route("/settings/roles", get(list_roles).post(create_role))
        .route(
            "/settings/roles/{id}",
            get(get_role).patch(update_role).delete(delete_role_handler),
        )
}

pub async fn page_settings(
    State(state): State<Arc<ConsoleState>>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
) -> Response {
    let settings = build_settings_payload(&state).await;
    let current_user = state.build_current_user_ctx(&user).await;

    state.render_with_headers(
        "console/settings.html",
        json!({
            "nav_active": "settings",
            "settings": settings,
            "settings_data": settings,
            "username": user.username,
            "email": user.email,
            "current_user": current_user,
            "user_is_superuser": user.is_superuser,
        }),
        &headers,
    )
}

async fn build_settings_payload(state: &ConsoleState) -> JsonValue {
    let mut data = serde_json::Map::new();
    let now = Utc::now();
    let mut ami_endpoint = crate::config::DEFAULT_AMI_PATH.to_string();

    let mut platform = json!({});
    let mut proxy = json!({});
    let mut config_meta = json!({ "key_items": [] });
    let mut acl = json!({
        "active_rules": [],
        "embedded_count": 0usize,
        "file_patterns": [],
        "reload_supported": false,
        "metrics": JsonValue::Null,
    });
    let mut operations: Vec<JsonValue> = Vec::new();
    let mut console_meta = JsonValue::Null;

    let mut proxy_stats_value = JsonValue::Null;
    let mut security_value = serde_json::to_value(crate::config::SecurityConfig::default())
        .unwrap_or(JsonValue::Null);

    if let Some(app_state) = state.app_state() {
        let config_arc = app_state.config().clone();
        ami_endpoint = config_arc
            .proxy
            .ami_path
            .clone()
            .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());
        let mut loaded_config: Option<Config> = None;

        if let Some(path) = app_state.config_path.as_ref() {
            match Config::load_async(path).await {
                Ok(cfg) => {
                    loaded_config = Some(cfg);
                }
                Err(err) => {
                    warn!(config_path = %path, ?err, "failed to reload config from disk");
                }
            }
        }

        let config = loaded_config.as_ref().unwrap_or(config_arc.as_ref());
        security_value = serde_json::to_value(
            config.security.clone().unwrap_or_default(),
        )
        .unwrap_or(JsonValue::Null);

        let uptime_duration = now - app_state.uptime;
        let uptime_seconds = uptime_duration.num_seconds().max(0);
        platform = json!({
            "version": crate::version::get_short_version(),
            "uptime_seconds": uptime_seconds,
            "uptime_pretty": human_duration(uptime_duration),
            "http_addr": config.http_addr.clone(),
            "log_level": config.log_level.clone(),
            "log_file": config.log_file.clone(),
            "trust_forward_headers": config.trust_forward_headers,
            "config_loaded_at": app_state.config_loaded_at.to_rfc3339(),
            "config_path": app_state.config_path.clone(),
            "generated_at": now.to_rfc3339(),
        });

        let recorder_path = config.recorder_path();

        let mut key_items: Vec<JsonValue> = Vec::new();
        key_items.push(json!({ "label": "HTTP address", "value": config.http_addr.clone() }));
        if let Some(ext) = config.external_ip.as_ref() {
            key_items.push(json!({ "label": "RTP external IP", "value": ext }));
        } else if let Some(url) = config.auto_external_ip.as_ref() {
            let display = if url.is_empty() {
                "http://ifconfig.me"
            } else {
                url
            };
            key_items.push(
                json!({ "label": "RTP external IP", "value": format!("auto ({})", display) }),
            );
        }
        if let Some(ext) = config.sip_external_ip.as_ref() {
            key_items.push(json!({ "label": "SIP Contact IP", "value": ext }));
        } else if let Some(url) = config.auto_sip_external_ip.as_ref() {
            let display = if url.is_empty() {
                "http://ifconfig.me"
            } else {
                url
            };
            key_items
                .push(json!({ "label": "SIP Contact IP", "value": format!("auto ({})", display) }));
        } else if config.external_ip.is_some() || config.auto_external_ip.is_some() {
            key_items.push(json!({ "label": "SIP Contact IP", "value": "follow RTP external IP" }));
        } else {
            key_items.push(json!({ "label": "SIP Contact IP", "value": "bind address (LAN)" }));
        }
        if !config.local_networks.is_empty() {
            key_items.push(json!({
                "label": "Local networks",
                "value": config.local_networks.join(", "),
            }));
        }
        if let (Some(start), Some(end)) = (config.rtp_start_port, config.rtp_end_port) {
            key_items.push(json!({ "label": "RTP ports", "value": format!("{}-{}", start, end) }));
        }
        key_items.push(json!({ "label": "Recorder path", "value": recorder_path.clone() }));

        if let Some(ref console_cfg) = config.console {
            key_items.push(
                json!({ "label": "Console base path", "value": console_cfg.base_path.clone() }),
            );
        }
        if let Some(ref ami_cfg) = config.ami {
            let allows = ami_cfg
                .allows
                .as_ref()
                .map(|items| items.join(", "))
                .unwrap_or_else(|| "127.0.0.1, ::1".to_string());
            key_items.push(json!({ "label": "AMI allow list", "value": allows }));
        }
        key_items.push(
            json!({ "label": "Config loaded", "value": app_state.config_loaded_at.to_rfc3339() }),
        );
        if let Some(ref path) = app_state.config_path {
            key_items.push(json!({ "label": "Config path", "value": path.clone() }));
        }
        if let Some(summary) = summarize_callrecord(config.callrecord.as_ref()) {
            key_items.push(summary);
        }
        config_meta = json!({ "key_items": key_items });

        let stats = app_state.sip_server().inner.endpoint.inner.get_stats();
        proxy_stats_value = json!({
            "transactions": {
                "running": stats.running_transactions,
                "finished": stats.finished_transactions,
                "waiting_ack": stats.waiting_ack,
            },
            "dialogs": app_state.sip_server().inner.dialog_layer.len(),
        });

        let generated_source = if config.proxy.use_db_config() {
            "database"
        } else {
            "toml"
        };

        proxy = json!({
            "enabled": true,
            "addr": config.proxy.addr.clone(),
            "ports": build_port_list(&config.proxy),
            "modules": config.proxy.modules.clone().unwrap_or_default(),
            "max_concurrency": config.proxy.max_concurrency,
            "registrar_expires": config.proxy.registrar_expires,
            "max_registrar_expires": config.proxy.max_registrar_expires,
            "callid_suffix": config.proxy.callid_suffix.clone(),
            "useragent": config.proxy.useragent.clone(),
            "ua_whitelist": config.proxy.ua_white_list.clone().unwrap_or_default(),
            "ua_blacklist": config.proxy.ua_black_list.clone().unwrap_or_default(),
            "ivr_fallback": config.proxy.ivr_fallback,
            "data_sources": json!({
                "routes": generated_source,
                "trunks": generated_source,
            }),
            "rtp": config.rtp_config(),
            "sip_contact": {
                "sip_external_ip": config.sip_external_ip,
                "auto_sip_external_ip": config.auto_sip_external_ip,
                "local_networks": config.local_networks,
                "contact_lan_use_bind": config.contact_lan_use_bind,
                "sip_contact_always_bind": config.sip_contact_always_bind,
            },
            "user_backends": config.proxy.user_backends.clone(),
            "quality": config.proxy.quality.clone().unwrap_or_default(),
            "locator_webhook": config.proxy.locator_webhook.clone(),
            "rwi_webhook": config.rwi_webhook.clone(),
            "http_router": config.proxy.http_router.clone(),
            "realms": config.proxy.realms.clone().unwrap_or_default(),
            "dos_enabled": config.proxy.dos_enabled,
            "dos_max_cps_per_ip": config.proxy.dos_max_cps_per_ip,
            "dos_max_concurrent_per_ip": config.proxy.dos_max_concurrent_per_ip,
            "dos_scan_probe_threshold": config.proxy.dos_scan_probe_threshold,
            "dos_scan_block_duration_secs": config.proxy.dos_scan_block_duration_secs,
            "uri_max_length": config.proxy.uri_max_length,
            "uri_reject_malformed": config.proxy.uri_reject_malformed,
            "emergency": config.proxy.emergency.clone(),
            "jwt_auth": config.proxy.jwt_auth.clone(),
            "session_cmd_channel_capacity": config.proxy.session_cmd_channel_capacity,
            "session_state_channel_capacity": config.proxy.session_state_channel_capacity,
            "stats": proxy_stats_value.clone(),
        });

        let (active_rules, embedded_count) = resolve_acl_rules(app_state.clone()).await;
        let acl_files = &config.proxy.acl_files;
        acl = json!({
            "active_rules": active_rules,
            "embedded_count": embedded_count,
            "file_patterns": acl_files,
            "reload_supported": true,
            "metrics": JsonValue::Null,
        });

        operations.push(json!({
            "id": "reload-acl",
            "label": "Reload ACL rules",
            "description": "Re-read ACL definitions from config files and embedded lists.",
            "method": "POST",
            "endpoint": format!("{}/reload/acl", ami_endpoint.trim_end_matches('/')),
        }));

        if app_state.config_path.is_some() {
            operations.push(json!({
                "id": "reload-app",
                "label": "Reload application",
                "description": "Validate the configuration file and restart core services.",
                "method": "POST",
                "endpoint": format!("{}/reload/app", ami_endpoint.trim_end_matches('/')),
            }));
        }

        let (storage_meta, storage_profiles) = build_storage_profiles(config);

        data.insert("storage".to_string(), storage_meta.clone());
        data.insert(
            "storage_profiles".to_string(),
            JsonValue::Array(storage_profiles.clone()),
        );

        data.insert(
            "server".to_string(),
            json!({
                "operations": operations.clone(),
                "storage": storage_meta,
                "storage_profiles": storage_profiles,
            }),
        );

        console_meta = config
            .console
            .as_ref()
            .map(|cfg| {
                json!({
                    "base_path": cfg.base_path,
                    "allow_registration": cfg.allow_registration,
                })
            })
            .unwrap_or(JsonValue::Null);

        let recording_meta = config
            .recording
            .as_ref()
            .and_then(|policy| serde_json::to_value(policy).ok())
            .unwrap_or(JsonValue::Null);
        data.insert("recording".to_string(), recording_meta);

        let profiles = display_network_profiles(&config);
        let trunk_profile_refs: HashMap<String, Vec<String>> = {
            let mut map: HashMap<String, Vec<String>> = HashMap::new();
            for (name, trunk) in config.proxy.trunks.iter() {
                if let Some(ref pid) = trunk.profile {
                    map.entry(pid.clone()).or_default().push(name.clone());
                }
            }
            map
        };
        data.insert(
            "network_profiles".to_string(),
            json!({
                "default": config.default_network_profile_id(),
                "explicit": !config.network_profiles.is_empty(),
                "profiles": profiles.iter().map(|p| {
                    json!({
                        "id": p.id,
                        "label": p.label,
                        "description": p.description,
                        "external_ip": p.external_ip,
                        "auto_external_ip": p.auto_external_ip,
                        "sip_external_ip": p.sip_external_ip,
                        "auto_sip_external_ip": p.auto_sip_external_ip,
                        "local_networks": p.local_networks,
                        "contact_lan_use_bind": p.contact_lan_use_bind,
                        "sip_contact_always_bind": p.sip_contact_always_bind,
                        "bind_ip": p.bind_ip,
                        "rtp_start_port": p.rtp_start_port,
                        "rtp_end_port": p.rtp_end_port,
                        "trunk_refs": trunk_profile_refs.get(&p.id).cloned().unwrap_or_default(),
                    })
                }).collect::<Vec<_>>(),
            }),
        );
    } else {
        data.insert("storage".to_string(), json!({ "mode": "unknown" }));
        data.insert(
            "storage_profiles".to_string(),
            JsonValue::Array(Vec::<JsonValue>::new()),
        );
        data.insert(
            "server".to_string(),
            json!({
                "operations": operations.clone(),
                "storage": {"mode": "unknown"},
                "storage_profiles": Vec::<JsonValue>::new(),
            }),
        );
        data.insert("recording".to_string(), JsonValue::Null);
    }

    let stats = json!({
        "generated_at": now.to_rfc3339(),
        "proxy": proxy_stats_value,
    });

    data.insert("platform".to_string(), platform);
    data.insert("proxy".to_string(), proxy);
    data.insert("security".to_string(), security_value);
    data.insert("config".to_string(), config_meta);
    data.insert("acl".to_string(), acl);
    data.insert("stats".to_string(), stats);
    data.insert("ami_endpoint".to_string(), json!(ami_endpoint));
    data.insert(
        "operations".to_string(),
        JsonValue::Array(operations.clone()),
    );
    data.insert("console".to_string(), console_meta);

    // Add RWI configuration
    let rwi_config = if let Some(app_state) = state.app_state() {
        let config_arc = app_state.config().clone();
        config_arc.rwi.clone().unwrap_or_default()
    } else {
        RwiConfig::default()
    };
    data.insert(
        "rwi".to_string(),
        serde_json::to_value(rwi_config).unwrap_or(JsonValue::Null),
    );

    {
        let cluster: Option<crate::config::ClusterConfig> =
            if let Some(app_state) = state.app_state() {
                let cluster_config = app_state
                    .cluster_config
                    .read()
                    .map(|c| c.clone())
                    .unwrap_or(None);
                cluster_config.or_else(|| {
                    // fallback: read from backing config (stale snapshot)
                    // This should not normally happen after startup.
                    let config_arc = app_state.config().clone();
                    config_arc.cluster.clone()
                })
            } else {
                None
            };
        data.insert(
            "cluster".to_string(),
            serde_json::to_value(cluster.or_else(|| Some(crate::config::ClusterConfig::default())))
                .unwrap_or(JsonValue::Null),
        );
    }

    JsonValue::Object(data)
}

async fn resolve_acl_rules(app_state: Arc<AppStateInner>) -> (Vec<String>, usize) {
    let context = app_state.sip_server().inner.data_context.clone();
    let snapshot = context.acl_rules_snapshot();
    let embedded = if let Some(path) = app_state.config_path.as_ref() {
        match Config::load_async(path).await {
            Ok(cfg) => cfg
                .proxy
                .acl_rules
                .as_ref()
                .map(|rules| rules.len())
                .unwrap_or(0),
            Err(err) => {
                warn!(config_path = %path, ?err, "failed to reload config for acl snapshot");
                app_state
                    .sip_server()
                    .inner
                    .proxy_config
                    .load()
                    .acl_rules
                    .as_ref()
                    .map(|rules| rules.len())
                    .unwrap_or(0)
            }
        }
    } else {
        app_state
            .sip_server()
            .inner
            .proxy_config
            .load()
            .acl_rules
            .as_ref()
            .map(|rules| rules.len())
            .unwrap_or(0)
    };

    (snapshot, embedded)
}

fn build_storage_profiles(config: &crate::config::Config) -> (JsonValue, Vec<JsonValue>) {
    use serde_json::Map;

    struct Profile {
        id: String,
        label: &'static str,
        description: String,
        config: Map<String, JsonValue>,
    }

    impl Profile {
        fn new(id: impl Into<String>, label: &'static str, description: impl Into<String>) -> Self {
            Self {
                id: id.into(),
                label,
                description: description.into(),
                config: Map::new(),
            }
        }

        fn insert(&mut self, key: &str, value: JsonValue) {
            self.config.insert(key.to_string(), value);
        }

        fn into_json(self) -> JsonValue {
            let mut object = Map::new();
            object.insert("id".to_string(), json!(self.id));
            object.insert("label".to_string(), json!(self.label));
            object.insert("description".to_string(), json!(self.description));
            object.insert("config".to_string(), JsonValue::Object(self.config));
            JsonValue::Object(object)
        }
    }

    let recorder_path = config.recorder_path();

    let (mode, callrecord_profile) = match config.callrecord.as_ref().map(|cfg| &cfg.storage) {
        Some(CallRecordStorageConfig::Local { root }) => {
            let mut profile = Profile::new(
                "callrecord-local",
                "Call recordings",
                format!("Storing call detail records on {}", root),
            );
            profile.insert("type", json!("local"));
            profile.insert("root", json!(root));
            ("local".to_string(), profile)
        }
        Some(CallRecordStorageConfig::S3 {
            vendor,
            bucket,
            region,
            access_key,
            secret_key,
            endpoint,
            root,
            with_media,
            keep_media_copy,
        }) => {
            let mut profile = Profile::new(
                "callrecord-s3",
                "Call recordings",
                format!("Uploading call detail records to S3 bucket {}", bucket),
            );
            let vendor_value = serde_json::to_value(vendor)
                .ok()
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_else(|| format!("{:?}", vendor).to_lowercase());
            profile.insert("type", json!("s3"));
            profile.insert("vendor", json!(vendor_value));
            profile.insert("bucket", json!(bucket));
            profile.insert("region", json!(region));
            profile.insert("endpoint", json!(endpoint));
            profile.insert("root", json!(root));
            profile.insert(
                "access_key",
                json!(access_key.as_deref().map(mask_basic).unwrap_or_default()),
            );
            profile.insert(
                "secret_key",
                json!(secret_key.as_deref().map(mask_basic).unwrap_or_default()),
            );
            if let Some(flag) = with_media {
                profile.insert("with_media", json!(flag));
            }
            if let Some(flag) = keep_media_copy {
                profile.insert("keep_media_copy", json!(flag));
            }
            ("s3".to_string(), profile)
        }
        Some(CallRecordStorageConfig::Http {
            url,
            headers,
            with_media,
            keep_media_copy,
            ..
        }) => {
            let mut profile = Profile::new(
                "callrecord-http",
                "Call recordings",
                "Streaming call detail records to HTTP endpoint",
            );
            profile.insert("type", json!("http"));
            profile.insert("url", json!(url));
            if let Some(headers) = headers {
                profile.insert("headers", json!(headers));
            }
            if let Some(flag) = with_media {
                profile.insert("with_media", json!(flag));
            }
            if let Some(flag) = keep_media_copy {
                profile.insert("keep_media_copy", json!(flag));
            }
            ("http".to_string(), profile)
        }
        Some(CallRecordStorageConfig::Database {
            database_url,
            table_name,
            ..
        }) => {
            let mut profile = Profile::new(
                "callrecord-database",
                "Call recordings",
                "Storing call detail records in database",
            );
            profile.insert("type", json!("database"));
            if let Some(url) = database_url {
                profile.insert("database_url", json!(url));
            }
            profile.insert("table_name", json!(table_name));
            ("database".to_string(), profile)
        }
        None => {
            let mut profile = Profile::new(
                "callrecord-database",
                "Call detail records",
                "Storing call detail records in the main database",
            );
            profile.insert("type", json!("database"));
            profile.insert("table_name", json!("rustpbx_call_records"));
            ("database".to_string(), profile)
        }
    };

    let mut spool_profile = Profile::new(
        "spool-paths",
        "Spool directories",
        "Server-side spool paths for recordings and media cache.",
    );
    spool_profile.insert("recorder_path", json!(&recorder_path));

    if let Some(policy) = config.recording.as_ref()
        && let Ok(policy_value) = serde_json::to_value(policy)
    {
        spool_profile.insert("recording", policy_value);
    }

    let active_profile_id = callrecord_profile.id.clone();
    let active_description = callrecord_profile.description.clone();
    let storage_mode = mode.clone();

    let mut storage_meta = serde_json::Map::new();
    storage_meta.insert("mode".to_string(), json!(storage_mode));
    storage_meta.insert("active_profile".to_string(), json!(active_profile_id));
    storage_meta.insert("description".to_string(), json!(active_description));
    storage_meta.insert("recorder_path".to_string(), json!(&recorder_path));
    storage_meta.insert(
        "recording".to_string(),
        config
            .recording
            .as_ref()
            .and_then(|policy| serde_json::to_value(policy).ok())
            .unwrap_or(JsonValue::Null),
    );

    let profiles = vec![callrecord_profile.into_json(), spool_profile.into_json()];

    (JsonValue::Object(storage_meta), profiles)
}

async fn query_departments(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<forms::ListQuery<QueryDepartmentFilters>>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "departments", "read").await {
        return resp;
    }
    let db = state.db();
    let mut selector = DepartmentEntity::find().order_by_asc(DepartmentColumn::Name);
    if let Some(filters) = payload.filters.as_ref()
        && let Some(keyword) = filters
            .q
            .as_ref()
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
    {
        let pattern = format!("%{}%", keyword);
        selector = selector.filter(
            Condition::any()
                .add(DepartmentColumn::Name.like(pattern.clone()))
                .add(DepartmentColumn::DisplayLabel.like(pattern.clone()))
                .add(DepartmentColumn::Slug.like(pattern)),
        );
    }

    let paginator = selector.paginate(db, payload.normalize().1);
    let pagination = match forms::paginate(paginator, &payload).await {
        Ok(pagination) => pagination,
        Err(err) => {
            warn!("failed to query departments: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": err.to_string()})),
            )
                .into_response();
        }
    };

    let forms::Pagination {
        items,
        current_page,
        per_page,
        total_items,
        total_pages,
        has_prev,
        has_next,
    } = pagination;

    Json(json!({
        "page": current_page,
        "per_page": per_page,
        "total_items": total_items,
        "total_pages": total_pages,
        "has_prev": has_prev,
        "has_next": has_next,
        "items": items,
    }))
    .into_response()
}

async fn get_department(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "departments", "read").await {
        return resp;
    }
    match DepartmentEntity::find_by_id(id).one(state.db()).await {
        Ok(Some(model)) => Json(model).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "Department not found"})),
        )
            .into_response(),
        Err(err) => {
            warn!("failed to load department {}: {}", id, err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn create_department(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<DepartmentPayload>,
) -> Response {
    if let Err(resp) = state
        .require_permission(&user, "departments", "write")
        .await
    {
        return resp;
    }
    let name = payload.name.trim();
    if name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"message": "Department name is required"})),
        )
            .into_response();
    }

    let now = Utc::now();
    let mut active = DepartmentActiveModel {
        name: Set(name.to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    active.display_label = Set(normalize_opt_string(payload.display_label));
    active.slug = Set(normalize_opt_string(payload.slug));
    active.description = Set(normalize_opt_string(payload.description));
    active.color = Set(normalize_opt_string(payload.color));
    active.manager_contact = Set(normalize_opt_string(payload.manager_contact));
    active.metadata = Set(payload.metadata);

    match active.insert(state.db()).await {
        Ok(model) => (
            StatusCode::CREATED,
            Json(json!({"status": "ok", "id": model.id})),
        )
            .into_response(),
        Err(err) => {
            warn!("failed to create department: {}", err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn update_department(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<DepartmentPayload>,
) -> Response {
    if let Err(resp) = state
        .require_permission(&user, "departments", "write")
        .await
    {
        return resp;
    }
    let model = find_or_404!(DepartmentEntity, id, state.db(), "Department");

    let mut active: DepartmentActiveModel = model.into();
    let name = payload.name.trim();
    if name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"message": "Department name is required"})),
        )
            .into_response();
    }
    active.name = Set(name.to_string());
    active.display_label = Set(normalize_opt_string(payload.display_label));
    active.slug = Set(normalize_opt_string(payload.slug));
    active.description = Set(normalize_opt_string(payload.description));
    active.color = Set(normalize_opt_string(payload.color));
    active.manager_contact = Set(normalize_opt_string(payload.manager_contact));
    active.metadata = Set(payload.metadata);
    active.updated_at = Set(Utc::now());

    match active.update(state.db()).await {
        Ok(_) => Json(json!({"status": "ok"})).into_response(),
        Err(err) => {
            warn!("failed to update department {}: {}", id, err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn delete_department(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state
        .require_permission(&user, "departments", "write")
        .await
    {
        return resp;
    }
    let model = find_or_404!(DepartmentEntity, id, state.db(), "Department");

    let active: DepartmentActiveModel = model.into();
    match active.delete(state.db()).await {
        Ok(_) => Json(json!({"status": "ok"})).into_response(),
        Err(err) => {
            warn!("failed to delete department {}: {}", id, err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn query_users(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(query): Json<forms::ListQuery<QueryUserFilters>>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    let db = state.db();
    let mut selector = UserEntity::find().order_by_asc(UserColumn::Username);
    if let Some(filters) = query.filters.as_ref() {
        if let Some(keyword) = filters
            .q
            .as_ref()
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            let pattern = format!("%{}%", keyword);
            selector = selector.filter(
                Condition::any()
                    .add(UserColumn::Email.like(pattern.clone()))
                    .add(UserColumn::Username.like(pattern)),
            );
        }
        if let Some(active_only) = filters.active
            && active_only
        {
            selector = selector.filter(UserColumn::IsActive.eq(true));
        }
    }

    let paginator = selector.paginate(db, query.normalize().1);
    let pagination = match forms::paginate(paginator, &query).await {
        Ok(pagination) => pagination,
        Err(err) => {
            warn!("failed to query users: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": err.to_string()})),
            )
                .into_response();
        }
    };

    let forms::Pagination {
        items,
        current_page,
        per_page,
        total_items,
        total_pages,
        has_prev,
        has_next,
    } = pagination;

    let view_items: Vec<UserView> = items.into_iter().map(UserView::from).collect();

    Json(json!({
        "page": current_page,
        "per_page": per_page,
        "total_items": total_items,
        "total_pages": total_pages,
        "has_prev": has_prev,
        "has_next": has_next,
        "items": view_items,
    }))
    .into_response()
}

async fn get_user(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    match UserEntity::find_by_id(id).one(state.db()).await {
        Ok(Some(model)) => Json(UserView::from(model)).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "User not found"})),
        )
            .into_response(),
        Err(err) => {
            warn!("failed to load user {}: {}", id, err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn create_user(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<UserPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    let email = payload.email.trim();
    let username = payload.username.trim();
    if email.is_empty() || username.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"message": "Email and username are required"})),
        )
            .into_response();
    }
    let password = match payload
        .password
        .as_ref()
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        Some(password) => password.to_string(),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"message": "Password is required"})),
            )
                .into_response();
        }
    };

    if email_exists(state.db(), email, None).await {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"message": "Email already in use"})),
        )
            .into_response();
    }
    if username_exists(state.db(), username, None).await {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"message": "Username already in use"})),
        )
            .into_response();
    }

    let now = Utc::now();
    let hashed = match hash_password(&password) {
        Ok(hash) => hash,
        Err(err) => {
            warn!("failed to hash password: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": "Failed to hash password"})),
            )
                .into_response();
        }
    };

    let active = UserActiveModel {
        email: Set(email.to_lowercase()),
        username: Set(username.to_string()),
        password_hash: Set(hashed),
        created_at: Set(now),
        updated_at: Set(now),
        is_active: Set(payload.is_active.unwrap_or(true)),
        is_staff: Set(payload.is_staff.unwrap_or(false)),
        is_superuser: Set(payload.is_superuser.unwrap_or(false)),
        ..Default::default()
    };

    match active.insert(state.db()).await {
        Ok(model) => (
            StatusCode::CREATED,
            Json(json!({"status": "ok", "id": model.id})),
        )
            .into_response(),
        Err(err) => {
            warn!("failed to create user: {:#}", err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn update_user(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<UserPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    let model = crate::console::config_helpers::find_or_404!(UserEntity, id, state.db(), "User");

    let email = payload.email.trim();
    let username = payload.username.trim();
    if email.is_empty() || username.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"message": "Email and username are required"})),
        )
            .into_response();
    }

    if email_exists(state.db(), email, Some(id)).await {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"message": "Email already in use"})),
        )
            .into_response();
    }
    if username_exists(state.db(), username, Some(id)).await {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"message": "Username already in use"})),
        )
            .into_response();
    }

    let mut active: UserActiveModel = model.into();
    active.email = Set(email.to_lowercase());
    active.username = Set(username.to_string());
    active.is_active = Set(payload.is_active.unwrap_or(true));
    active.is_staff = Set(payload.is_staff.unwrap_or(false));
    active.is_superuser = Set(payload.is_superuser.unwrap_or(false));
    active.updated_at = Set(Utc::now());

    if let Some(password) = payload
        .password
        .as_ref()
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        match hash_password(password) {
            Ok(hash) => active.password_hash = Set(hash),
            Err(err) => {
                warn!("failed to hash password: {}", err);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"message": "Failed to hash password"})),
                )
                    .into_response();
            }
        }
    }

    match active.update(state.db()).await {
        Ok(_) => Json(json!({"status": "ok"})).into_response(),
        Err(err) => {
            warn!("failed to update user {}: {}", id, err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn delete_user(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    let model = crate::console::config_helpers::find_or_404!(UserEntity, id, state.db(), "User");

    let active: UserActiveModel = model.into();
    match active.delete(state.db()).await {
        Ok(_) => Json(json!({"status": "ok"})).into_response(),
        Err(err) => {
            warn!("failed to delete user {}: {}", id, err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn reset_user_mfa(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    match UserEntity::find_by_id(id).one(state.db()).await {
        Ok(Some(target)) => match state.disable_mfa(&target).await {
            Ok(_) => Json(json!({"status": "ok"})).into_response(),
            Err(err) => {
                warn!("failed to reset MFA for user {}: {}", id, err);
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"message": err.to_string()})),
                )
                    .into_response()
            }
        },
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "User not found"})),
        )
            .into_response(),
        Err(err) => {
            warn!("failed to load user {}: {}", id, err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn email_exists(db: &sea_orm::DatabaseConnection, email: &str, exclude: Option<i64>) -> bool {
    let mut selector = UserEntity::find().filter(UserColumn::Email.eq(email));
    if let Some(id) = exclude {
        selector = selector.filter(UserColumn::Id.ne(id));
    }
    selector.count(db).await.unwrap_or(0) > 0
}

async fn username_exists(
    db: &sea_orm::DatabaseConnection,
    username: &str,
    exclude: Option<i64>,
) -> bool {
    let mut selector = UserEntity::find().filter(UserColumn::Username.eq(username));
    if let Some(id) = exclude {
        selector = selector.filter(UserColumn::Id.ne(id));
    }
    selector.count(db).await.unwrap_or(0) > 0
}

fn normalize_opt_string(value: Option<String>) -> Option<String> {
    value.and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn hash_password(password: &str) -> Result<String, argon2::password_hash::Error> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
}

fn human_duration(duration: Duration) -> String {
    let total = duration.num_seconds().max(0);
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let minutes = (total % 3_600) / 60;
    let seconds = total % 60;

    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{}d", days));
    }
    if hours > 0 {
        parts.push(format!("{}h", hours));
    }
    if minutes > 0 {
        parts.push(format!("{}m", minutes));
    }
    if seconds > 0 && parts.is_empty() {
        parts.push(format!("{}s", seconds));
    }

    if parts.is_empty() {
        "0s".to_string()
    } else {
        parts.join(" ")
    }
}

fn mask_basic(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 4 {
        return "****".to_string();
    }
    let mut masked = String::new();
    masked.extend(&chars[..2]);
    masked.push_str("****");
    masked.extend(&chars[chars.len() - 2..]);
    masked
}

fn summarize_callrecord(config: Option<&CallRecordConfig>) -> Option<JsonValue> {
    match &config?.storage {
        CallRecordStorageConfig::Local { root } => Some(json!({
            "label": "Call record storage",
            "value": format!("Local ({})", root),
        })),
        CallRecordStorageConfig::S3 {
            bucket,
            region,
            endpoint,
            ..
        } => Some(json!({
            "label": "Call record storage",
            "value": format!("S3 bucket {} ({})", bucket, region),
            "hint": endpoint,
        })),
        CallRecordStorageConfig::Http { url, .. } => Some(json!({
            "label": "Call record storage",
            "value": format!("HTTP {}", url),
        })),
        CallRecordStorageConfig::Database {
            database_url,
            table_name,
            ..
        } => Some(json!({
            "label": "Call record storage",
            "value": format!("Database ({})", table_name),
            "hint": database_url.as_deref().unwrap_or("not configured"),
        })),
    }
}

fn build_port_list(proxy_cfg: &ProxyConfig) -> Vec<JsonValue> {
    let mut ports = Vec::new();
    for (idx, port) in proxy_cfg.all_udp_ports().iter().enumerate() {
        ports.push(json!({
            "label": if idx == 0 { "UDP (primary)" } else { "UDP" },
            "value": port,
            "primary": idx == 0,
        }));
    }
    if let Some(port) = proxy_cfg.tcp_port {
        ports.push(json!({ "label": "TCP", "value": port }));
    }
    if let Some(port) = proxy_cfg.tls_port {
        ports.push(json!({ "label": "TLS", "value": port }));
    }
    if let Some(port) = proxy_cfg.ws_port {
        ports.push(json!({ "label": "WS", "value": port }));
    }
    ports
}

#[derive(Debug, Deserialize)]
pub(crate) struct PlatformSettingsPayload {
    #[serde(default, with = "serde_with::rust::double_option")]
    log_level: Option<Option<String>>,
    #[serde(default, with = "serde_with::rust::double_option")]
    log_file: Option<Option<String>>,
    #[serde(default)]
    trust_forward_headers: Option<bool>,
    #[serde(default, with = "serde_with::rust::double_option")]
    external_ip: Option<Option<String>>,
    #[serde(default, with = "serde_with::rust::double_option")]
    auto_external_ip: Option<Option<String>>,
    #[serde(default, with = "serde_with::rust::double_option")]
    sip_external_ip: Option<Option<String>>,
    #[serde(default, with = "serde_with::rust::double_option")]
    auto_sip_external_ip: Option<Option<String>>,
    #[serde(default)]
    local_networks: Option<Option<Vec<String>>>,
    #[serde(default)]
    contact_lan_use_bind: Option<bool>,
    #[serde(default)]
    sip_contact_always_bind: Option<bool>,
    #[serde(default)]
    rtp_start_port: Option<Option<u16>>,
    #[serde(default)]
    rtp_end_port: Option<Option<u16>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TestAutoExternalIpPayload {
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TestStoragePayload {
    pub vendor: crate::storage::S3Vendor,
    pub bucket: String,
    pub region: String,
    #[serde(default)]
    pub access_key: Option<String>,
    #[serde(default)]
    pub secret_key: Option<String>,
    pub endpoint: Option<String>,
    pub root: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct StorageSettingsPayload {
    #[serde(default)]
    recorder_path: Option<Option<String>>,
    #[serde(default)]
    recorder_format: Option<Option<String>>,
    #[serde(default)]
    callrecord: Option<Option<CallRecordStoragePayload>>,
    #[serde(default)]
    recording_policy: Option<Option<RecordingPolicyPayload>>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CallRecordStoragePayload {
    Disabled,
    Local {
        #[serde(default)]
        root: Option<String>,
    },
    S3 {
        vendor: String,
        bucket: String,
        region: String,
        /// Optional; omitted/empty together selects anonymous/public access.
        #[serde(default)]
        access_key: Option<String>,
        /// Optional; omitted/empty together selects anonymous/public access.
        #[serde(default)]
        secret_key: Option<String>,
        #[serde(default)]
        endpoint: Option<String>,
        #[serde(default)]
        root: Option<String>,
        #[serde(default)]
        with_media: Option<bool>,
        #[serde(default)]
        keep_media_copy: Option<bool>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: Option<std::collections::HashMap<String, String>>,
        #[serde(default)]
        with_media: Option<bool>,
        #[serde(default)]
        keep_media_copy: Option<bool>,
    },
}

/// One `[recording.sources.<tag>]` entry submitted from the console UI.
/// Mirrors [`crate::config::RecordingS3Target`]; `bucket` is required.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct RecordingSourceTargetPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    pub bucket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub(crate) struct RecordingPolicyPayload {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    directions: Option<Vec<String>>,
    #[serde(default)]
    caller_allow: Option<Vec<String>>,
    #[serde(default)]
    caller_deny: Option<Vec<String>>,
    #[serde(default)]
    callee_allow: Option<Vec<String>>,
    #[serde(default)]
    callee_deny: Option<Vec<String>>,
    #[serde(default)]
    auto_start: Option<bool>,
    #[serde(default)]
    auto_start_at: Option<crate::config::RecordingAutoStartAt>,
    #[serde(default)]
    filename_pattern: Option<Option<String>>,
    #[serde(default)]
    samplerate: Option<Option<u32>>,
    #[serde(default)]
    ptime: Option<Option<u32>>,
    #[serde(default)]
    path: Option<Option<String>>,
    #[serde(default)]
    format: Option<Option<String>>,
    #[serde(default)]
    force_file: Option<bool>,
    /// Media destination: `local` | `http` | `s3` | `sipflow`.
    #[serde(default, rename = "type")]
    recording_type: Option<crate::config::RecordingType>,
    /// Lifetime in seconds of presigned recording download URLs (S3 mode
    /// only, capped at 7 days by SigV4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signed_url_expiry_secs: Option<u64>,
    /// System-managed outbound ringback stage (record + keep on answer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    record_ringing: Option<bool>,
    /// Default S3 target fields (main bucket). Only meaningful with
    /// `type = "s3"`; omitted keys are cleared by the save.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vendor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bucket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    access_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root: Option<String>,
    /// Per-source S3 bucket overrides keyed by canonical source tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sources: Option<HashMap<String, RecordingSourceTargetPayload>>,
    /// Per-scope decisions (`[recording.scopes]`, key = scope name, value =
    /// record / skip). `None` leaves the existing table untouched — the
    /// console only sends it when the operator edited the scope block, so a
    /// save from another section never drops operator-written scopes
    /// (including addon scopes the console does not render). An explicit
    /// empty map clears them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scopes: Option<HashMap<String, bool>>,
}

/// A scope key is a lowercase identifier (`whole_call`, `agent_leg`, an
/// addon's own name). Anything else cannot match a call shape and is
/// rejected rather than written.
fn valid_recording_scope_key(key: &str) -> bool {
    let mut chars = key.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

#[derive(Debug, Deserialize)]
pub(crate) struct SecuritySettingsPayload {
    #[serde(default)]
    acl_rules: Option<Option<String>>,
    // DoS protection
    dos_enabled: Option<bool>,
    dos_max_cps_per_ip: Option<u32>,
    dos_max_concurrent_per_ip: Option<u32>,
    dos_scan_probe_threshold: Option<u32>,
    dos_scan_block_duration_secs: Option<u64>,
    // URI normalization
    uri_max_length: Option<usize>,
    uri_reject_malformed: Option<bool>,
    // Emergency routing
    emergency: Option<Option<EmergencySettingsPayload>>,
    // Channel capacities
    session_cmd_channel_capacity: Option<usize>,
    session_state_channel_capacity: Option<usize>,
    // Security bans / challenge flood
    bans_enabled: Option<bool>,
    ban_max_failures: Option<u32>,
    ban_window_secs: Option<u64>,
    ban_durations_secs: Option<String>,
    protected_cidrs: Option<String>,
    challenge_settle_secs: Option<u64>,
    reconcile_interval_secs: Option<u64>,
    #[serde(default, with = "serde_with::rust::double_option")]
    alerts_webhook_url: Option<Option<String>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct EmergencySettingsPayload {
    enabled: bool,
    numbers: Vec<String>,
    emergency_trunk: String,
}

pub(crate) async fn update_platform_settings(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<PlatformSettingsPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let config_path = match get_config_path(&state) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let mut doc = match load_document(&config_path) {
        Ok(doc) => doc,
        Err(resp) => return resp,
    };

    let mut modified = false;

    if let Some(level_opt) = payload.log_level {
        if let Some(level) = normalize_opt_string(level_opt) {
            doc["log_level"] = value(level);
        } else {
            doc.insert("log_level", Item::None);
        }
        modified = true;
    }

    if let Some(file_opt) = payload.log_file {
        if let Some(path) = normalize_opt_string(file_opt) {
            doc["log_file"] = value(path);
        } else {
            doc.insert("log_file", Item::None);
        }
        modified = true;
    }

    if let Some(trust) = payload.trust_forward_headers {
        doc["trust_forward_headers"] = value(trust);
        modified = true;
    }

    if let Some(ext_opt) = payload.external_ip {
        if let Some(ip) = normalize_opt_string(ext_opt) {
            doc["external_ip"] = value(ip);
            doc.insert("auto_external_ip", Item::None);
        } else {
            doc.insert("external_ip", Item::None);
        }
        modified = true;
    }

    if let Some(auto_opt) = payload.auto_external_ip {
        if let Some(url) = normalize_opt_string(auto_opt) {
            doc["auto_external_ip"] = value(url);
            doc.insert("external_ip", Item::None);
        } else {
            doc.insert("auto_external_ip", Item::None);
        }
        modified = true;
    }

    if let Some(sip_opt) = payload.sip_external_ip {
        if let Some(ip) = normalize_opt_string(sip_opt) {
            doc["sip_external_ip"] = value(ip);
            doc.insert("auto_sip_external_ip", Item::None);
        } else {
            doc.insert("sip_external_ip", Item::None);
        }
        modified = true;
    }

    if let Some(auto_sip_opt) = payload.auto_sip_external_ip {
        if let Some(url) = normalize_opt_string(auto_sip_opt) {
            doc["auto_sip_external_ip"] = value(url);
            doc.insert("sip_external_ip", Item::None);
        } else {
            doc.insert("auto_sip_external_ip", Item::None);
        }
        modified = true;
    }

    if let Some(networks_opt) = payload.local_networks {
        match networks_opt {
            Some(networks) => {
                let cleaned: Vec<String> = networks
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let mut arr = Array::new();
                for net in cleaned {
                    arr.push(net.as_str());
                }
                doc["local_networks"] = Item::Value(Value::Array(arr));
            }
            None => {
                doc["local_networks"] = Item::Value(Value::Array(Array::new()));
            }
        }
        modified = true;
    }

    if let Some(use_bind) = payload.contact_lan_use_bind {
        doc["contact_lan_use_bind"] = value(use_bind);
        modified = true;
    }

    if let Some(always_bind) = payload.sip_contact_always_bind {
        doc["sip_contact_always_bind"] = value(always_bind);
        modified = true;
    }

    if let Some(start_opt) = payload.rtp_start_port {
        if let Some(port) = start_opt {
            if port == 0 {
                return json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "rtp_start_port must be greater than 0",
                );
            }
            doc["rtp_start_port"] = value(i64::from(port));
        } else {
            doc.remove("rtp_start_port");
        }
        modified = true;
    }

    if let Some(end_opt) = payload.rtp_end_port {
        if let Some(port) = end_opt {
            if port == 0 {
                return json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "rtp_end_port must be greater than 0",
                );
            }
            doc["rtp_end_port"] = value(i64::from(port));
        } else {
            doc.remove("rtp_end_port");
        }
        modified = true;
    }

    let doc_text = doc.to_string();
    let config = match parse_config_from_str(&doc_text) {
        Ok(cfg) => cfg,
        Err(resp) => return resp,
    };

    if let (Some(start), Some(end)) = (config.rtp_start_port, config.rtp_end_port)
        && start > end
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "rtp_start_port must be less than or equal to rtp_end_port",
        );
    }

    if modified {
        if let Some(level) = config.log_level.as_deref().map(str::trim).filter(|s| !s.is_empty())
            && let Err(error) = crate::log_reload::validate_level(level)
        {
            return json_error(StatusCode::UNPROCESSABLE_ENTITY, error);
        }
        if let Err(resp) = persist_document(&config_path, doc_text) {
            return resp;
        }
    }

    // Hot-reload: the platform reload applies the log level (only when the
    // configuration's level changed, so a temporary diagnostic level set via
    // the AMI survives an unrelated save) and every other live platform
    // setting, among them `trust_forward_headers`.
    let mut platform_applied = false;
    let mut platform_msg = String::new();
    if let Some(app_state) = state.app_state() {
        match app_state.reload_proxy_config(&config_path).await {
            Ok(msg) => {
                platform_applied = true;
                platform_msg = msg;
            }
            Err(e) => {
                platform_msg = format!("Failed: {e}");
            }
        }
    }
    // The banner reflects reality: a save that could not hot-apply leaves a
    // pending platform reload marker; a successful one clears any stale mark.
    if platform_applied {
        state.clear_pending_reload(ReloadTarget::Platform);
    } else {
        state.mark_pending_reload(ReloadTarget::Platform);
    }

    // Report the level in force: with a temporary diagnostic level active,
    // `active` differs from the configured level the save just recorded.
    let log_status = crate::log_reload::status();

    Json(json!({
        "status": "ok",
        "requires_restart": !platform_applied,
        "message": platform_msg,
        "platform": {
            "log_level": config.log_level,
            "log_file": config.log_file,
            "trust_forward_headers": config.trust_forward_headers,
        },
        "log_level": {
            "active": log_status.active,
            "configured": log_status.configured,
            "temporary": log_status.temporary,
            "expires_at": log_status.expires_at,
        },
        "rtp": {
            "external_ip": config.external_ip,
            "auto_external_ip": config.auto_external_ip,
            "start_port": config.rtp_start_port,
            "end_port": config.rtp_end_port,
        },
        "sip_contact": {
            "sip_external_ip": config.sip_external_ip,
            "auto_sip_external_ip": config.auto_sip_external_ip,
            "local_networks": config.local_networks,
            "contact_lan_use_bind": config.contact_lan_use_bind,
            "sip_contact_always_bind": config.sip_contact_always_bind,
        },
        "log_level_applied": crate::log_reload::is_initialized()
            && (log_status.temporary
                || log_status.active
                    == crate::log_reload::LevelSpec::configured(
                        config.log_level.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                    )
                    .directives),
        "platform_applied": platform_applied,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(crate) struct NetworkProfilesUpdatePayload {
    #[serde(default)]
    default: Option<String>,
    profiles: Vec<NetworkProfile>,
}

#[derive(Serialize)]
struct NetworkProfilesTomlWrapper {
    #[serde(rename = "network_profile")]
    profiles: Vec<NetworkProfile>,
}

fn display_network_profiles(config: &Config) -> Vec<NetworkProfile> {
    let uses_named_default = config
        .default_network_profile
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .is_some_and(|id| config.network_profiles.iter().any(|p| p.id == id));
    if uses_named_default {
        return config.network_profiles.clone();
    }
    let mut profiles = Vec::with_capacity(config.network_profiles.len() + 1);
    profiles.push(config.default_network_profile());
    profiles.extend(config.network_profiles.iter().cloned());
    profiles
}

fn validate_network_profiles_update(
    profiles: &[NetworkProfile],
    default: Option<&str>,
    config: &Config,
) -> Result<(), Response> {
    let mut seen = HashSet::new();
    for profile in profiles {
        let id = profile.id.trim();
        if id.is_empty() {
            return Err(json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Each network profile must have a non-empty id",
            ));
        }
        if !seen.insert(id.to_string()) {
            return Err(json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Duplicate network profile id: {id}"),
            ));
        }
        if let (Some(start), Some(end)) = (profile.rtp_start_port, profile.rtp_end_port)
            && start > end
        {
            return Err(json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Profile '{id}': rtp_start_port must be <= rtp_end_port"),
            ));
        }
    }

    if let Some(default_id) = default.map(str::trim).filter(|s| !s.is_empty())
        && !seen.contains(default_id)
    {
        return Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Default network profile '{default_id}' was not found"),
        ));
    }

    let old_ids: HashSet<String> = config
        .network_profiles
        .iter()
        .map(|p| p.id.clone())
        .collect();
    let new_ids: HashSet<String> = profiles.iter().map(|p| p.id.trim().to_string()).collect();
    for removed in old_ids.difference(&new_ids) {
        for (name, trunk) in &config.proxy.trunks {
            if trunk.profile.as_deref() == Some(removed.as_str()) {
                return Err(json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!(
                        "Cannot remove profile '{removed}': trunk '{name}' still references it"
                    ),
                ));
            }
        }
    }

    Ok(())
}

fn write_network_profiles_document(
    doc: &mut DocumentMut,
    profiles: &[NetworkProfile],
    default: Option<&str>,
) -> Result<(), Response> {
    if profiles.is_empty() {
        doc.remove("network_profile");
        doc.remove("default_network_profile");
        return Ok(());
    }

    let wrapper = NetworkProfilesTomlWrapper {
        profiles: profiles.to_vec(),
    };
    let item = serialize_to_item(&wrapper, "network_profiles")?;
    if let Item::Table(table) = item {
        if let Some(profile_item) = table.get("network_profile") {
            doc.insert("network_profile", profile_item.clone());
        } else {
            doc.remove("network_profile");
        }
    } else {
        return Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to serialize network profiles",
        ));
    }

    match default.map(str::trim).filter(|s| !s.is_empty()) {
        Some(default_id) => {
            doc["default_network_profile"] = value(default_id);
        }
        None => {
            doc.remove("default_network_profile");
        }
    }

    Ok(())
}

pub(crate) async fn update_network_profiles(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<NetworkProfilesUpdatePayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let config_path = match get_config_path(&state) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let mut doc = match load_document(&config_path) {
        Ok(doc) => doc,
        Err(resp) => return resp,
    };

    let existing_config = match parse_config_from_str(&doc.to_string()) {
        Ok(cfg) => cfg,
        Err(resp) => return resp,
    };

    if let Err(resp) = validate_network_profiles_update(
        &payload.profiles,
        payload.default.as_deref(),
        &existing_config,
    ) {
        return resp;
    }

    if let Err(resp) =
        write_network_profiles_document(&mut doc, &payload.profiles, payload.default.as_deref())
    {
        return resp;
    }

    let doc_text = doc.to_string();
    let config = match parse_config_from_str(&doc_text) {
        Ok(cfg) => cfg,
        Err(resp) => return resp,
    };

    if let Err(resp) = persist_document(&config_path, doc_text) {
        return resp;
    }

    let mut applied = false;
    let mut message = String::new();
    if let Some(app_state) = state.app_state() {
        match app_state.reload_proxy_config(&config_path).await {
            Ok(msg) => {
                applied = true;
                message = msg;
            }
            Err(e) => {
                message = format!("Failed: {e}");
            }
        }
    }
    if applied {
        state.clear_pending_reload(ReloadTarget::Platform);
    } else {
        state.mark_pending_reload(ReloadTarget::Platform);
    }

    let profiles = display_network_profiles(&config);
    let trunk_profile_refs: HashMap<String, Vec<String>> = {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for (name, trunk) in config.proxy.trunks.iter() {
            if let Some(ref pid) = trunk.profile {
                map.entry(pid.clone()).or_default().push(name.clone());
            }
        }
        map
    };

    Json(json!({
        "status": "ok",
        "requires_restart": !applied,
        "message": message,
        "network_profiles": {
            "default": config.default_network_profile_id(),
            "explicit": !config.network_profiles.is_empty(),
            "profiles": profiles.iter().map(|p| {
                json!({
                    "id": p.id,
                    "label": p.label,
                    "description": p.description,
                    "external_ip": p.external_ip,
                    "auto_external_ip": p.auto_external_ip,
                    "sip_external_ip": p.sip_external_ip,
                    "auto_sip_external_ip": p.auto_sip_external_ip,
                    "local_networks": p.local_networks,
                    "contact_lan_use_bind": p.contact_lan_use_bind,
                    "sip_contact_always_bind": p.sip_contact_always_bind,
                    "bind_ip": p.bind_ip,
                    "rtp_start_port": p.rtp_start_port,
                    "rtp_end_port": p.rtp_end_port,
                    "trunk_refs": trunk_profile_refs.get(&p.id).cloned().unwrap_or_default(),
                })
            }).collect::<Vec<_>>(),
        },
        "applied": applied,
    }))
    .into_response()
}

fn serialize_to_item<T: Serialize>(val: &T, field: &str) -> Result<Item, Response> {
    let toml_s = toml::to_string(val).map_err(|err| {
        json_error(
            StatusCode::BAD_REQUEST,
            format!("Failed to serialize {}: {}", field, err),
        )
    })?;
    let new_doc = toml_s.parse::<DocumentMut>().map_err(|err| {
        json_error(
            StatusCode::BAD_REQUEST,
            format!("Invalid {} payload: {}", field, err),
        )
    })?;
    Ok(new_doc.as_item().clone())
}

/// Field names understood by [`RecordingPolicyPayload`]. The console save
/// replaces the whole `[recording]` table with the payload's projection, so
/// every other key in the existing table is operator-managed (retry tuning,
/// HTTP upload fields, `subdir`, …) and must survive the save.
const RECORDING_POLICY_PAYLOAD_FIELDS: &[&str] = &[
    "enabled",
    "directions",
    "caller_allow",
    "caller_deny",
    "callee_allow",
    "callee_deny",
    "auto_start",
    "auto_start_at",
    "filename_pattern",
    "samplerate",
    "ptime",
    "path",
    "format",
    "force_file",
    "type",
    "signed_url_expiry_secs",
    "record_ringing",
    "vendor",
    "bucket",
    "region",
    "access_key",
    "secret_key",
    "endpoint",
    "root",
    "sources",
    // `scopes` is deliberately absent: it is payload-managed only when the
    // operator edited the scope block (payload carries `Some(map)` → the
    // serialized table wins); a payload without it falls through to the
    // preserve branch below, which copies the existing `[recording.scopes]`
    // table — including addon scopes the console does not render.
];

/// Copy operator-managed keys from the previous `[recording]` table into the
/// serialized payload projection before it replaces the table, so a console
/// save never silently drops hand-written settings it does not model.
fn preserve_unmanaged_recording_keys(doc: &DocumentMut, item: &mut Item) {
    let Some(existing) = doc.get("recording").and_then(|field| field.as_table()) else {
        return;
    };
    let Some(table) = item.as_table_mut() else {
        return;
    };
    for (key, value) in existing.iter() {
        if !RECORDING_POLICY_PAYLOAD_FIELDS.contains(&key) && table.get(key).is_none() {
            table.insert(key, value.clone());
        }
    }
}

pub(crate) async fn update_proxy_settings(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<ProxySettingsPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let config_path = match get_config_path(&state) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let mut doc = match load_document(&config_path) {
        Ok(doc) => doc,
        Err(resp) => return resp,
    };

    let mut modified = false;
    let mut rwi_webhook_value: Option<crate::config::LocatorWebhookConfig> = None;
    let mut remove_rwi_webhook = false;
    let table = ensure_table_mut(&mut doc, "proxy");

    if let Some(quality) = payload.quality {
        if quality.receive_timeout_secs == 0 {
            return json_error(StatusCode::BAD_REQUEST, "Quality receive timeout must be positive");
        }
        if quality.enabled || !quality.url.is_empty() {
            match url::Url::parse(&quality.url) {
                Ok(url) if matches!(url.scheme(), "ws" | "wss") && url.host_str().is_some() => {},
                _ => return json_error(StatusCode::BAD_REQUEST, "Quality URL must be a ws:// or wss:// endpoint"),
            }
        }
        for (name, value) in &quality.headers {
            if axum::http::HeaderName::try_from(name.as_str()).is_err()
                || axum::http::HeaderValue::try_from(value.as_str()).is_err() {
                return json_error(StatusCode::BAD_REQUEST, "Invalid quality request header");
            }
        }
        match serialize_to_item(&quality, "quality") {
            Ok(item) => table["quality"] = item,
            Err(resp) => return resp,
        }
        modified = true;
    }

    if let Some(realms) = payload.realms {
        set_string_array(table, "realms", realms);
        modified = true;
    }

    if let Some(registrar_expires) = payload.registrar_expires {
        table["registrar_expires"] = value(i64::from(registrar_expires));
        modified = true;
    }

    if let Some(max_registrar_expires) = payload.max_registrar_expires {
        table["max_registrar_expires"] = value(i64::from(max_registrar_expires));
        modified = true;
    }

    if let Some(max_ring_time) = payload.max_ring_time {
        table["max_ring_time"] = value(i64::try_from(max_ring_time).unwrap_or(0));
        modified = true;
    }

    if let Some(webhook) = payload.locator_webhook {
        if webhook.url.is_empty() {
            if table.contains_key("locator_webhook") {
                table.remove("locator_webhook");
                modified = true;
            }
        } else {
            match serialize_to_item(&webhook, "locator_webhook") {
                Ok(item) => table["locator_webhook"] = item,
                Err(resp) => return resp,
            }
            modified = true;
        }
    }

    if let Some(webhook) = payload.rwi_webhook {
        if webhook.url.is_empty() {
            remove_rwi_webhook = true;
        } else {
            rwi_webhook_value = Some(webhook);
        }
    }

    if let Some(backends) = payload.user_backends {
        #[derive(Serialize)]
        struct UserBackendsToml {
            b: Vec<UserBackendConfig>,
        }
        let wrapper = UserBackendsToml { b: backends };
        let item = match serialize_to_item(&wrapper, "user_backends") {
            Ok(item) => item,
            Err(resp) => return resp,
        };
        let Some(backends_item) = item.as_table().and_then(|t| t.get("b").cloned()) else {
            return json_error(StatusCode::BAD_REQUEST, "Invalid user_backends payload");
        };
        table["user_backends"] = backends_item;
        modified = true;
    }

    if let Some(router) = payload.http_router {
        if router.url.is_empty() {
            if table.contains_key("http_router") {
                table.remove("http_router");
                modified = true;
            }
        } else {
            match serialize_to_item(&router, "http_router") {
                Ok(item) => table["http_router"] = item,
                Err(resp) => return resp,
            }
            modified = true;
        }
    }

    if let Some(jwt_opt) = payload.jwt_auth {
        match jwt_opt {
            Some(jwt) if jwt.enabled && !jwt.secret.is_empty() => {
                match serialize_to_item(&jwt, "jwt_auth") {
                    Ok(item) => table["jwt_auth"] = item,
                    Err(resp) => return resp,
                }
            }
            _ => {
                table.remove("jwt_auth");
            }
        }
        modified = true;
    }

    if let Some(ivr_fallback) = payload.ivr_fallback {
        let effective = ivr_fallback.filter(|c| c.is_configured());
        match effective {
            Some(fb) => match serialize_to_item(&fb, "ivr_fallback") {
                Ok(item) => table["ivr_fallback"] = item,
                Err(resp) => return resp,
            },
            None => {
                table.remove("ivr_fallback");
            }
        }
        modified = true;
    }

    // Write rwi_webhook at root level (after table borrow is done)
    if let Some(mut webhook) = rwi_webhook_value {
        // Older clients omit this setting when saving the same endpoint:
        // carry the previous value forward so a plain re-save does not
        // silently drop the ACK contract.
        if webhook.require_event_ack.is_none()
            && let Some(previous) = doc.get("rwi_webhook").and_then(Item::as_table_like)
            && previous.get("url").and_then(Item::as_str).map(str::trim)
                == Some(webhook.url.trim())
        {
            webhook.require_event_ack =
                previous.get("require_event_ack").and_then(Item::as_bool);
        }
        match serialize_to_item(&webhook, "rwi_webhook") {
            Ok(item) => doc["rwi_webhook"] = item,
            Err(resp) => return resp,
        }
        modified = true;
    }
    if remove_rwi_webhook {
        doc.remove("rwi_webhook");
        modified = true;
    }

    if modified {
        let doc_text = doc.to_string();
        if let Err(resp) = parse_config_from_str(&doc_text) {
            return resp;
        }
        if let Err(resp) = persist_document(&config_path, doc_text) {
            return resp;
        }
    }

    let mut reload_message = String::new();
    let mut reload_applied = false;
    if let Some(app_state) = state.app_state() {
        match app_state.reload_proxy_config(&config_path).await {
            Ok(msg) => {
                reload_applied = true;
                reload_message = msg;
            }
            Err(e) => {
                reload_message = format!("Failed: {e}");
            }
        }
    }
    if reload_applied {
        state.clear_pending_reload(ReloadTarget::Platform);
    } else {
        state.mark_pending_reload(ReloadTarget::Platform);
    }

    Json(json!({
        "status": "ok",
        "requires_restart": !reload_applied,
        "message": reload_message,
    }))
    .into_response()
}

pub(crate) async fn update_storage_settings(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<StorageSettingsPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let config_path = match get_config_path(&state) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let mut doc = match load_document(&config_path) {
        Ok(doc) => doc,
        Err(resp) => return resp,
    };

    let mut modified = false;

    if let Some(path_opt) = payload.recorder_path {
        {
            let table = ensure_table_mut(&mut doc, "recording");
            if let Some(path) = normalize_opt_string(path_opt) {
                table["path"] = value(path);
            } else {
                table.remove("path");
            }
        }
        doc.remove("recorder_path");
        modified = true;
    }

    if let Some(callrecord_opt) = payload.callrecord {
        match callrecord_opt {
            Some(CallRecordStoragePayload::Disabled) | None => {
                doc.remove("callrecord");
            }
            Some(payload) => match serialize_to_item(&payload, "callrecord") {
                Ok(item) => doc["callrecord"] = item,
                Err(resp) => return resp,
            },
        }
        modified = true;
    }

    if let Some(policy_opt) = payload.recording_policy {
        match policy_opt {
            Some(policy_payload) => {
                if let Some(scopes) = policy_payload.scopes.as_ref()
                    && let Some(bad) = scopes
                        .keys()
                        .find(|key| !valid_recording_scope_key(key))
                {
                    return json_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!(
                            "recording.scopes: invalid scope name {bad:?} (lowercase letters, digits, underscores)"
                        ),
                    );
                }
                match serialize_to_item(&policy_payload, "recording_policy") {
                    Ok(mut item) => {
                        preserve_unmanaged_recording_keys(&doc, &mut item);
                        doc["recording"] = item;
                    }
                    Err(resp) => return resp,
                }
            }
            None => {
                doc.remove("recording");
            }
        }
        modified = true;
    }

    if let Some(format_opt) = payload.recorder_format {
        {
            let table = ensure_table_mut(&mut doc, "recording");
            match format_opt {
                Some(format_value) => {
                    let normalized = format_value.trim().to_ascii_lowercase();
                    if normalized.is_empty() {
                        table.remove("format");
                    } else if normalized == "wav" {
                        table["format"] = value(normalized);
                    } else {
                        return json_error(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            "recorder_format must be 'wav'",
                        );
                    }
                }
                None => {
                    table.remove("format");
                }
            }
        }
        doc.remove("recorder_format");
        modified = true;
    }

    let doc_text = doc.to_string();
    let config = match parse_config_from_str(&doc_text) {
        Ok(cfg) => cfg,
        Err(resp) => return resp,
    };

    if let Some(policy) = config.proxy.recording.as_ref().or(config.recording.as_ref())
        && let Err(err) = crate::callrecord::recording_upload::RecordingUploadRuntime::validate_policy(policy)
    {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, err.to_string());
    }

    if modified && let Err(resp) = persist_document(&config_path, doc_text) {
        return resp;
    }

    // Hot-reload recording policy (and wake retry worker if active).
    let mut recording_applied = false;
    let mut recording_msg = String::from("Storage settings saved.");
    if let Some(app_state) = state.app_state() {
        match app_state.reload_recording_config(&config_path).await {
            Ok(msg) => {
                recording_applied = true;
                recording_msg = format!("Recording policy applied. {msg}");
            }
            Err(e) => {
                recording_msg = format!("Recording reload failed: {e}");
            }
        }
    }
    if recording_applied {
        state.clear_pending_reload(ReloadTarget::Recording);
    } else {
        state.mark_pending_reload(ReloadTarget::Recording);
    }

    let (storage_meta, storage_profiles) = build_storage_profiles(&config);

    Json(json!({
        "status": "ok",
        "requires_restart": !recording_applied,
        "message": recording_msg,
        "storage": storage_meta,
        "storage_profiles": storage_profiles,
    }))
    .into_response()
}

pub(crate) async fn update_security_settings(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<SecuritySettingsPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let config_path = match get_config_path(&state) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let mut doc = match load_document(&config_path) {
        Ok(doc) => doc,
        Err(resp) => return resp,
    };

    let mut modified = false;

    if let Some(acl_opt) = payload.acl_rules {
        let table = ensure_table_mut(&mut doc, "proxy");
        match acl_opt {
            Some(raw) => {
                let rules = parse_lines_to_vec(&raw);
                if rules.is_empty() {
                    table.remove("acl_rules");
                } else {
                    set_string_array(table, "acl_rules", rules);
                }
            }
            None => {
                table.remove("acl_rules");
            }
        }
        modified = true;
    }

    {
        let table = ensure_table_mut(&mut doc, "proxy");

        macro_rules! set_opt {
            ($field:ident, $cast:ty) => {
                if let Some(val) = payload.$field {
                    table[stringify!($field)] = value(val as $cast);
                    modified = true;
                }
            };
            ($field:ident) => {
                if let Some(val) = payload.$field {
                    table[stringify!($field)] = value(val);
                    modified = true;
                }
            };
        }

        // DoS protection
        set_opt!(dos_enabled);
        set_opt!(dos_max_cps_per_ip, i64);
        set_opt!(dos_max_concurrent_per_ip, i64);
        set_opt!(dos_scan_probe_threshold, i64);
        set_opt!(dos_scan_block_duration_secs, i64);

        // Channel capacities
        set_opt!(session_cmd_channel_capacity, i64);
        set_opt!(session_state_channel_capacity, i64);

        // URI normalization
        set_opt!(uri_max_length, i64);
        set_opt!(uri_reject_malformed);

        // Emergency routing
        if let Some(emg_opt) = payload.emergency {
            match emg_opt {
                Some(cfg) => {
                    let toml_s = toml::to_string(&cfg).unwrap_or_default();
                    if let Ok(emg_doc) = toml_s.parse::<DocumentMut>() {
                        table["emergency"] = emg_doc.as_item().clone();
                    }
                }
                None => {
                    table.remove("emergency");
                }
            }
            modified = true;
        }
    }

    let has_security_update = payload.bans_enabled.is_some()
        || payload.ban_max_failures.is_some()
        || payload.ban_window_secs.is_some()
        || payload.ban_durations_secs.is_some()
        || payload.protected_cidrs.is_some()
        || payload.challenge_settle_secs.is_some()
        || payload.reconcile_interval_secs.is_some()
        || payload.alerts_webhook_url.is_some();
    if has_security_update {
        let sec_table = ensure_table_mut(&mut doc, "security");
        if sec_table
            .get("bans")
            .map(|item| !item.is_table())
            .unwrap_or(true)
        {
            sec_table.insert("bans", Item::Table(Table::new()));
        }
        if sec_table
            .get("alerts")
            .map(|item| !item.is_table())
            .unwrap_or(true)
        {
            sec_table.insert("alerts", Item::Table(Table::new()));
        }
        let bans_table = sec_table
            .get_mut("bans")
            .and_then(Item::as_table_mut)
            .expect("bans table");
        if let Some(enabled) = payload.bans_enabled {
            bans_table["enabled"] = value(enabled);
            modified = true;
        }
        if let Some(max_failures) = payload.ban_max_failures {
            bans_table["max_failures"] = value(max_failures as i64);
            modified = true;
        }
        if let Some(window_secs) = payload.ban_window_secs {
            bans_table["window_secs"] = value(window_secs as i64);
            modified = true;
        }
        if let Some(durations_raw) = payload.ban_durations_secs.as_ref() {
            let mut durations = Vec::new();
            for part in durations_raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                match part.parse::<u64>() {
                    Ok(v) => durations.push(v),
                    Err(_) => {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            format!("Invalid ban duration: {part}"),
                        );
                    }
                }
            }
            let mut array = Array::new();
            for d in durations {
                array.push(d as i64);
            }
            bans_table["ban_durations_secs"] = Item::Value(Value::Array(array));
            modified = true;
        }
        if let Some(cidrs_raw) = payload.protected_cidrs.as_ref() {
            let cidrs: Vec<String> = cidrs_raw
                .split(|c| c == ',' || c == '\n')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            set_string_array(bans_table, "protected_cidrs", cidrs);
            modified = true;
        }
        if let Some(settle) = payload.challenge_settle_secs {
            bans_table["challenge_settle_secs"] = value(settle as i64);
            modified = true;
        }
        if let Some(reconcile) = payload.reconcile_interval_secs {
            bans_table["reconcile_interval_secs"] = value(reconcile as i64);
            modified = true;
        }
        if let Some(webhook_opt) = payload.alerts_webhook_url.as_ref() {
            let alerts_table = sec_table
                .get_mut("alerts")
                .and_then(Item::as_table_mut)
                .expect("alerts table");
            match webhook_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(url) => {
                    alerts_table["webhook_url"] = value(url);
                }
                None => {
                    alerts_table.remove("webhook_url");
                }
            }
            modified = true;
        }
    }

    let doc_text = doc.to_string();
    let config = match parse_config_from_str(&doc_text) {
        Ok(cfg) => cfg,
        Err(resp) => return resp,
    };
    if let Err(e) =
        crate::security::BanStore::validate_security_config(&config.security.clone().unwrap_or_default())
    {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.to_string());
    }

    if modified && let Err(resp) = persist_document(&config_path, doc_text) {
        return resp;
    }

    let acl_rules = config.proxy.acl_rules.clone().unwrap_or_default();
    let mut reload_message = String::new();
    let mut reload_applied = false;
    if let Some(app_state) = state.app_state() {
        let inner = app_state.sip_server().inner.clone();
        let _ = inner
            .data_context
            .reload_acl_rules(false, Some(Arc::new(config.proxy.clone())))
            .await;
        match app_state.reload_proxy_config(&config_path).await {
            Ok(msg) => {
                reload_applied = true;
                reload_message = msg;
            }
            Err(e) => {
                reload_message = format!("Failed: {e}");
            }
        }
    }
    if reload_applied {
        state.clear_pending_reload(ReloadTarget::Acl);
        state.clear_pending_reload(ReloadTarget::Platform);
    } else {
        state.mark_pending_reload(ReloadTarget::Acl);
        state.mark_pending_reload(ReloadTarget::Platform);
    }

    let mut synced = false;
    let mut peers: Vec<crate::handler::ami::PeerReloadResult> = Vec::new();
    #[cfg(feature = "commerce")]
    if reload_applied
        && has_security_update
        && let Some(app_state) = state.app_state()
    {
        let payload = crate::handler::ami::PingReloadPayload {
            trunks: false,
            routes: false,
            addons: Vec::new(),
            sections: vec!["security".to_string()],
        };
        peers = crate::handler::ami::fanout_reload_to_peers(&app_state, &payload).await;
        synced = true;
    }

    Json(json!({
        "status": "ok",
        "requires_restart": !reload_applied,
        "message": reload_message,
        "synced": synced,
        "peers": peers,
        "security": {
            "acl_rules": acl_rules,
            "bans_enabled": config.security.clone().unwrap_or_default().bans.enabled,
        }
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(crate) struct RwiSettingsPayload {
    max_connections: Option<usize>,
    max_calls_per_connection: Option<usize>,
    orphan_hold_secs: Option<u32>,
    originate_rate_limit: Option<usize>,
    tokens: Option<Vec<RwiTokenPayload>>,
}

#[derive(Debug, Deserialize, Serialize)]
struct RwiTokenPayload {
    token: String,
    scopes: Vec<String>,
}

pub(crate) async fn update_rwi_settings(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<RwiSettingsPayload>,
) -> Response {
    if !state.has_permission(&user, "system", "write").await
        && !state.has_permission(&user, "ami", "access").await
    {
        return json_error(StatusCode::FORBIDDEN, "Permission denied");
    }
    let config_path = match get_config_path(&state) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let mut doc = match load_document(&config_path) {
        Ok(doc) => doc,
        Err(resp) => return resp,
    };

    let mut modified = false;

    // Update [rwi] section
    let rwi_table = ensure_table_mut(&mut doc, "rwi");

    if let Some(max_connections) = payload.max_connections {
        rwi_table.insert("max_connections", value(max_connections as i64));
        modified = true;
    }

    if let Some(max_calls) = payload.max_calls_per_connection {
        rwi_table.insert("max_calls_per_connection", value(max_calls as i64));
        modified = true;
    }

    if let Some(orphan_hold) = payload.orphan_hold_secs {
        rwi_table.insert("orphan_hold_secs", value(orphan_hold as i64));
        modified = true;
    }

    if let Some(rate_limit) = payload.originate_rate_limit {
        rwi_table.insert("originate_rate_limit", value(rate_limit as i64));
        modified = true;
    }

    // Update tokens
    if let Some(tokens) = payload.tokens {
        #[derive(Serialize)]
        struct RwiTokensToml {
            tokens: Vec<RwiTokenPayload>,
        }
        let wrapper = RwiTokensToml { tokens };
        let item = match serialize_to_item(&wrapper, "RWI tokens") {
            Ok(item) => item,
            Err(resp) => return resp,
        };
        let Some(tokens_item) = item.as_table().and_then(|t| t.get("tokens").cloned()) else {
            return json_error(StatusCode::BAD_REQUEST, "Invalid RWI tokens payload");
        };
        rwi_table["tokens"] = tokens_item;
        modified = true;
    }

    let doc_text = doc.to_string();
    let config = match parse_config_from_str(&doc_text) {
        Ok(cfg) => cfg,
        Err(resp) => return resp,
    };

    if modified && let Err(resp) = persist_document(&config_path, doc_text) {
        return resp;
    }

    let rwi_config = config.rwi.clone().unwrap_or_default();
    let mut reload_message = String::new();
    let mut reload_applied = false;
    if let Some(app_state) = state.app_state() {
        if let Some(auth) = app_state.core.rwi_auth.as_ref() {
            crate::rwi::auth::reload_rwi_auth(auth, &config).await;
            reload_applied = true;
            reload_message = "RWI settings applied (auth tokens/contexts updated).".to_string();
        } else {
            reload_message =
                "Saved to disk. RWI gateway is not running; restart to apply.".to_string();
        }
    }

    Json(json!({
        "status": "ok",
        "requires_restart": !reload_applied,
        "message": reload_message,
        "rwi": rwi_config
    }))
    .into_response()
}

#[cfg(feature = "commerce")]
#[derive(Debug, Deserialize)]
pub(crate) struct ClusterSettingsPayload {
    #[serde(default)]
    pub peers: Option<Vec<ClusterPeerPayload>>,
}

#[cfg(feature = "commerce")]
#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct ClusterPeerPayload {
    pub addr: String,
    pub sip_port: u16,
    pub ami_port: u16,
}

#[cfg(feature = "commerce")]
pub(crate) async fn update_cluster_settings(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<ClusterSettingsPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let config_path = match get_config_path(&state) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let mut doc = match load_document(&config_path) {
        Ok(doc) => doc,
        Err(resp) => return resp,
    };

    let mut modified = false;

    if let Some(peers) = payload.peers {
        #[derive(Serialize)]
        struct ClusterToml {
            peers: Vec<ClusterPeerPayload>,
        }
        let wrapper = ClusterToml { peers };
        let item = match serialize_to_item(&wrapper, "cluster peers") {
            Ok(item) => item,
            Err(resp) => return resp,
        };
        let cluster_table = ensure_table_mut(&mut doc, "cluster");
        let Some(peers_item) = item.as_table().and_then(|t| t.get("peers").cloned()) else {
            return json_error(StatusCode::BAD_REQUEST, "Invalid cluster peers payload");
        };
        cluster_table.insert("peers", peers_item);
        modified = true;
    }

    let doc_text = doc.to_string();
    let config = match parse_config_from_str(&doc_text) {
        Ok(cfg) => cfg,
        Err(resp) => return resp,
    };

    if modified && let Err(resp) = persist_document(&config_path, doc_text) {
        return resp;
    }

    let cluster = config.cluster;
    // Update in-memory cluster config so the UI backfills on refresh without requiring restart.
    if let Some(app_state) = state.app_state() {
        app_state.update_cluster_config(cluster.clone());
    }
    Json(json!({
        "status": "ok",
        "requires_restart": true,
        "message": "Cluster settings saved. Please restart the service for changes to take effect.",
        "cluster": cluster,
    }))
    .into_response()
}

/// List registered export/reload addon handlers (no feature gate needed).
#[cfg(feature = "commerce")]
async fn list_reload_addons_handler(State(state): State<Arc<ConsoleState>>) -> Response {
    let items: Vec<serde_json::Value> = if let Some(app_state) = state.app_state() {
        app_state
            .addon_registry
            .export_reload
            .list()
            .into_iter()
            .map(|(id, name)| serde_json::json!({ "id": id, "name": name }))
            .collect()
    } else {
        Vec::new()
    };
    Json(json!({ "addons": items })).into_response()
}

/// SSE-based reload that processes current node + all peers.
#[cfg(feature = "commerce")]
async fn cluster_reload_sse_handler(
    State(state): State<Arc<ConsoleState>>,
    Query(query): Query<crate::handler::ami::PingReloadPayload>,
) -> Response {
    use axum::response::sse::Event as SseEvent;

    let app_state = match state.app_state() {
        Some(s) => s,
        None => {
            use axum::response::sse::Sse;
            return Sse::new(futures::stream::once(async move {
                Ok::<_, std::convert::Infallible>(
                    SseEvent::default()
                        .event("error")
                        .data(r#"{"error":"PBX not running"}"#),
                )
            }))
            .into_response();
        }
    };

    use axum::response::sse::{KeepAlive, Sse};
    let (tx, rx) =
        tokio::sync::mpsc::unbounded_channel::<Result<SseEvent, std::convert::Infallible>>();

    let payload = crate::handler::ami::PingReloadPayload {
        trunks: query.trunks,
        routes: query.routes,
        addons: query.addons,
        sections: Vec::new(),
    };

    let app = app_state.clone();
    crate::utils::spawn(async move {
        macro_rules! sse_send {
            ($event_type:expr, $data:expr) => {
                let tx = tx.clone();
                let _ = tx.send(Ok(SseEvent::default()
                    .event($event_type)
                    .data($data.to_string())));
            };
        }

        // Process trunks on current node
        if payload.trunks {
            sse_send!(
                "progress",
                serde_json::json!({"type": "addon_start", "node": "current", "addon": "trunks"})
            );
            let result = reload_trunks(&app, "current").await;
            sse_send!(
                "progress",
                serde_json::json!({"type": "addon_complete", "node": "current", "addon": "trunks", "result": result})
            );
        }

        // Process routes on current node
        if payload.routes {
            sse_send!(
                "progress",
                serde_json::json!({"type": "addon_start", "node": "current", "addon": "routes"})
            );
            let result = reload_routes_console(&app, "current").await;
            sse_send!(
                "progress",
                serde_json::json!({"type": "addon_complete", "node": "current", "addon": "routes", "result": result})
            );
        }

        // Process addon-based handlers on current node
        for addon_id in &payload.addons {
            sse_send!(
                "progress",
                serde_json::json!({"type": "addon_start", "node": "current", "addon": addon_id})
            );
            let results = app
                .addon_registry
                .export_reload
                .invoke_selected(&[addon_id.clone()], &app)
                .await;
            let json_result = match results.into_iter().next() {
                Some((_, Ok(v))) => serde_json::json!({ "status": "ok", "details": v }),
                Some((_, Err(e))) => serde_json::json!({ "status": "error", "message": e }),
                None => serde_json::json!({ "status": "error", "message": "Handler not found" }),
            };
            sse_send!(
                "progress",
                serde_json::json!({"type": "addon_complete", "node": "current", "addon": addon_id, "result": json_result})
            );
        }

        // Process peer nodes
        let peers = app
            .config()
            .cluster
            .as_ref()
            .map(|c| c.peers.clone())
            .unwrap_or_default();

        let ami_path = app
            .config()
            .proxy
            .ami_path
            .clone()
            .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());

        let mut peer_results_summary: Vec<serde_json::Value> = Vec::new();
        let mut any_error = false;

        for peer in &peers {
            let peer_label = format!("{}:{}", peer.addr, peer.ami_port);
            sse_send!(
                "progress",
                serde_json::json!({"type": "node_start", "node": &peer_label})
            );

            let url = format!(
                "http://{}:{}{}/cluster/reload_sync",
                peer.addr, peer.ami_port, ami_path
            );
            let opts = crate::http_util::HttpFetchOptions::new()
                .with_timeout(std::time::Duration::from_secs(120));

            let start = std::time::Instant::now();
            let req = state.http_client().post(&url).json(&payload);
            match crate::http_util::execute_request(req, &opts.headers, opts.timeout).await {
                Ok(resp) => {
                    let elapsed_ms = start.elapsed().as_millis() as u64;
                    match resp.json::<serde_json::Value>().await {
                        Ok(peer_results) => {
                            sse_send!(
                                "progress",
                                serde_json::json!({"type": "node_complete", "node": &peer_label, "elapsed_ms": elapsed_ms, "result": peer_results})
                            );
                            peer_results_summary.push(serde_json::json!({"node": &peer_label, "status": "ok", "elapsed_ms": elapsed_ms}));
                        }
                        Err(e) => {
                            sse_send!(
                                "progress",
                                serde_json::json!({"type": "node_error", "node": &peer_label, "elapsed_ms": elapsed_ms, "error": format!("Invalid JSON: {}", e)})
                            );
                            any_error = true;
                            peer_results_summary.push(serde_json::json!({"node": &peer_label, "status": "error", "elapsed_ms": elapsed_ms, "error": format!("Invalid JSON: {}", e)}));
                        }
                    }
                }
                Err(e) => {
                    let elapsed_ms = start.elapsed().as_millis() as u64;
                    sse_send!(
                        "progress",
                        serde_json::json!({"type": "node_error", "node": &peer_label, "elapsed_ms": elapsed_ms, "error": format!("Connection failed: {}", e)})
                    );
                    any_error = true;
                    peer_results_summary.push(serde_json::json!({"node": &peer_label, "status": "error", "elapsed_ms": elapsed_ms, "error": format!("Connection failed: {}", e)}));
                }
            }
        }

        let overall_status = if any_error { "error" } else { "ok" };
        sse_send!(
            "complete",
            serde_json::json!({"type": "complete", "overall_status": overall_status, "peers": peer_results_summary})
        );
    });

    let sse_stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (event, rx))
    });
    Sse::new(sse_stream)
        .keep_alive(
            KeepAlive::new()
                .interval(std::time::Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response()
}

/// Reload trunks helper (mirrors the AMI handler's logic).
#[cfg(feature = "commerce")]
async fn reload_trunks(app: &crate::app::AppStateInner, _node: &str) -> serde_json::Value {
    let config_path = app.config_path.clone();
    let config_override = if let Some(path) = config_path.as_ref() {
        crate::config::Config::load_async(path)
            .await
            .ok()
            .map(|cfg| std::sync::Arc::new(cfg.proxy))
    } else {
        None
    };

    match app
        .sip_server()
        .inner
        .data_context
        .reload_trunks(true, config_override)
        .await
    {
        Ok(metrics) => {
            if let Some(ref console) = app.console {
                console.clear_pending_reload(ReloadTarget::Trunks);
            }
            serde_json::json!({ "addon": "trunks", "status": "ok", "reloaded": metrics.total })
        }
        Err(e) => {
            serde_json::json!({ "addon": "trunks", "status": "error", "message": e.to_string() })
        }
    }
}

/// Reload routes helper (mirrors the AMI handler's logic).
#[cfg(feature = "commerce")]
async fn reload_routes_console(app: &crate::app::AppStateInner, _node: &str) -> serde_json::Value {
    let config_path = app.config_path.clone();
    let config_override = if let Some(path) = config_path.as_ref() {
        crate::config::Config::load_async(path)
            .await
            .ok()
            .map(|cfg| std::sync::Arc::new(cfg.proxy))
    } else {
        None
    };

    match app
        .sip_server()
        .inner
        .data_context
        .reload_routes(true, config_override)
        .await
    {
        Ok(metrics) => {
            if let Some(ref console) = app.console {
                console.clear_pending_reload(ReloadTarget::Routes);
            }
            serde_json::json!({ "addon": "routes", "status": "ok", "reloaded": metrics.total })
        }
        Err(e) => {
            serde_json::json!({ "addon": "routes", "status": "error", "message": e.to_string() })
        }
    }
}

#[cfg_attr(not(feature = "commerce"), allow(dead_code))]
const CLUSTER_LOG_FETCH_TIMEOUT_SECS: u64 = 10;

#[cfg_attr(not(feature = "commerce"), allow(dead_code))]
struct ClusterLogTarget {
    label: String,
    base_url: String,
}

#[cfg(feature = "commerce")]
fn cluster_log_peers(state: &ConsoleState) -> Vec<crate::config::ClusterPeer> {
    let Some(app_state) = state.app_state() else {
        return Vec::new();
    };
    let cluster_config = app_state
        .cluster_config
        .read()
        .map(|c| c.clone())
        .unwrap_or(None);
    cluster_config
        .or_else(|| app_state.config().cluster.clone())
        .map(|c| c.peers)
        .unwrap_or_default()
}

#[cfg(not(feature = "commerce"))]
fn resolve_log_node_target(
    _state: &ConsoleState,
    node: &str,
) -> Result<Option<ClusterLogTarget>, String> {
    let node = node.trim();
    if node.is_empty() || node == "local" {
        return Ok(None);
    }
    Err(format!("Unknown cluster node: {node}"))
}

#[cfg(feature = "commerce")]
fn resolve_log_node_target(
    state: &ConsoleState,
    node: &str,
) -> Result<Option<ClusterLogTarget>, String> {
    let node = node.trim();
    if node.is_empty() || node == "local" {
        return Ok(None);
    }
    let peers = cluster_log_peers(state);
    let peer = peers
        .iter()
        .find(|p| node == format!("{}:{}", p.addr, p.sip_port) || node == p.addr)
        .ok_or_else(|| format!("Unknown cluster node: {node}"))?;
    let ami_path = state
        .app_state()
        .and_then(|app| app.config().proxy.ami_path.clone())
        .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());
    Ok(Some(ClusterLogTarget {
        label: format!("{}:{}", peer.addr, peer.sip_port),
        base_url: format!("http://{}:{}{}", peer.addr, peer.ami_port, ami_path),
    }))
}

#[cfg(feature = "commerce")]
fn tag_peer_log_path(payload: &mut JsonValue, label: &str) {
    let Some(path) = payload
        .get("path")
        .and_then(|v| v.as_str())
        .map(|v| v.to_string())
    else {
        return;
    };
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("path".to_string(), json!(format!("[{label}] {path}")));
    }
}

#[cfg(feature = "commerce")]
async fn fetch_peer_log_payload(
    state: &ConsoleState,
    target: &ClusterLogTarget,
    kind: &str,
    query: &str,
) -> Result<JsonValue, Response> {
    let url = format!("{}/cluster/logs/{}?{}", target.base_url, kind, query);
    let opts = crate::http_util::HttpFetchOptions::new().with_timeout(
        std::time::Duration::from_secs(CLUSTER_LOG_FETCH_TIMEOUT_SECS),
    );
    let request = state.http_client().get(&url);
    match crate::http_util::execute_request(request, &opts.headers, opts.timeout).await {
        Ok(response) => {
            let status = response.status();
            let body = response
                .json::<JsonValue>()
                .await
                .unwrap_or(JsonValue::Null);
            if !status.is_success() {
                if kind == "search" && matches!(status.as_u16(), 400 | 409 | 429) {
                    return Err((StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY), Json(body)).into_response());
                }
                let detail = body
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("no detail");
                return Err(json_error(
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "Node {} responded with HTTP {status}: {detail}",
                        target.label
                    ),
                ));
            }
            let mut body = body;
            tag_peer_log_path(&mut body, &target.label);
            Ok(body)
        }
        Err(err) => Err(json_error(
            StatusCode::BAD_GATEWAY,
            format!("Failed to reach node {}: {err}", target.label),
        )),
    }
}

#[cfg(feature = "commerce")]
fn peer_log_stream(
    state: &ConsoleState,
    target: ClusterLogTarget,
    start_position: u64,
    limit: usize,
    file_identity: Option<String>,
) -> Response {
    let client = state.http_client().clone();
    let url = format!("{}/cluster/logs/follow", target.base_url);
    let label = target.label;

    let stream = stream::unfold((start_position, file_identity, url, label), move |(cursor, identity, url, label)| {
        let client = client.clone();
        async move {
            time::sleep(StdDuration::from_millis(1000)).await;

            let mut fetch_url = format!("{url}?position={cursor}&limit={limit}");
            if let Some(ref identity) = identity { fetch_url.push_str(&format!("&file_identity={identity}")); }
            let opts = crate::http_util::HttpFetchOptions::new().with_timeout(
                std::time::Duration::from_secs(CLUSTER_LOG_FETCH_TIMEOUT_SECS),
            );
            let request = client.get(&fetch_url);

            let (mut payload, next_cursor) =
                match crate::http_util::execute_request(request, &opts.headers, opts.timeout).await
                {
                    Ok(response) if response.status().is_success() => {
                        let body = response
                            .json::<JsonValue>()
                            .await
                            .unwrap_or(JsonValue::Null);
                        let next = body
                            .get("next_position")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(cursor);
                        (body, next)
                    }
                    Ok(response) => {
                        let status = response.status();
                        (
                            json!({
                                "status": "error",
                                "message": format!("Node {label} responded with HTTP {status}."),
                            }),
                            cursor,
                        )
                    }
                    Err(err) => (
                        json!({
                            "status": "ok",
                            "path": JsonValue::Null,
                            "lines": [],
                            "next_position": cursor,
                            "reset": false,
                            "truncated": false,
                            "message": format!("Node {label} unreachable: {err}"),
                        }),
                        cursor,
                    ),
                };

            let next_identity = payload.get("file_identity").and_then(JsonValue::as_str)
                .filter(|value| crate::log_viewer::valid_file_identity(value)).map(str::to_owned).or(identity);
            tag_peer_log_path(&mut payload, &label);
            let event = axum::response::sse::Event::default()
                .event("logs")
                .data(payload.to_string());
            Some((Ok::<_, Infallible>(event), (next_cursor, next_identity, url, label)))
        }
    });

    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(StdDuration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response()
}

#[cfg_attr(not(feature = "commerce"), allow(unused_variables))]
async fn logs_nodes(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if !user.is_superuser {
        return json_error(
            StatusCode::FORBIDDEN,
            "Permission denied. Superuser required.",
        );
    }

    #[cfg_attr(not(feature = "commerce"), allow(unused_mut))]
    let mut nodes = vec![json!({ "id": "local", "label": "local", "local": true })];

    #[cfg(feature = "commerce")]
    {
        let peers = cluster_log_peers(&state);
        // A load-balanced console cannot keep a "local" cursor pinned to one node.
        if !peers.is_empty() {
            nodes.clear();
        }
        for peer in peers {
            let id = format!("{}:{}", peer.addr, peer.sip_port);
            nodes.push(json!({
                "id": id,
                "label": id,
                "addr": peer.addr,
                "sip_port": peer.sip_port,
                "ami_port": peer.ami_port,
                "local": false,
            }));
        }
    }

    Json(json!({ "status": "ok", "nodes": nodes })).into_response()
}

async fn fetch_recent_logs(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Query(query): Query<LogRecentQuery>,
) -> Response {
    if !user.is_superuser {
        return json_error(
            StatusCode::FORBIDDEN,
            "Permission denied. Superuser required.",
        );
    }

    let limit = crate::log_viewer::normalize_log_limit(query.limit);

    match resolve_log_node_target(&state, query.node.as_deref().unwrap_or_default()) {
        Err(message) => return json_error(StatusCode::NOT_FOUND, message),
        #[cfg(feature = "commerce")]
        Ok(Some(target)) => {
            return match fetch_peer_log_payload(
                &state,
                &target,
                "recent",
                &format!("limit={limit}"),
            )
            .await
            {
                Ok(payload) => Json(payload).into_response(),
                Err(response) => response,
            };
        }
        _ => {}
    }

    let path = resolve_log_file_path(&state);
    match crate::log_viewer::recent_log_payload(path.as_deref(), limit).await {
        Ok(mut payload) => {
            if let Some(app) = state.app_state() {
                payload["logging"] = crate::log_viewer::logging_metadata_from_config(app.config());
            }
            Json(payload).into_response()
        }
        Err(message) => json_error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

async fn search_logs(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Query(query): Query<crate::log_viewer::SearchQuery>,
) -> Response {
    if !user.is_superuser {
        return json_error(StatusCode::FORBIDDEN, "Permission denied. Superuser required.");
    }
    if let Err(message) = query.validate() { return json_error(StatusCode::BAD_REQUEST, message); }
    if query.node.as_deref().is_none_or(|node| node.trim().is_empty()) {
        return json_error(StatusCode::BAD_REQUEST, "A specific log node is required");
    }
    #[cfg(feature = "commerce")]
    if query.node.as_deref() == Some("local") && !cluster_log_peers(&state).is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "Use a configured node ID for a clustered log search");
    }
    match resolve_log_node_target(&state, query.node.as_deref().unwrap_or_default()) {
        Err(message) => return json_error(StatusCode::NOT_FOUND, message),
        #[cfg(feature = "commerce")]
        Ok(Some(target)) => {
            let mut peer_query = query.clone();
            peer_query.node = None;
            let encoded = match serde_urlencoded::to_string(peer_query) {
                Ok(encoded) => encoded,
                Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid log search query"),
            };
            return match fetch_peer_log_payload(&state, &target, "search", &encoded).await {
                Ok(payload) => Json(payload).into_response(), Err(response) => response,
            };
        }
        _ => {}
    }
    crate::log_viewer::search_response(resolve_log_file_path(&state), query).await
}

async fn follow_logs(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Query(query): Query<LogFollowQuery>,
) -> Response {
    if !user.is_superuser {
        return json_error(
            StatusCode::FORBIDDEN,
            "Permission denied. Superuser required.",
        );
    }

    if query.file_identity.as_deref().is_some_and(|identity| !crate::log_viewer::valid_file_identity(identity)) {
        return json_error(StatusCode::BAD_REQUEST, "Invalid log file identity");
    }

    let position = query.position.unwrap_or(0);
    let limit = crate::log_viewer::normalize_log_limit(query.limit);

    match resolve_log_node_target(&state, query.node.as_deref().unwrap_or_default()) {
        Err(message) => return json_error(StatusCode::NOT_FOUND, message),
        #[cfg(feature = "commerce")]
        Ok(Some(target)) => {
            return match fetch_peer_log_payload(
                &state,
                &target,
                "follow",
                &match query.file_identity.as_deref() {
                    Some(identity) => format!("position={position}&limit={limit}&file_identity={identity}"),
                    None => format!("position={position}&limit={limit}"),
                },
            )
            .await
            {
                Ok(payload) => Json(payload).into_response(),
                Err(response) => response,
            };
        }
        _ => {}
    }

    let path = resolve_log_file_path(&state);
    match crate::log_viewer::follow_log_payload(path.as_deref(), position, limit, query.file_identity.as_deref()).await {
        Ok(payload) => Json(payload).into_response(),
        Err(message) => json_error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

async fn stream_logs(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Query(query): Query<LogStreamQuery>,
) -> Response {
    if !user.is_superuser {
        return json_error(
            StatusCode::FORBIDDEN,
            "Permission denied. Superuser required.",
        );
    }

    if query.file_identity.as_deref().is_some_and(|identity| !crate::log_viewer::valid_file_identity(identity)) {
        return json_error(StatusCode::BAD_REQUEST, "Invalid log file identity");
    }

    let start_position = query.position.unwrap_or(0);
    let limit = crate::log_viewer::normalize_log_limit(query.limit);

    match resolve_log_node_target(&state, query.node.as_deref().unwrap_or_default()) {
        Err(message) => return json_error(StatusCode::NOT_FOUND, message),
        #[cfg(feature = "commerce")]
        Ok(Some(target)) => {
            return peer_log_stream(&state, target, start_position, limit, query.file_identity);
        }
        _ => {}
    }

    let Some(path) = resolve_log_file_path(&state) else {
        return Json(json!({
            "status": "ok",
            "available": false,
            "exists": false,
            "path": JsonValue::Null,
            "lines": [],
            "next_position": 0u64,
            "reset": false,
            "truncated": false,
            "message": "Log file is not configured. Set settings -> platform -> log_file first.",
        }))
        .into_response();
    };

    let path_for_stream = path.clone();

    let stream = stream::unfold((start_position, query.file_identity), move |(mut cursor, mut identity)| {
        let path = path_for_stream.clone();
        async move {
            time::sleep(StdDuration::from_millis(1000)).await;

            let payload = crate::log_viewer::follow_log_stream_frame(&path, cursor, limit, identity.as_deref()).await;
            if let Some(next) = payload.get("next_position").and_then(|v| v.as_u64()) {
                cursor = next;
            }

            if let Some(next) = payload.get("file_identity").and_then(JsonValue::as_str) {
                identity = Some(next.to_owned());
            }
            let event = axum::response::sse::Event::default()
                .event("logs")
                .data(payload.to_string());
            Some((Ok::<_, Infallible>(event), (cursor, identity)))
        }
    });

    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(StdDuration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response()
}

fn resolve_log_file_path(state: &ConsoleState) -> Option<String> {
    state
        .app_state()
        .and_then(|app| crate::log_viewer::log_file_path_from_config(app.config()))
}

fn parse_lines_to_vec(raw: &str) -> Vec<String> {
    raw.lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .map(|line| line.to_string())
        .collect()
}

fn set_string_array(table: &mut Table, key: &str, values: Vec<String>) {
    let mut array = Array::new();
    for value in values {
        array.push(value.as_str());
    }
    table[key] = Item::Value(Value::Array(array));
}

pub(crate) async fn test_storage_connection(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<TestStoragePayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    use crate::storage::{Storage, StorageConfig};
    use uuid::Uuid;

    let config = StorageConfig::S3 {
        vendor: payload.vendor,
        bucket: payload.bucket,
        region: payload.region,
        access_key: payload.access_key,
        secret_key: payload.secret_key,
        endpoint: payload.endpoint,
        prefix: payload.root,
    };

    let storage = match Storage::new(&config) {
        Ok(s) => s,
        Err(err) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("Failed to initialize storage: {}", err),
            );
        }
    };

    let filename = format!("test-connection-{}.txt", Uuid::new_v4());
    let content = b"RustPBX storage connection test";

    let test_fut = async {
        storage
            .write(&filename, bytes::Bytes::from_static(content))
            .await?;
        if let Err(err) = storage.delete(&filename).await {
            warn!("Failed to delete test file {}: {}", filename, err);
        }
        Ok::<_, anyhow::Error>(())
    };

    match tokio::time::timeout(std::time::Duration::from_secs(10), test_fut).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("Failed to write test file: {}", err),
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::REQUEST_TIMEOUT,
                "Storage connection timed out after 10 seconds",
            );
        }
    }

    Json(json!({
        "status": "ok",
        "message": "Connection successful. Test file created and deleted.",
    }))
    .into_response()
}

pub(crate) async fn test_locator_webhook(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<TestLocatorWebhookPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let opts = crate::http_util::HttpFetchOptions::new()
        .with_timeout(std::time::Duration::from_secs(5))
        .with_headers(payload.headers.unwrap_or_default());

    let test_event = json!({
        "event": "test",
        "timestamp": crate::utils::rfc3339_local(Utc::now()),
        "message": "RustPBX locator webhook test"
    });

    let req = state.http_client().post(&payload.url).json(&test_event);
    match crate::http_util::execute_request(req, &opts.headers, opts.timeout).await {
        Ok(resp) => Json(json!({
            "status": "ok",
            "message": format!("Webhook test successful: HTTP {}", resp.status()),
        }))
        .into_response(),
        Err(err) => json_error(
            StatusCode::BAD_REQUEST,
            format!("Webhook request failed: {}", err),
        ),
    }
}

pub(crate) async fn test_rwi_webhook(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<TestRwiWebhookPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }

    match crate::rwi::webhook::send_test_event(&payload.url, payload.headers.as_ref()).await {
        Ok(()) => Json(json!({
            "status": "ok",
            "message": "RWI webhook test successful",
        }))
        .into_response(),
        Err(err) => json_error(
            StatusCode::BAD_REQUEST,
            format!("RWI webhook request failed: {}", err),
        ),
    }
}

pub(crate) async fn test_http_router(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<TestHttpRouterPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    let opts = crate::http_util::HttpFetchOptions::new()
        .with_timeout(std::time::Duration::from_secs(5))
        .with_headers(payload.headers.unwrap_or_default());

    let test_request = json!({
        "call_id": "test-call-id",
        "from": "sip:test@localhost",
        "to": "sip:echo@localhost",
        "method": "INVITE",
        "uri": "sip:echo@localhost",
        "direction": "internal"
    });

    let req = state.http_client().post(&payload.url).json(&test_request);
    match crate::http_util::execute_request(req, &opts.headers, opts.timeout).await {
        Ok(resp) => Json(json!({
            "status": "ok",
            "message": format!("HTTP Router test successful: HTTP {}", resp.status()),
        }))
        .into_response(),
        Err(err) => json_error(
            StatusCode::BAD_REQUEST,
            format!("HTTP Router request failed: {}", err),
        ),
    }
}

pub(crate) async fn test_auto_external_ip(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<TestAutoExternalIpPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }

    let url = payload.url.unwrap_or_default();
    match crate::auto_external_ip::detect_external_ip(&url).await {
        Ok(ip) => Json(json!({
            "status": "ok",
            "ip": ip.to_string(),
        }))
        .into_response(),
        Err(e) => json_error(
            StatusCode::BAD_GATEWAY,
            format!("Auto external IP detection failed: {}", e),
        ),
    }
}

pub(crate) async fn test_user_backend(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<TestUserBackendPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "system", "write").await {
        return resp;
    }
    match payload.backend {
        UserBackendConfig::Memory { .. } => Json(json!({
            "status": "ok",
            "message": "Memory backend configuration is valid."
        }))
        .into_response(),
        UserBackendConfig::Http { url, .. } => {
            let opts = crate::http_util::HttpFetchOptions::new()
                .with_timeout(std::time::Duration::from_secs(5));

            match crate::http_util::execute_request(
                state.http_client().get(&url),
                &opts.headers,
                opts.timeout,
            )
            .await
            {
                Ok(resp) => Json(json!({
                    "status": "ok",
                    "message": format!("HTTP backend reachable: HTTP {}", resp.status()),
                }))
                .into_response(),
                Err(err) => json_error(
                    StatusCode::BAD_REQUEST,
                    format!("HTTP backend unreachable: {}", err),
                ),
            }
        }
        UserBackendConfig::Database { url, .. } => {
            if let Some(db_url) = url {
                Json(json!({
                    "status": "ok",
                    "message": format!("Database URL configured: {}", db_url)
                }))
                .into_response()
            } else {
                json_error(StatusCode::BAD_REQUEST, "Database URL is missing")
            }
        }
        UserBackendConfig::Plain { path } => {
            if std::path::Path::new(&path).exists() {
                Json(json!({
                    "status": "ok",
                    "message": format!("Plain file exists: {}", path)
                }))
                .into_response()
            } else {
                json_error(
                    StatusCode::BAD_REQUEST,
                    format!("Plain file does not exist: {}", path),
                )
            }
        }
        UserBackendConfig::Extension { .. } => Json(json!({
            "status": "ok",
            "message": "Extension backend uses internal database."
        }))
        .into_response(),
    }
}

async fn list_roles(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    match RoleEntity::find()
        .order_by_asc(RoleColumn::Name)
        .all(state.db())
        .await
    {
        Ok(roles) => Json(json!({ "items": roles })).into_response(),
        Err(err) => {
            warn!("failed to list roles: {}", err);
            json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
        }
    }
}

async fn get_role(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    let db = state.db();
    let role = match RoleEntity::find_by_id(id).one(db).await {
        Ok(Some(r)) => r,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "Role not found"),
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };
    let perms = match role_permission::Entity::find()
        .filter(role_permission::Column::RoleId.eq(id))
        .all(db)
        .await
    {
        Ok(p) => p,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };
    Json(json!({ "role": role, "permissions": perms })).into_response()
}

async fn create_role(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<RolePayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    let name = payload.name.trim();
    if name.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "Role name is required");
    }
    let now = Utc::now();
    let active = RoleActiveModel {
        name: Set(name.to_string()),
        description: Set(Some(payload.description.unwrap_or_default())),
        is_system: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let inserted = match RoleEntity::insert(active)
        .exec_with_returning(state.db())
        .await
    {
        Ok(r) => r,
        Err(err) => {
            warn!("failed to create role: {}", err);
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
        }
    };
    for entry in &payload.permissions {
        let perm = role_permission::ActiveModel {
            role_id: Set(inserted.id),
            resource: Set(entry.resource.clone()),
            action: Set(entry.action.clone()),
            ..Default::default()
        };
        if let Err(err) = role_permission::Entity::insert(perm).exec(state.db()).await {
            warn!("failed to insert permission: {}", err);
        }
    }
    (
        StatusCode::CREATED,
        Json(json!({ "status": "ok", "id": inserted.id })),
    )
        .into_response()
}

async fn update_role(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<RolePayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    let db = state.db();
    let model = crate::console::config_helpers::find_or_404!(RoleEntity, id, db, "Role");
    if model.is_system {
        return json_error(StatusCode::FORBIDDEN, "Cannot modify system roles");
    }
    let mut active: RoleActiveModel = model.into();
    let name = payload.name.trim();
    if !name.is_empty() {
        active.name = Set(name.to_string());
    }
    if let Some(desc) = payload.description {
        active.description = Set(Some(desc));
    }
    active.updated_at = Set(Utc::now());
    if let Err(err) = active.update(db).await {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }
    if let Err(err) = role_permission::Entity::delete_many()
        .filter(role_permission::Column::RoleId.eq(id))
        .exec(db)
        .await
    {
        warn!("failed to clear permissions for role {}: {}", id, err);
    }
    for entry in &payload.permissions {
        let perm = role_permission::ActiveModel {
            role_id: Set(id),
            resource: Set(entry.resource.clone()),
            action: Set(entry.action.clone()),
            ..Default::default()
        };
        if let Err(err) = role_permission::Entity::insert(perm).exec(db).await {
            warn!("failed to insert permission: {}", err);
        }
    }
    Json(json!({ "status": "ok" })).into_response()
}

async fn delete_role_handler(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    let db = state.db();
    let model = crate::console::config_helpers::find_or_404!(RoleEntity, id, db, "Role");
    if model.is_system {
        return json_error(StatusCode::FORBIDDEN, "Cannot delete system roles");
    }
    match RoleEntity::delete_by_id(id).exec(db).await {
        Ok(_) => Json(json!({ "status": "ok" })).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn get_user_roles(
    AxumPath(user_id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    let db = state.db();
    let assignments = match user_role::Entity::find()
        .filter(user_role::Column::UserId.eq(user_id))
        .all(db)
        .await
    {
        Ok(rows) => rows,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };
    let role_ids: Vec<i64> = assignments.iter().map(|r| r.role_id).collect();
    let roles = match RoleEntity::find()
        .filter(RoleColumn::Id.is_in(role_ids))
        .all(db)
        .await
    {
        Ok(r) => r,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };
    Json(json!({ "items": roles })).into_response()
}

async fn assign_user_roles(
    AxumPath(user_id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<AssignRolesPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "users", "manage").await {
        return resp;
    }
    let db = state.db();
    if let Err(err) = user_role::Entity::delete_many()
        .filter(user_role::Column::UserId.eq(user_id))
        .exec(db)
        .await
    {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }
    let now = Utc::now();
    for role_id in &payload.role_ids {
        let assignment = user_role::ActiveModel {
            user_id: Set(user_id),
            role_id: Set(*role_id),
            created_at: Set(now),
            ..Default::default()
        };
        if let Err(err) = user_role::Entity::insert(assignment).exec(db).await {
            warn!(
                "failed to assign role {} to user {}: {}",
                role_id, user_id, err
            );
        }
    }
    Json(json!({ "status": "ok" })).into_response()
}

#[cfg(test)]
mod tests {
    use crate::console::handlers::test_helpers::{setup_state, superuser};

    use super::*;
    use crate::models::rbac;

    #[cfg(feature = "commerce")]
    #[tokio::test]
    async fn log_nodes_pin_collection_to_configured_cluster_addresses() {
        let app = crate::app::AppStateBuilder::new()
            .with_config(Config { database_url: "sqlite::memory:".into(), ..Default::default() })
            .with_skip_sip_bind().build().await.unwrap();
        let peers = vec![
            crate::config::ClusterPeer { addr: "127.0.0.1".into(), sip_port: 5060, ami_port: 8080 },
            crate::config::ClusterPeer { addr: "127.0.0.2".into(), sip_port: 5060, ami_port: 8081 },
        ];
        app.update_cluster_config(Some(crate::config::ClusterConfig {
            peers: peers.clone(), ..Default::default()
        }));
        let state = setup_state().await;
        state.set_app_state(Some(Arc::downgrade(&app)));
        let response = logs_nodes(State(state.clone()), AuthRequired(superuser())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&body).unwrap();
        let nodes = body["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), peers.len(), "cluster collection must not include a load-balanced local alias");
        for (node, peer) in nodes.iter().zip(peers) {
            let id = format!("{}:{}", peer.addr, peer.sip_port);
            assert_eq!(node["id"], id);
            let target = resolve_log_node_target(&state, node["id"].as_str().unwrap()).unwrap().unwrap();
            assert_eq!(target.base_url, format!("http://{}:{}{}", peer.addr, peer.ami_port,
                crate::config::DEFAULT_AMI_PATH));
        }
        state.set_app_state(None);
        let response = logs_nodes(State(state), AuthRequired(superuser())).await;
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["nodes"][0]["id"], "local");
    }

    #[tokio::test]
    async fn log_follow_resumes_rotated_files_and_reports_actual_loss() {
        use std::io::Write;
        use tower::ServiceExt;
        async fn router_for(path: &std::path::Path) -> (crate::app::AppState, axum::Router) {
            let app = crate::app::AppStateBuilder::new()
                .with_config(Config {
                    database_url: "sqlite::memory:".into(),
                    log_file: Some(path.to_string_lossy().into_owned()),
                    media: Some(crate::config::MediaSection {
                        quality_stats: crate::media::quality_stats::QualityStatsConfig {
                            enabled: true, sample_interval_ms: 500, window_ms: 2000, log_interval_ms: 2000,
                        },
                        volume_stats: crate::media::volume_stats::VolumeStatsConfig { enabled: true },
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .with_skip_sip_bind()
                .build()
                .await
                .unwrap();
            let state = setup_state().await;
            state.set_app_state(Some(Arc::downgrade(&app)));
            let router = api_urls().with_state(state).layer(axum::Extension(
                crate::console::middleware::ApiTokenAuth(superuser()),
            ));
            (app, router)
        }
        async fn get(
            router: &axum::Router,
            position: Option<u64>,
            limit: usize,
            identity: Option<&str>,
        ) -> JsonValue {
            let mut url = match position {
                None => format!("/settings/logs/recent?node=local&limit={limit}"),
                Some(position) => {
                    format!("/settings/logs/follow?node=local&position={position}&limit={limit}")
                }
            };
            if let Some(identity) = identity {
                url.push_str(&format!("&file_identity={identity}"));
            }
            let response = router
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri(url)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }
        for new_text in ["new-1\n", "new-1\nnew-2\nnew-3\n"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let base = dir.path().join("runtime.log");
            let first_old = chrono::NaiveDate::from_ymd_opt(2026, 7, 1).unwrap().and_hms_opt(0, 0, 0).unwrap();
            for hour in 0..1100 {
                let time = first_old + chrono::Duration::hours(hour);
                std::fs::write(dir.path().join(format!("runtime.log.{}", time.format("%Y-%m-%d-%H"))),
                    "historical-row\n").expect("write old hourly archive");
            }
            std::fs::write(&base, "old-prefix\n").expect("write old prefix");
            let metadata = std::fs::metadata(&base).expect("old metadata");
            let identity = crate::file_identity::of_path(&base, &metadata).expect("identity");
            let position = metadata.len();
            let (_app, router) = router_for(&base).await;
            let recent = get(&router, None, 1, None).await;
            assert_eq!(recent["logging"]["quality_stats"]["enabled"], true);
            assert_eq!(recent["logging"]["quality_stats"]["sample_interval_ms"], 500);
            assert_eq!(recent["logging"]["volume_stats"]["enabled"], true);
            assert_eq!(recent["logging"]["sipflow_configured"], false);
            assert!(recent["logging"]["revision"].as_str().is_some());
            std::fs::OpenOptions::new()
                .append(true)
                .open(&base)
                .expect("open old")
                .write_all(b"old-tail\n")
                .expect("write old tail");
            std::fs::rename(&base, dir.path().join("runtime.log.2026-10-04-08")).expect("rotate");
            std::fs::write(&base, new_text).expect("write new active log");
            std::fs::write(
                dir.path().join("runtime.log.2026-10-04-08.2"),
                "collision-2\n",
            )
            .expect("write first collision");
            std::fs::write(
                dir.path().join("runtime.log.2026-10-04-08.10"),
                "collision-10\n",
            )
            .expect("write next collision");
            let first = get(&router, Some(position), 200, Some(&identity)).await;
            assert_eq!(first["lines"], json!(["old-tail"]));
            assert_eq!(recent["file_identity"], identity);
            assert_eq!(first["next_position"], 0);
            assert_eq!(first["reset"], false);
            assert_eq!(first["truncated"], true);
            assert_eq!(first["gaps"], json!([]));
            let mut cursor = first;
            for expected in [
                json!(["collision-2"]),
                json!(["collision-10"]),
                json!(new_text.lines().collect::<Vec<_>>()),
            ] {
                let next_identity = cursor["file_identity"].as_str().expect("next identity");
                cursor = get(&router, Some(0), 200, Some(next_identity)).await;
                assert_eq!(cursor["lines"], expected);
                assert_eq!(cursor["reset"], false);
                assert_eq!(cursor["gaps"], json!([]));
            }
            assert_eq!(cursor["truncated"], false);
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("runtime.log");
        std::fs::write(&base, "old-1\n").expect("write old");
        let (_app, router) = router_for(&base).await;
        let recent = get(&router, None, 1, None).await;
        std::fs::rename(&base, dir.path().join("runtime.log.2026-10-04-08"))
            .expect("rename before create");
        let identity = recent["file_identity"].as_str().expect("old identity");
        let waiting = get(&router, Some(6), 200, Some(identity)).await;
        assert_eq!(waiting["file_identity"], identity);
        assert_eq!(waiting["next_position"], 6);
        assert_eq!(waiting["gaps"], json!([]));
        std::fs::write(&base, "new-1\n").expect("create active");
        let switched = get(&router, Some(6), 200, Some(identity)).await;
        assert_eq!(switched["next_position"], 0);
        assert_eq!(switched["reset"], false);
        assert_eq!(switched["gaps"], json!([]));

        for loss in ["file_unavailable", "file_truncated", "directory_limit"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let base = dir.path().join("runtime.log");
            std::fs::write(&base, "old-prefix-that-is-longer-than-new-file\n").expect("write old");
            let metadata = std::fs::metadata(&base).expect("metadata");
            let identity = crate::file_identity::of_path(&base, &metadata).expect("identity");
            if loss != "file_truncated" {
                let archive = dir.path().join("runtime.log.2026-10-04-08");
                std::fs::rename(&base, &archive).expect("rotate old");
                std::fs::write(&base, "new-1\nnew-2\n").expect("write new");
                if loss == "file_unavailable" {
                    std::fs::remove_file(archive).expect("delete old");
                }
                if loss == "directory_limit" {
                    for index in 0..1024 {
                        std::fs::write(dir.path().join(format!("runtime.log.2026-10-04-08.{}", index + 1)), "")
                            .expect("write pending segment");
                    }
                }
            } else {
                std::fs::write(&base, "new-1\nnew-2\n").expect("truncate same file");
            }
            let (_app, router) = router_for(&base).await;
            let recovered = get(&router, Some(metadata.len()), 1, Some(&identity)).await;
            assert_eq!(recovered["lines"], json!(["new-1"]));
            assert_eq!(recovered["next_position"], 6);
            assert_eq!(recovered["reset"], true);
            assert_eq!(recovered["truncated"], true);
            assert_eq!(recovered["gaps"], json!([loss]));
        }
    }

    /// `SEARCH_SLOT` is a process-global single-scan semaphore shared by
    /// every test in this binary that reaches `search_response`: under
    /// full-suite parallel load another test's scan can hold the slot and
    /// a request here gets 429. Retry briefly instead of failing on
    /// scheduling noise — production keeps the busy response.
    async fn search_with_retry(router: &axum::Router, url: String) -> axum::response::Response {
        use tower::ServiceExt;
        for attempt in 0..60 {
            let response = router.clone().oneshot(axum::http::Request::builder().uri(url.clone())
                .body(axum::body::Body::empty()).unwrap()).await.unwrap();
            if response.status() != StatusCode::TOO_MANY_REQUESTS || attempt == 59 {
                return response;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        unreachable!("retry loop always returns");
    }

    #[tokio::test]
    async fn historical_log_search_accepts_bare_relative_path() {
        let file = tempfile::NamedTempFile::new_in(".").unwrap();
        let path = file.path().file_name().unwrap().to_str().unwrap().to_owned();
        let line = "2026-10-04T10:00:01+00:00 INFO call_id=call-abcdef relative";
        std::fs::write(file.path(), format!("{line}\n")).unwrap();
        let app = crate::app::AppStateBuilder::new().with_config(Config {
            database_url: "sqlite::memory:".into(),
            log_file: Some(path),
            ..Default::default()
        }).with_skip_sip_bind().build().await.unwrap();
        let state = setup_state().await;
        state.set_app_state(Some(Arc::downgrade(&app)));
        let router = api_urls().with_state(state).layer(axum::Extension(
            crate::console::middleware::ApiTokenAuth(superuser())));
        let response = search_with_retry(&router,
            "/settings/logs/search?node=local&start=2026-10-04T10%3A00%3A00Z&end=2026-10-04T10%3A01%3A00Z&callIds=%5B%22call-abcdef%22%5D".to_string())
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["lines"], json!([line]));
        assert_eq!(body["complete"], true);
    }

    #[tokio::test]
    async fn historical_log_search_matches_span_and_session_delimiters() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let expected = [
            "2026-10-04T10:00:01Z DEBUG pc{label=call-abcdef}: transport ready",
            "2026-10-04T10:00:02Z DEBUG session{call_id=call-abcdef}: receiver registered",
            "2026-10-04T10:00:03Z INFO App ivr stopped for session call-abcdef: restart",
            "2026-10-04T10:00:04Z DEBUG pc{label=\"call-abcdef\"}: transport closed",
        ];
        let excluded = [
            "2026-10-04T10:00:05Z DEBUG pc{label=call-abcdef-long}: another call",
            "2026-10-04T10:00:06Z INFO App ivr stopped for session call-abcdef-long: restart",
            "2026-10-04T10:00:07Z INFO call_id=call-abcdef}: another literal ID",
            "2026-10-04T10:00:08Z INFO call_id=other/call-abcdef another call",
            "2026-10-04T10:00:09Z INFO call_id=call-abcdef:5060 another call",
            "2026-10-04T10:00:10Z DEBUG pc{label=call-abcdef}:suffix}: another literal ID",
            "2026-10-04T10:00:11Z INFO App ivr stopped for session call-abcdef:: restart",
            "2026-10-04T10:00:12Z DEBUG pc{label=call-abcdef-long}:gather: another call",
            "2026-10-04T10:00:13Z DEBUG pc{label=call-abcdef}:gather:: malformed scope",
            "2026-10-04T10:00:14Z DEBUG pc{label=call-abcdef}:ice{state=ready}suffix: malformed scope",
        ];
        // Use the same formatter as production for nested instrumented scopes.
        // Serialized: the exact-content assertion races with sibling tests'
        // LogCapture subscribers over tracing's process-wide callsite
        // interest cache (a muted capture under parallel load looked like
        // missing lines).
        let _capture_serial = crate::log_capture::capture_test_lock();
        let (logs, _log_guard, _interest) = crate::log_capture::LogCapture::start();
        tracing::info_span!("pc", label = %"call-abcdef").in_scope(|| {
            tracing::info_span!("gather").in_scope(|| tracing::debug!("nested gather"));
            tracing::info_span!("ice", state = "connected").in_scope(|| {
                tracing::info_span!("gather").in_scope(|| tracing::debug!("nested ICE gather"));
            });
            tracing::info_span!("ice", state = "ready }: path {x}")
                .in_scope(|| tracing::debug!("quoted span fields"));
        });
        let expected: Vec<String> = expected.into_iter().map(str::to_owned)
            .chain(logs.text().lines().map(|line| format!("2026-10-04T10:00:15Z {line}")))
            .collect();
        std::fs::write(file.path(), expected.iter().map(String::as_str).chain(excluded)
            .collect::<Vec<_>>().join("\n") + "\n").unwrap();
        let app = crate::app::AppStateBuilder::new().with_config(Config {
            database_url: "sqlite::memory:".into(),
            log_file: Some(file.path().to_string_lossy().into_owned()),
            ..Default::default()
        }).with_skip_sip_bind().build().await.unwrap();
        let state = setup_state().await;
        state.set_app_state(Some(Arc::downgrade(&app)));
        let router = api_urls().with_state(state).layer(axum::Extension(
            crate::console::middleware::ApiTokenAuth(superuser())));
        let response = search_with_retry(&router,
            "/settings/logs/search?node=local&start=2026-10-04T10%3A00%3A00Z&end=2026-10-04T10%3A01%3A00Z&callIds=%5B%22call-abcdef%22%5D".to_string())
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&body).unwrap();
        // Failure forensics for the load-only flake (fixed rounds observed:
        // sqlite pool `ConnectionAcquire(Timeout)` in setup_state; a muted
        // LogCapture from parallel callsite-interest registration). If it
        // ever resurfaces, these show WHICH mechanism fired.
        let captured_lines = logs.text().lines().count();
        assert_eq!(
            body["lines"],
            json!(expected),
            "search mismatch: captured(capture_test_lock held)={captured_lines} lines, body has {} lines, complete={}, gaps={}",
            body["lines"].as_array().map(|a| a.len()).unwrap_or(0),
            body["complete"],
            body["gaps"]
        );
        assert_eq!(body["complete"], true);
        assert_eq!(body["gaps"], json!([]));
    }

    #[tokio::test]
    async fn historical_log_search_reads_rotated_files_and_resumes_without_duplicates() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");
        // Rotation suffixes are interpreted in LOCAL time (tracing-appender
        // rolls by the local clock), so derive them from the query window
        // instead of hardcoding UTC hours — the suite must not depend on TZ.
        let local_suffix = |utc_hour: u32| -> String {
            use chrono::TimeZone;
            chrono::Utc
                .with_ymd_and_hms(2026, 10, 4, utc_hour, 0, 0)
                .unwrap()
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d-%H")
                .to_string()
        };
        std::fs::write(dir.path().join(format!("runtime.log.{}", local_suffix(10u32))),
            "2026-10-04T10:00:01+00:00 INFO call_id=call-abcdef first\n2026-10-04T10:00:03+00:00 INFO call_id=call-other unrelated\n2026-10-04T10:00:02+00:00 INFO call_id=call-abcdef second\n").unwrap();
        std::fs::write(dir.path().join(format!("runtime.log.{}", local_suffix(11u32))),
            "2026-10-04T11:00:00+00:00 INFO call_id=call-other unrelated\n").unwrap();
        std::fs::write(dir.path().join(format!("runtime.log.{}", local_suffix(12u32))),
            "2026-10-04T12:00:00+00:00 INFO call_id=call-abcdef third\n").unwrap();
        std::fs::write(&path,
            "2026-10-04T13:00:04+00:00 INFO call_id=call-abcdef fourth\n2026-10-04T13:00:05+00:00 INFO call_id=xcall-abcdef prefix\n").unwrap();
        let app = crate::app::AppStateBuilder::new().with_config(Config {
            database_url: "sqlite::memory:".into(),
            log_file: Some(path.to_string_lossy().into_owned()),
            ..Default::default()
        }).with_skip_sip_bind().build().await.unwrap();
        let state = setup_state().await;
        state.set_app_state(Some(Arc::downgrade(&app)));
        let router = api_urls().with_state(state.clone()).layer(axum::Extension(
            crate::console::middleware::ApiTokenAuth(superuser())));
        let mut cursor = None;
        let mut lines = Vec::new();
        for _ in 0..6 {
            let mut url = "/settings/logs/search?node=local&start=2026-10-04T10%3A00%3A00Z&end=2026-10-04T13%3A01%3A00Z&callIds=%5B%22call-abcdef%22%5D&limit=1".to_string();
            if let Some(value) = &cursor { url.push_str(&format!("&cursor={value}")); }
            let response = search_with_retry(&router, url).await;
            assert_eq!(response.status(), StatusCode::OK, "historical search must be a public authenticated API");
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let body: JsonValue = serde_json::from_slice(&body).unwrap();
            lines.extend(body["lines"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()));
            if body["complete"] == true { cursor = None; break; }
            cursor = Some(body["nextCursor"].as_str().unwrap().to_owned());
        }
        assert!(cursor.is_none(), "bounded continuation must finish");
        assert_eq!(lines.len(), 4);
        assert!(lines[0].ends_with("first"));
        assert!(lines[1].ends_with("second"), "timestamp disorder must not hide a matching event");
        assert!(lines[2].ends_with("third"));
        assert!(lines[3].ends_with("fourth"));
        let search_url = |suffix: &str| format!(
            "/settings/logs/search?node=local&start=2026-10-04T10%3A00%3A00Z&end=2026-10-04T13%3A01%3A00Z&callIds=%5B%22call-abcdef%22%5D{suffix}");
        let request = |url: String| axum::http::Request::builder().uri(url)
            .body(axum::body::Body::empty()).unwrap();
        let denied = api_urls().with_state(state.clone()).oneshot(request(search_url(""))).await.unwrap();
        assert_eq!(denied.status(), StatusCode::SEE_OTHER, "existing authentication must protect log data");
        let mut user = superuser(); user.is_superuser = false;
        let denied = api_urls().with_state(state.clone()).layer(axum::Extension(
            crate::console::middleware::ApiTokenAuth(user))).oneshot(request(search_url(""))).await.unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let malformed = search_with_retry(&router, search_url("&limit=201")).await;
        assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
        let first_page = search_with_retry(&router, search_url("&limit=1")).await;
        let body = axum::body::to_bytes(first_page.into_body(), 1024 * 1024).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&body).unwrap();
        let continuation = format!("&cursor={}", body["nextCursor"].as_str().unwrap());
        let rotated = dir.path().join("runtime.log.2026-10-04-21");
        std::fs::rename(&path, &rotated).unwrap();
        std::fs::write(&path,
            "2026-10-04T13:00:09+00:00 INFO call_id=call-abcdef new-file\n").unwrap();
        let response = search_with_retry(&router, search_url(&continuation)).await;
        assert_eq!(response.status(), StatusCode::CONFLICT,
            "rotation must not silently omit a new base file and claim complete");
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(rotated, &path).unwrap();
        // Enqueue delay can put an earlier event in a later write period.
        let delayed = dir.path().join("runtime.log.2026-10-04-23");
        std::fs::write(&delayed,
            "2026-10-04T10:00:01+00:00 INFO call_id=call-abcdef delayed\n").unwrap();
        let mut suffix = String::new();
        let mut found_delayed = false;
        for _ in 0..4 {
            let response = search_with_retry(&router, search_url(&suffix)).await;
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let body: JsonValue = serde_json::from_slice(&body).unwrap();
            found_delayed |= body["lines"].as_array().unwrap().iter().any(|line| line.as_str().unwrap().ends_with("delayed"));
            if body["complete"] == true { break; }
            suffix = format!("&cursor={}", body["nextCursor"].as_str().unwrap());
        }
        assert!(found_delayed, "later write periods must retain delayed matching events");
        std::fs::remove_file(delayed).unwrap();
        // Large files remain bounded and require explicit continuation.

        use std::io::Write;
        let mut output = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        let unrelated = format!("2026-10-04T09:00:00+00:00 INFO unrelated {}\n", "x".repeat(1000));
        for _ in 0..5000 { output.write_all(unrelated.as_bytes()).unwrap(); }
        output.write_all(b"2026-10-04T13:00:06+00:00 INFO call_id=call-abcdef last\n").unwrap();
        drop(output);
        let mut suffix = String::new();
        let mut found_last = false;
        for _ in 0..6 {
            let response = search_with_retry(&router, search_url(&suffix)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let body: JsonValue = serde_json::from_slice(&body).unwrap();
            assert!(body["scannedBytes"].as_u64().unwrap() <= 4 * 1024 * 1024);
            found_last |= body["lines"].as_array().unwrap().iter().any(|line| line.as_str().unwrap().ends_with("last"));
            if body["complete"] == true { break; }
            suffix = format!("&cursor={}", body["nextCursor"].as_str().unwrap());
        }
        assert!(found_last, "scan-budget continuation must reach a match beyond the first page");
        let response = search_with_retry(&router, search_url("")).await;
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["complete"], false, "a fresh stateless query must disclose unscanned bytes");
        assert!(body["nextCursor"].is_string());
        assert!(body["scannedBytes"].as_u64().unwrap() <= 4 * 1024 * 1024);
        // The same continuation contract applies when no rotation has ever happened.
        for hour in [10u32, 11, 12] {
            std::fs::remove_file(dir.path().join(format!("runtime.log.{}", local_suffix(hour))))
                .unwrap();
        }
        let response = search_with_retry(&router, search_url("")).await;
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["complete"], false);
        let suffix = format!("&cursor={}", body["nextCursor"].as_str().unwrap());
        let response = search_with_retry(&router, search_url(&suffix)).await;
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["complete"], true);
        assert!(body["lines"].as_array().unwrap().iter().any(|line| line.as_str().unwrap().ends_with("last")));
        // A full response page must stop at its result budget, without rescanning the same line.
        let mut output = std::fs::File::create(&path).unwrap();
        for index in 0..20 {
            writeln!(output, "2026-10-04T13:00:00+00:00 INFO call_id=call-abcdef {} item-{index}",
                "x".repeat(40000)).unwrap();
        }
        drop(output);
        let response = search_with_retry(&router, search_url("")).await;
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["files"].as_array().unwrap().len(), 1,
            "a result budget must end the page rather than rescan its unread line");
        let mut matches = body["lines"].as_array().unwrap().clone();
        let suffix = format!("&cursor={}", body["nextCursor"].as_str().unwrap());
        let response = search_with_retry(&router, search_url(&suffix)).await;
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["complete"], true);
        matches.extend(body["lines"].as_array().unwrap().iter().cloned());
        assert_eq!(matches.len(), 20, "response-byte continuation must neither omit nor duplicate matches");
        // All correlated IDs share one bounded file traversal; metacharacters remain literal.
        let mut ids: Vec<String> = (0..72).map(|index| format!("alias-{index}")).collect();
        ids[0] = "call-a".into(); ids[1] = "call-a-long".into();
        ids[2] = "call.+[literal]".into(); ids[71] = "call-final".into();
        let encoded_ids = urlencoding::encode(&serde_json::to_string(&ids).unwrap()).into_owned();
        let batch_url = format!("/settings/logs/search?node=local&start=2026-10-04T10%3A00%3A00Z&end=2026-10-04T13%3A01%3A00Z&callIds={encoded_ids}");
        let mut output = std::fs::File::create(&path).unwrap();
        for _ in 0..5000 { output.write_all(unrelated.as_bytes()).unwrap(); }
        output.write_all(b"2026-10-04T13:00:00Z INFO call_id=xcall-a excluded-prefix\n2026-10-04T13:00:00Z INFO call_id=other/call-a excluded-token\n2026-10-04T13:00:00Z INFO call_id=call-a-long long\n2026-10-04T13:00:00Z INFO call_id=call-a peer_id=call-a-long both\n2026-10-04T13:00:00Z INFO call_id=call.+[literal] literal\n2026-10-04T13:00:00Z INFO call_id=callXxLliteralZ excluded-regex\n2026-10-04T13:00:00Z INFO call_id=call-final final\n").unwrap();
        drop(output);
        let started = std::time::Instant::now();
        let mut scanned = 0;
        let mut response_bytes = 0;
        let mut matches = Vec::new();
        let mut suffix = String::new();
        let mut finished = false;
        for _ in 0..4 {
            let response = search_with_retry(&router, format!("{batch_url}{suffix}")).await;
            assert_eq!(response.status(), StatusCode::OK, "batch Call-IDs must enter the same public search API");
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            response_bytes += body.len();
            let body: JsonValue = serde_json::from_slice(&body).unwrap();
            let page_bytes = body["scannedBytes"].as_u64().unwrap();
            assert!(page_bytes <= 4 * 1024 * 1024);
            scanned += page_bytes;
            matches.extend(body["lines"].as_array().unwrap().iter().cloned());
            if body["complete"] == true { finished = true; break; }
            suffix = format!("&cursor={}", body["nextCursor"].as_str().unwrap());
        }
        assert!(finished);
        assert_eq!(matches.len(), 4, "full IDs must match literally, and each line appears only once");
        assert!(matches.iter().any(|line| line.as_str().unwrap().ends_with("literal")));
        assert!(scanned <= path.metadata().unwrap().len() + 64 * 1024,
            "72 IDs must not multiply physical file reads");
        println!("batch history: ids=72 scannedBytes={scanned} responseBytes={response_bytes} elapsedMs={}",
            started.elapsed().as_millis());
        let encoded = urlencoding::encode(&serde_json::to_string(&vec!["too-many"; 73]).unwrap()).into_owned();
        let response = search_with_retry(&router, batch_url.replace(&encoded_ids, &encoded)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        // Old closed periods cannot contain newer events under the writer's normal clock ordering.
        let first_old = chrono::NaiveDate::from_ymd_opt(2026, 7, 1).unwrap().and_hms_opt(0, 0, 0).unwrap();
        let mut old_paths = Vec::new();
        for hour in 0..1100 {
            let time = first_old + chrono::Duration::hours(hour);
            let old = dir.path().join(format!("runtime.log.{}", time.format("%Y-%m-%d-%H")));
            std::fs::write(&old, format!("{}+08:00 INFO call_id=old-call outside\n",
                time.format("%Y-%m-%dT%H:%M:%S"))).unwrap();
            old_paths.push(old);
        }
        let mut suffix = String::new();
        let mut finished = false;
        let mut returned = 0;
        for _ in 0..4 {
            let response = search_with_retry(&router, format!("{batch_url}{suffix}")).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let body: JsonValue = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["gaps"], json!([]),
                "irrelevant old archives must not consume candidate or directory limits");
            assert!(body["files"].as_array().unwrap().iter().all(|file| file["name"] == "runtime.log"),
                "older closed periods must not be read for a newer query");
            returned += body["lines"].as_array().unwrap().len();
            if body["complete"] == true { finished = true; break; }
            suffix = format!("&cursor={}", body["nextCursor"].as_str().unwrap());
        }
        assert!(finished, "1100 irrelevant archives must not prevent complete bounded search");
        assert_eq!(returned, 4);
        for old in old_paths { std::fs::remove_file(old).unwrap(); }
        // Candidate limits must preserve the active file after prioritizing relevant archives.
        for index in 0..33 {
            std::fs::write(dir.path().join(format!("runtime.log.2026-10-04-18.{index}")),
                "2026-10-04T10:00:00Z INFO unrelated\n").unwrap();
        }
        let mut suffix = String::new();
        let mut found_base = false;
        let mut saw_limit = false;
        for _ in 0..16 {
            let response = search_with_retry(&router, format!("{batch_url}{suffix}")).await;
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let body: JsonValue = serde_json::from_slice(&body).unwrap();
            found_base |= body["lines"].as_array().unwrap().iter().any(|line| line.as_str().unwrap().ends_with("final"));
            saw_limit |= body["gaps"].as_array().unwrap().iter().any(|gap| gap == "candidate_file_limit_exceeded");
            if let Some(cursor) = body["nextCursor"].as_str() { suffix = format!("&cursor={cursor}"); } else { break; }
        }
        assert!(found_base, "the bounded catalogue must include the base file");
        assert!(saw_limit, "omitted archives must remain an explicit evidence gap");
        for index in 0..33 {
            std::fs::remove_file(dir.path().join(format!("runtime.log.2026-10-04-18.{index}"))).unwrap();
        }
        for index in 0..1050 { std::fs::write(dir.path().join(format!("noise-{index}")), b"").unwrap(); }
        let mut suffix = String::new();
        let mut found_base = false;
        let mut saw_directory_gap = false;
        for _ in 0..4 {
            let response = search_with_retry(&router, format!("{batch_url}{suffix}")).await;
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let body: JsonValue = serde_json::from_slice(&body).unwrap();
            found_base |= body["lines"].as_array().unwrap().iter().any(|line| line.as_str().unwrap().ends_with("final"));
            saw_directory_gap |= body["gaps"].as_array().unwrap().iter().any(|gap| gap == "directory_enumeration_incomplete");
            if let Some(cursor) = body["nextCursor"].as_str() { suffix = format!("&cursor={cursor}"); } else { break; }
        }
        assert!(found_base, "a bounded directory scan must not hide its configured base file");
        assert!(!saw_directory_gap, "unrelated directory entries must not make collection partial");
        for index in 0..1050 { std::fs::remove_file(dir.path().join(format!("noise-{index}"))).unwrap(); }
        // Exercise cancellation with an actually queued blocking worker. The HTTP handler
        // must wait for its worker to exit before releasing the node's search slot.
        let queued_router = router.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all()
                .max_blocking_threads(1).build().unwrap();
            runtime.block_on(async move {
                let (release, blocked) = std::sync::mpsc::channel();
                let (ready, running) = std::sync::mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    ready.send(()).unwrap(); blocked.recv().unwrap();
                });
                running.recv().unwrap();
                let query_url = "/settings/logs/search?node=local&start=2026-10-04T10%3A00%3A00Z&end=2026-10-04T13%3A01%3A00Z&callIds=%5B%22call-abcdef%22%5D";
                let request = || axum::http::Request::builder().uri(query_url)
                    .body(axum::body::Body::empty()).unwrap();
                let pending = tokio::spawn(queued_router.clone().oneshot(request()));
                tokio::task::yield_now().await;
                let busy = queued_router.clone().oneshot(request()).await.unwrap();
                assert_eq!(busy.status(), StatusCode::TOO_MANY_REQUESTS);
                tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
                assert!(!pending.is_finished(), "timeout must not detach its still-queued worker");
                release.send(()).unwrap(); blocker.await.unwrap();
                let response = pending.await.unwrap().unwrap();
                assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY,
                    "the cancelled worker must stop before enumerating/reading logs");
                let response = queued_router.oneshot(request()).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK, "the stopped worker must release capacity");
            });
        }).join().unwrap();
        // Creating symlinks on Windows needs extra privileges, so this check runs on Unix only.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&path, dir.path().join("runtime.log.2026-10-04.1")).unwrap();
            let response = router.oneshot(request(search_url(""))).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "a discovered symlink must never be followed");
        }
    }

    #[tokio::test]
    async fn quality_settings_persist_reload_and_reject_invalid_values() {
        let _log_lock = crate::log_reload::test_lock();
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        let config = crate::config::Config { database_url: "sqlite::memory:".into(), ..Default::default() };
        std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
        let app = crate::app::AppStateBuilder::new().with_config(config)
            .with_config_metadata(Some(path.to_string_lossy().into_owned()), chrono::Utc::now())
            .with_skip_sip_bind().build().await.unwrap();
        let state = setup_state().await;
        state.set_app_state(Some(Arc::downgrade(&app)));
        let quality = json!({"enabled":true, "url":"ws://127.0.0.1:8095/v1/quality",
            "sides":"callee", "start_when":"early_media", "receive_timeout_secs":15, "headers":[["Authorization","Bearer example"]],
            "parameters":{"beep_enabled":true,"asr_languages":["en","id"]}});
        let response = update_proxy_settings(State(state.clone()), AuthRequired(superuser()),
            Json(serde_json::from_value(json!({"quality":quality})).unwrap())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let saved = crate::config::Config::load(path.to_str().unwrap()).unwrap();
        assert_eq!(serde_json::to_value(saved.proxy.quality.unwrap()).unwrap(), quality);
        assert_eq!(serde_json::to_value(app.sip_server().inner.proxy_config.load().quality.clone().unwrap()).unwrap(), quality);
        for invalid in [json!({"enabled":true,"url":"https://invalid"}),
            json!({"receive_timeout_secs":0}), json!({"headers":[["Bad Header","x"]]})] {
            let response = update_proxy_settings(State(state.clone()), AuthRequired(superuser()),
                Json(serde_json::from_value(json!({"quality":invalid})).unwrap())).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let saved = crate::config::Config::load(path.to_str().unwrap()).unwrap();
            assert_eq!(serde_json::to_value(saved.proxy.quality.unwrap()).unwrap(), quality);
        }
    }

    #[tokio::test]
    async fn platform_external_ip_modes_can_be_cleared() {
        let _log_lock = crate::log_reload::test_lock();
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        let config = crate::config::Config {
            database_url: "sqlite::memory:".into(),
            external_ip: Some("203.0.113.10".into()),
            sip_external_ip: Some("203.0.113.11".into()),
            ..Default::default()
        };
        std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
        let app = crate::app::AppStateBuilder::new()
            .with_config(config)
            .with_config_metadata(Some(path.to_string_lossy().into_owned()), chrono::Utc::now())
            .with_skip_sip_bind()
            .build().await.unwrap();
        let state = setup_state().await;
        state.set_app_state(Some(Arc::downgrade(&app)));

        // Omitted fields preserve existing values; explicit null clears them.
        for body in [
            json!({}),
            json!({"external_ip": null, "auto_external_ip": null,
                   "sip_external_ip": null, "auto_sip_external_ip": null}),
            json!({"external_ip": "203.0.113.10", "sip_external_ip": "203.0.113.11"}),
            json!({"external_ip": null, "auto_external_ip": "http://127.0.0.1:9/ip",
                   "sip_external_ip": null, "auto_sip_external_ip": "http://127.0.0.1:9/ip"}),
            json!({"external_ip": null, "auto_external_ip": null,
                   "sip_external_ip": null, "auto_sip_external_ip": null}),
        ] {
            let response = update_platform_settings(
                State(state.clone()), AuthRequired(superuser()),
                Json(serde_json::from_value(body.clone()).unwrap()),
            ).await;
            assert_eq!(response.status(), StatusCode::OK);
            let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            if body.as_object().unwrap().is_empty() {
                assert_eq!(saved["external_ip"].as_str(), Some("203.0.113.10"));
                assert_eq!(saved["sip_external_ip"].as_str(), Some("203.0.113.11"));
            }
            for key in ["external_ip", "auto_external_ip", "sip_external_ip", "auto_sip_external_ip"] {
                if let Some(expected) = body.get(key) {
                    assert_eq!(saved.get(key).and_then(toml::Value::as_str), expected.as_str(), "{key}");
                }
            }
        }
        app.token().cancel();
    }

    #[tokio::test]
    async fn update_platform_settings_validates_clears_and_reloads_log_level_and_trust_forward() {
        let (_log_guard, _layer) = crate::log_reload::TestLogFilterGuard::install(
            crate::log_reload::LevelSpec::configured(None),
            None,
        );
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rustpbx.toml");
        std::fs::write(&path, "[proxy]\naddr = \"0.0.0.0\"\n").unwrap();
        let app = crate::app::AppStateBuilder::new()
            .with_config(crate::config::Config {
                database_url: "sqlite::memory:".into(),
                ..Default::default()
            })
            .with_config_metadata(Some(path.to_string_lossy().into_owned()), chrono::Utc::now())
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let state = setup_state().await;
        state.set_app_state(Some(Arc::downgrade(&app)));

        // 1. Invalid log_level is rejected before writing to disk.
        let resp = update_platform_settings(
            State(state.clone()),
            AuthRequired(superuser()),
            Json(serde_json::from_value(json!({"log_level": "info,bad["})).unwrap()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(!disk.contains("bad["), "{disk}");

        // 2. Setting log_level and trust_forward_headers applies immediately.
        let resp = update_platform_settings(
            State(state.clone()),
            AuthRequired(superuser()),
            Json(
                serde_json::from_value(json!({
                    "log_level": "debug",
                    "trust_forward_headers": true,
                }))
                .unwrap(),
            ),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(crate::log_reload::status().active, "debug");
        assert!(crate::handler::middleware::clientaddr::forwarded_headers_trusted());

        // 3. Explicit null clears log_level from the file and resets the live filter to "info".
        let resp = update_platform_settings(
            State(state.clone()),
            AuthRequired(superuser()),
            Json(serde_json::from_value(json!({"log_level": null})).unwrap()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved.get("log_level").is_none(), "{saved}");
        assert_eq!(crate::log_reload::status().active, "info");

        // 4. An unrelated platform save preserves an active temporary diagnostic level.
        crate::log_reload::apply_temporary_log_level(
            "trace",
            std::time::Duration::from_secs(300),
        )
        .unwrap();
        let resp = update_platform_settings(
            State(state.clone()),
            AuthRequired(superuser()),
            Json(serde_json::from_value(json!({"external_ip": "203.0.113.5"})).unwrap()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(crate::log_reload::temporary_level_active());
        assert_eq!(crate::log_reload::status().active, "trace");

        app.token().cancel();
    }

    /// `PATCH /settings/config/storage` with `recording_policy.scopes`:
    /// an invalid scope name is rejected before touching the file; a valid
    /// save lands in `[recording.scopes]` and hot-applies; a payload without
    /// `scopes` leaves the table untouched.
    #[tokio::test]
    async fn storage_settings_manage_recording_scopes() {
        let _log_lock = crate::log_reload::test_lock();
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rustpbx.toml");
        std::fs::write(&path, "[proxy]\naddr = \"0.0.0.0\"\n").unwrap();
        let app = crate::app::AppStateBuilder::new()
            .with_config(crate::config::Config {
                database_url: "sqlite::memory:".into(),
                ..Default::default()
            })
            .with_config_metadata(Some(path.to_string_lossy().into_owned()), chrono::Utc::now())
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let state = setup_state().await;
        state.set_app_state(Some(Arc::downgrade(&app)));

        let save = |body: serde_json::Value| {
            let state = state.clone();
            async move {
                update_storage_settings(
                    State(state),
                    AuthRequired(superuser()),
                    Json(serde_json::from_value(body).unwrap()),
                )
                .await
            }
        };

        // 1. Invalid scope name: 422, nothing written.
        let resp = save(json!({"recording_policy": {"scopes": {"Agent-Leg": true}}}))
            .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("scopes"));

        // 2. Valid save lands in the file and hot-applies to the live slot.
        let resp = save(json!({"recording_policy": {
            "enabled": true, "auto_start": true, "type": "local",
            "scopes": {"whole_call": false, "agent_leg": true}
        }}))
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "{:?}", resp.status());
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("[recording.scopes]"), "{saved}");
        let live = app.sip_server().inner.base_recording_policy().expect("policy live");
        assert_eq!(live.scopes.get("whole_call"), Some(&false));
        assert_eq!(live.scopes.get("agent_leg"), Some(&true));

        // 3. A later save without `scopes` keeps the table (operator/addon
        //    scopes are never dropped by an unrelated edit).
        let resp = save(json!({"recording_policy": {"enabled": true, "auto_start": false, "type": "local"}}))
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let live = app.sip_server().inner.base_recording_policy().unwrap();
        assert_eq!(live.scopes.get("agent_leg"), Some(&true));
        assert_eq!(live.auto_start, Some(false));

        // 4. An explicit empty map clears the table.
        let resp = save(json!({"recording_policy": {"enabled": false, "type": "local", "scopes": {}}}))
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let live = app.sip_server().inner.base_recording_policy().unwrap();
        assert!(live.scopes.is_empty());

        app.token().cancel();
    }

    #[tokio::test]
    async fn list_roles_returns_seeded_roles() {
        let state = setup_state().await;
        let user = superuser();
        let response = list_roles(State(state), AuthRequired(user)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("parse json");
        let items = parsed["items"].as_array().expect("items");
        assert_eq!(items.len(), rbac::SYSTEM_ROLES.len());
    }

    #[tokio::test]
    async fn create_and_delete_custom_role() {
        let state = setup_state().await;
        let user = superuser();

        let payload = RolePayload {
            name: "test_custom".into(),
            description: Some("Test role".into()),
            permissions: vec![PermissionEntry {
                resource: "extensions".into(),
                action: "read".into(),
            }],
        };
        let create_resp = create_role(
            State(state.clone()),
            AuthRequired(user.clone()),
            Json(payload),
        )
        .await;
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(create_resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("parse json");
        let role_id = parsed["id"].as_i64().expect("role id");

        let del_resp =
            delete_role_handler(AxumPath(role_id), State(state.clone()), AuthRequired(user)).await;
        assert_eq!(del_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn cannot_delete_system_role() {
        let state = setup_state().await;
        let user = superuser();
        let roles = rbac::Entity::find()
            .all(state.db())
            .await
            .expect("query roles");
        let system_role = roles.first().expect("at least one role");
        let resp =
            delete_role_handler(AxumPath(system_role.id), State(state), AuthRequired(user)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn assign_and_fetch_user_roles() {
        let state = setup_state().await;
        let user = superuser();
        let roles = rbac::Entity::find()
            .all(state.db())
            .await
            .expect("query roles");
        let viewer = roles.iter().find(|r| r.name == "viewer").expect("viewer");

        let assign_resp = assign_user_roles(
            AxumPath(42i64),
            State(state.clone()),
            AuthRequired(user.clone()),
            Json(AssignRolesPayload {
                role_ids: vec![viewer.id],
            }),
        )
        .await;
        assert_eq!(assign_resp.status(), StatusCode::OK);

        let fetch_resp = get_user_roles(AxumPath(42i64), State(state), AuthRequired(user)).await;
        assert_eq!(fetch_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(fetch_resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("parse json");
        let items = parsed["items"].as_array().expect("items");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "viewer");
    }

    #[tokio::test]
    async fn user_listing_reports_mfa_and_reset_clears_it() {
        let state = setup_state().await;
        let admin = superuser();
        state
            .create_user("mfa-target@rustpbx.com", "mfatarget", "password123")
            .await
            .expect("seed target user");
        let target = state
            .find_user_by_email("mfa-target@rustpbx.com")
            .await
            .expect("lookup target")
            .expect("target exists");

        let secret = totp_rs::Secret::generate_secret().to_encoded().to_string();
        let code = {
            use totp_rs::{Algorithm, Secret, TOTP};
            let bytes = Secret::Encoded(secret.clone()).to_bytes().expect("bytes");
            let totp = TOTP::new(
                Algorithm::SHA1,
                6,
                1,
                30,
                bytes,
                Some(crate::config::BRAND_NAME.to_string()),
                target.email.clone(),
            )
            .expect("totp");
            totp.generate_current().expect("code")
        };
        state
            .enable_mfa(&target, &secret, &code)
            .await
            .expect("enable mfa");

        let query_resp = query_users(
            State(state.clone()),
            AuthRequired(admin.clone()),
            Json(forms::ListQuery::<QueryUserFilters>::default()),
        )
        .await;
        assert_eq!(query_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(query_resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("parse json");
        let items = parsed["items"].as_array().expect("items");
        let row = items
            .iter()
            .find(|item| item["username"] == "mfatarget")
            .expect("target row");
        assert_eq!(row["mfa_enabled"], true);

        let detail_resp =
            get_user(AxumPath(target.id), State(state.clone()), AuthRequired(admin.clone())).await;
        assert_eq!(detail_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(detail_resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("parse json");
        assert_eq!(parsed["mfa_enabled"], true);

        let reset_resp =
            reset_user_mfa(AxumPath(target.id), State(state.clone()), AuthRequired(admin)).await;
        assert_eq!(reset_resp.status(), StatusCode::OK);

        let reloaded = state
            .find_user_by_email("mfa-target@rustpbx.com")
            .await
            .expect("reload target")
            .expect("target exists");
        assert!(!reloaded.mfa_enabled);
        assert!(reloaded.mfa_secret.is_none());
    }

    fn anonymous_s3_callrecord_config() -> CallRecordConfig {
        CallRecordConfig {
            channel_capacity: 2048,
            batch_size: 4,
            track_queue_latency: false,
            fallback_replay_interval_secs: 0,
            fallback_replay_batch: 1,
            fallback_dir: None,
            storage: CallRecordStorageConfig::S3 {
                vendor: crate::storage::S3Vendor::Minio,
                bucket: "public".into(),
                region: "us-east-1".into(),
                access_key: None,
                secret_key: None,
                endpoint: Some("http://127.0.0.1:9000".into()),
                root: "cdr".into(),
                with_media: None,
                keep_media_copy: None,
            },
        }
    }

    #[test]
    fn s3_profile_without_credentials_renders_empty_masked_keys() {
        let mut config = crate::config::Config::default();
        config.callrecord = Some(anonymous_s3_callrecord_config());

        let (storage, profiles) = build_storage_profiles(&config);

        assert_eq!(storage["mode"], "s3");
        let profile = profiles
            .iter()
            .find(|profile| profile["id"] == "callrecord-s3")
            .expect("s3 profile");
        assert_eq!(profile["config"]["access_key"], "");
        assert_eq!(profile["config"]["secret_key"], "");
    }

    #[test]
    fn callrecord_s3_payload_omits_blank_credentials() {
        let payload = CallRecordStoragePayload::S3 {
            vendor: "minio".into(),
            bucket: "public".into(),
            region: "us-east-1".into(),
            access_key: None,
            secret_key: None,
            endpoint: Some("http://127.0.0.1:9000".into()),
            root: Some("cdr".into()),
            with_media: None,
            keep_media_copy: None,
        };
        let item = serialize_to_item(&payload, "callrecord").expect("serialize");
        let text = item.to_string();
        assert!(!text.contains("access_key"), "unexpected credentials: {text}");
        assert!(!text.contains("secret_key"), "unexpected credentials: {text}");
    }

    #[test]
    fn missing_callrecord_profile_reports_default_database() {
        let mut config = crate::config::Config::default();
        config.callrecord = None;

        let (storage, profiles) = build_storage_profiles(&config);

        assert_eq!(storage["mode"], "database");
        assert_eq!(storage["active_profile"], "callrecord-database");
        let profile = profiles
            .iter()
            .find(|profile| profile["id"] == "callrecord-database")
            .expect("default database profile");
        assert_eq!(profile["config"]["type"], "database");
        assert_eq!(profile["config"]["table_name"], "rustpbx_call_records");
    }

    #[test]
    fn console_save_preserves_unmanaged_recording_keys() {
        // A console save replaces the whole `[recording]` table with the
        // payload's projection. Operator-managed keys the payload does not
        // model (retry tuning, HTTP upload fields, subdir, …) must be
        // carried over instead of being silently dropped.
        let mut doc: DocumentMut = r#"
[recording]
enabled = true
path = "./rec"
retry_interval_secs = 30
subdir = "daily"
"#
        .parse()
        .expect("parse doc");

        let payload = RecordingPolicyPayload {
            enabled: Some(true),
            directions: None,
            caller_allow: None,
            caller_deny: None,
            callee_allow: None,
            callee_deny: None,
            auto_start: Some(true),
            auto_start_at: None,
            filename_pattern: None,
            samplerate: None,
            ptime: None,
            path: Some(Some("./new-rec".into())),
            format: None,
            force_file: None,
            recording_type: None,
            signed_url_expiry_secs: None,
            record_ringing: Some(true),
            vendor: Some("aws".into()),
            bucket: Some("default-recordings".into()),
            region: None,
            access_key: None,
            secret_key: None,
            endpoint: None,
            root: None,
            sources: Some(HashMap::from([(
                "ringing".to_string(),
                RecordingSourceTargetPayload {
                    vendor: None,
                    bucket: "test2".to_string(),
                    region: None,
                    access_key: None,
                    secret_key: None,
                    endpoint: None,
                    root: None,
                },
            )])),
            scopes: None,
        };
        let mut item = serialize_to_item(&payload, "recording_policy").expect("serialize");
        preserve_unmanaged_recording_keys(&doc, &mut item);
        doc["recording"] = item;

        let recording = &doc["recording"];
        // Payload-managed fields take their new values.
        assert_eq!(
            recording["path"].as_str(),
            Some("./new-rec"),
            "payload value wins"
        );
        assert_eq!(recording["auto_start"].as_bool(), Some(true));
        assert_eq!(recording["record_ringing"].as_bool(), Some(true));
        assert_eq!(recording["bucket"].as_str(), Some("default-recordings"));
        assert_eq!(recording["vendor"].as_str(), Some("aws"));
        assert_eq!(
            recording["sources"]["ringing"]["bucket"].as_str(),
            Some("test2")
        );
        // Operator-managed keys survive the wholesale replacement.
        assert_eq!(recording["retry_interval_secs"].as_integer(), Some(30));
        assert_eq!(recording["subdir"].as_str(), Some("daily"));
    }

    #[test]
    fn scope_key_shape() {
        for ok in ["whole_call", "agent_leg", "extension_to_extension", "x7", "a_1_b"] {
            assert!(valid_recording_scope_key(ok), "{ok}");
        }
        for bad in ["", "Whole_Call", "9lives", "agent-leg", "agent leg", "scope.name", "你好"] {
            assert!(!valid_recording_scope_key(bad), "{bad:?}");
        }
    }

    /// `[recording.scopes]` is payload-managed only when the payload carries
    /// it: `Some(map)` writes the table (an empty map clears it), `None`
    /// preserves whatever the operator configured — including addon scopes
    /// the console never renders.
    #[tokio::test]
    async fn console_save_manages_recording_scopes_only_when_sent() {
        let doc_with_scopes = || -> DocumentMut {
            r#"
[proxy]
addr = "0.0.0.0"

[recording]
enabled = true
path = "./rec"

[recording.scopes]
whole_call = false
agent_leg = true
vendor_scope = true
"#
            .parse()
            .expect("parse doc")
        };
        let base = RecordingPolicyPayload {
            enabled: Some(true),
            path: Some(Some("./rec".into())),
            ..Default::default()
        };

        // 1) Payload without `scopes` keeps the existing table verbatim.
        let mut doc = doc_with_scopes();
        let mut item = serialize_to_item(&base, "recording_policy").expect("serialize");
        preserve_unmanaged_recording_keys(&doc, &mut item);
        doc["recording"] = item;
        let scopes = &doc["recording"]["scopes"];
        assert_eq!(scopes["whole_call"].as_bool(), Some(false));
        assert_eq!(scopes["agent_leg"].as_bool(), Some(true));
        assert_eq!(scopes["vendor_scope"].as_bool(), Some(true), "addon scope survives");

        // 2) Payload with `scopes` replaces the table with exactly its map.
        let mut doc = doc_with_scopes();
        let payload = RecordingPolicyPayload {
            scopes: Some(HashMap::from([
                ("whole_call".to_string(), true),
                ("three_way".to_string(), false),
            ])),
            ..Default::default()
        };
        let mut item = serialize_to_item(&payload, "recording_policy").expect("serialize");
        preserve_unmanaged_recording_keys(&doc, &mut item);
        doc["recording"] = item;
        let scopes = &doc["recording"]["scopes"];
        assert_eq!(scopes["whole_call"].as_bool(), Some(true));
        assert_eq!(scopes["three_way"].as_bool(), Some(false));
        assert!(scopes.get("agent_leg").is_none(), "map is authoritative when sent");
        assert!(scopes.get("vendor_scope").is_none());

        // 3) An explicit empty map clears the table.
        let mut doc = doc_with_scopes();
        let payload = RecordingPolicyPayload {
            scopes: Some(HashMap::new()),
            ..Default::default()
        };
        let mut item = serialize_to_item(&payload, "recording_policy").expect("serialize");
        preserve_unmanaged_recording_keys(&doc, &mut item);
        doc["recording"] = item;
        assert!(
            doc["recording"].get("scopes").is_none()
                || doc["recording"]["scopes"].as_table().is_some_and(|t| t.is_empty()),
            "{doc}"
        );
        // The cleared document still parses as a configuration.
        let text = doc.to_string();
        if let Err(resp) = parse_config_from_str(&text) {
            let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            panic!("cleared document must parse: {text} ({})", String::from_utf8_lossy(&body));
        }
    }


    #[test]
    fn console_save_without_prior_table_starts_clean() {
        // No existing `[recording]` table (first save): nothing to preserve.
        let doc: DocumentMut = "".parse().expect("empty doc");
        let payload = RecordingPolicyPayload {
            enabled: Some(false),
            directions: None,
            caller_allow: None,
            caller_deny: None,
            callee_allow: None,
            callee_deny: None,
            auto_start: None,
            auto_start_at: None,
            filename_pattern: None,
            samplerate: None,
            ptime: None,
            path: None,
            format: None,
            force_file: None,
            recording_type: None,
            signed_url_expiry_secs: None,
            record_ringing: None,
            vendor: None,
            bucket: None,
            region: None,
            access_key: None,
            secret_key: None,
            endpoint: None,
            root: None,
            sources: None,
            scopes: None,
        };
        let mut item = serialize_to_item(&payload, "recording_policy").expect("serialize");
        preserve_unmanaged_recording_keys(&doc, &mut item);
        assert!(item.is_table());
    }

    #[test]
    fn console_save_sources_replace_and_clear() {
        // Sources are payload-managed: rows present in the payload replace
        // the previous table; omitting the key clears all overrides.
        let mut doc: DocumentMut = r#"
[recording.sources.agent]
bucket = "isc_sr"
endpoint = "https://v2-isc.example.com"
"#
        .parse()
        .expect("parse doc");

        let empty = || RecordingPolicyPayload {
            enabled: Some(true),
            directions: None,
            caller_allow: None,
            caller_deny: None,
            callee_allow: None,
            callee_deny: None,
            auto_start: None,
            auto_start_at: None,
            filename_pattern: None,
            samplerate: None,
            ptime: None,
            path: None,
            format: None,
            force_file: None,
            recording_type: None,
            signed_url_expiry_secs: None,
            record_ringing: None,
            vendor: None,
            bucket: None,
            region: None,
            access_key: None,
            secret_key: None,
            endpoint: None,
            root: None,
            sources: None,
            scopes: None,
        };

        // Omitting sources → the override table is removed.
        let mut item = serialize_to_item(&empty(), "recording_policy").expect("serialize");
        preserve_unmanaged_recording_keys(&doc, &mut item);
        doc["recording"] = item;
        assert!(
            doc["recording"].get("sources").is_none(),
            "omitting sources must clear per-source overrides"
        );

        // Saving a sources map writes the sub-tables.
        let mut payload = empty();
        payload.sources = Some(HashMap::from([(
            "agent".to_string(),
            RecordingSourceTargetPayload {
                vendor: Some("aliyun".to_string()),
                bucket: "isc_sr".to_string(),
                region: None,
                access_key: Some("a2".to_string()),
                secret_key: Some("s2".to_string()),
                endpoint: Some("https://v2-isc.example.com".to_string()),
                root: Some("agent".to_string()),
            },
        )]));
        let mut item = serialize_to_item(&payload, "recording_policy").expect("serialize");
        preserve_unmanaged_recording_keys(&doc, &mut item);
        doc["recording"] = item;
        assert_eq!(
            doc["recording"]["sources"]["agent"]["bucket"].as_str(),
            Some("isc_sr")
        );
        assert_eq!(
            doc["recording"]["sources"]["agent"]["vendor"].as_str(),
            Some("aliyun")
        );
        assert_eq!(
            doc["recording"]["sources"]["agent"]["root"].as_str(),
            Some("agent")
        );
    }
    #[tokio::test]
    async fn security_ban_settings_are_default_on_hot_applied_and_validated() {
        let _log_lock = crate::log_reload::test_lock();
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        let config = crate::config::Config {
            database_url: "sqlite::memory:".into(),
            ..Default::default()
        };
        std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
        let app = crate::app::AppStateBuilder::new()
            .with_config(config)
            .with_config_metadata(Some(path.to_string_lossy().into_owned()), chrono::Utc::now())
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let store = app
            .sip_server()
            .inner
            .bans
            .clone()
            .expect("ban store must be enabled without [security]");
        assert!(store.is_enabled());
        assert_eq!(store.config_snapshot().max_failures, 5);
        let state = setup_state().await;
        state.set_app_state(Some(Arc::downgrade(&app)));

        let payload: SecuritySettingsPayload = serde_json::from_value(json!({
            "bans_enabled": true,
            "ban_max_failures": 2,
            "ban_window_secs": 120,
            "ban_durations_secs": "60, 120",
            "protected_cidrs": "10.0.0.0/8\n192.168.0.0/16",
            "challenge_settle_secs": 3,
            "reconcile_interval_secs": 0,
            "alerts_webhook_url": "https://hooks.example.com/security"
        }))
        .unwrap();
        let response = update_security_settings(
            State(state.clone()),
            AuthRequired(superuser()),
            Json(payload),
        )
        .await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "security save failed: {}",
            String::from_utf8_lossy(&body)
        );
        let saved = crate::config::Config::load(path.to_str().unwrap()).unwrap();
        let sec = saved.security.expect("security section written");
        assert_eq!(sec.bans.max_failures, 2);
        assert_eq!(sec.bans.window_secs, 120);
        assert_eq!(sec.bans.ban_durations_secs, vec![60, 120]);
        assert_eq!(sec.bans.challenge_settle_secs, 3);
        assert_eq!(sec.bans.reconcile_interval_secs, 0);
        assert_eq!(
            sec.bans.protected_cidrs,
            vec!["10.0.0.0/8".to_string(), "192.168.0.0/16".to_string()]
        );
        assert_eq!(
            sec.alerts.webhook_url.as_deref(),
            Some("https://hooks.example.com/security")
        );
        assert_eq!(store.config_snapshot().max_failures, 2);
        assert_eq!(store.config_snapshot().challenge_settle_secs, 3);
        assert_eq!(
            store.webhook_url_snapshot().as_deref(),
            Some("https://hooks.example.com/security")
        );

        // Hot disable immediately stops enforcement (existing ban rows kept).
        let target: std::net::IpAddr = "203.0.113.77".parse().unwrap();
        store.record_auth_failure(target, "u", "INVITE").await;
        store.record_auth_failure(target, "u", "INVITE").await;
        assert!(store.is_banned(&target));
        let disable_payload: SecuritySettingsPayload =
            serde_json::from_value(json!({"bans_enabled": false})).unwrap();
        let response = update_security_settings(
            State(state.clone()),
            AuthRequired(superuser()),
            Json(disable_payload),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!store.is_enabled());
        assert!(!store.is_banned(&target));
        let saved = crate::config::Config::load(path.to_str().unwrap()).unwrap();
        assert!(!saved.security.unwrap().bans.enabled);

        // Invalid settings are rejected without touching disk or live state.
        let invalid_payload: SecuritySettingsPayload =
            serde_json::from_value(json!({"ban_max_failures": 0})).unwrap();
        let response = update_security_settings(
            State(state.clone()),
            AuthRequired(superuser()),
            Json(invalid_payload),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let saved = crate::config::Config::load(path.to_str().unwrap()).unwrap();
        assert_eq!(saved.security.unwrap().bans.max_failures, 2);
        assert_eq!(store.config_snapshot().max_failures, 2);

        // Clearing the webhook leaves it unset on disk and live.
        let clear_payload: SecuritySettingsPayload =
            serde_json::from_value(json!({"alerts_webhook_url": null})).unwrap();
        let response = update_security_settings(
            State(state.clone()),
            AuthRequired(superuser()),
            Json(clear_payload),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(store.webhook_url_snapshot().is_none());
        let saved = crate::config::Config::load(path.to_str().unwrap()).unwrap();
        assert!(saved.security.unwrap().alerts.webhook_url.is_none());
    }

}
