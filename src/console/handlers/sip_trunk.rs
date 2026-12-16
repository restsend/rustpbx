use super::bad_request;
use crate::{
    console::config_helpers::{find_or_404, internal_error},
    console::handlers::forms::{self, ListQuery, SipTrunkForm},
    console::handlers::sip_trunk_tenants,
    console::{ConsoleState, ReloadTarget, middleware::AuthRequired},
    models::routing::{Entity as RoutingEntity, Model as RoutingModel},
    models::sip_trunk::{
        ActiveModel as SipTrunkActiveModel, Column as SipTrunkColumn, Entity as SipTrunkEntity,
        SipTransport, SipTrunkDirection, SipTrunkStatus,
    },
    proxy::routing::{ConfigOrigin, RetryPolicy},
};
use axum::{
    Json, Router,
    extract::{Path as AxumPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, put},
};
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Order;
use sea_orm::{
    ActiveModelTrait, ActiveValue, ActiveValue::Set, ColumnTrait, Condition, EntityTrait, Iterable,
    PaginatorTrait, QueryFilter, QueryOrder,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tracing::warn;

#[derive(Debug, Clone, Default, Deserialize)]
struct QuerySipTrunkFilters {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    status: Option<SipTrunkStatus>,
    #[serde(default)]
    direction: Option<SipTrunkDirection>,
    #[serde(default)]
    transport: Option<SipTransport>,
    #[serde(default)]
    only_active: Option<bool>,
}

pub fn urls() -> Router<Arc<ConsoleState>> {
    Router::new()
        .route(
            "/sip-trunk",
            get(page_sip_trunks)
                .put(create_sip_trunk)
                .post(query_sip_trunks),
        )
        .route("/sip-trunk/new", get(page_sip_trunk_create))
        .route(
            "/sip-trunk/{id}",
            get(page_sip_trunk_detail)
                .patch(update_sip_trunk)
                .delete(delete_sip_trunk),
        )
        .route("/sip-trunk/{id}/dependencies", get(trunk_dependencies))
}

pub fn api_urls() -> Router<Arc<ConsoleState>> {
    Router::new()
        .route("/sip-trunk", put(create_sip_trunk).post(query_sip_trunks))
        .route(
            "/sip-trunk/{id}",
            patch(update_sip_trunk).delete(delete_sip_trunk),
        )
        .route(
            "/sip-trunk/{id}/auth-password",
            get(reveal_sip_trunk_auth_password),
        )
        .route("/sip-trunk/{id}/dependencies", get(trunk_dependencies))
}

/// Reveal the stored auth password for one trunk (`trunks:read` required).
/// Passwords are no longer embedded in list/detail page payloads.
async fn reveal_sip_trunk_auth_password(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "trunks", "read").await {
        return resp;
    }
    match SipTrunkEntity::find_by_id(id).one(state.db()).await {
        Ok(Some(model)) => Json(json!({
            "id": model.id,
            "auth_password": model.auth_password,
        }))
        .into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "SIP trunk not found"})),
        )
            .into_response(),
        Err(err) => {
            warn!("failed to load sip trunk {} for password reveal: {}", id, err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to load SIP trunk: {}", err)})),
            )
                .into_response()
        }
    }
}

async fn page_sip_trunks(
    State(state): State<Arc<ConsoleState>>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "trunks", "read").await {
        return resp;
    }
    let (filters, _) = build_filters_payload(&state).await;
    let current_user = state.build_current_user_ctx(&user).await;
    let has_file_trunks = state
        .app_state()
        .map(|app| {
            app.sip_server()
                .inner
                .data_context
                .trunks_snapshot()
                .values()
                .any(|t| matches!(t.origin, ConfigOrigin::File(_)))
        })
        .unwrap_or(false);
    let ami_endpoint = state
        .config()
        .proxy
        .ami_path
        .clone()
        .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());
    let is_cluster = state
        .app_state()
        .map(|app| app.is_cluster())
        .unwrap_or(false);
    state.render_with_headers(
        "console/sip_trunk.html",
        json!({
            "nav_active": "sip-trunk",
            "filters": filters,
            "create_url": state.url_for("/sip-trunk/new"),
            "current_user": current_user,
            "has_file_trunks": has_file_trunks,
            "ami_endpoint": ami_endpoint,
            "is_cluster": is_cluster,
        }),
        &headers,
    )
}

async fn page_sip_trunk_create(
    State(state): State<Arc<ConsoleState>>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "trunks", "write").await {
        return resp;
    }
    let (filters, tenants) = build_filters_payload(&state).await;
    let current_user = state.build_current_user_ctx(&user).await;
    let ami_endpoint = state
        .config()
        .proxy
        .ami_path
        .clone()
        .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());
    state.render_with_headers(
        "console/sip_trunk_detail.html",
        json!({
            "nav_active": "sip-trunk",
            "filters": filters,
            "tenants": tenants,
            "mode": "create",
            "create_url": state.api_url_for("/sip-trunk"),
            "current_user": current_user,
            "ami_endpoint": ami_endpoint,
            "network_profiles": network_profiles_payload(&state),
        }),
        &headers,
    )
}

async fn page_sip_trunk_detail(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
) -> Response {
    // Detail pages embed the full record — gate them with the list permission.
    if let Err(resp) = state.require_permission(&user, "trunks", "read").await {
        return resp;
    }
    let db = state.db();
    let (filters, tenants) = build_filters_payload(&state).await;

    let result = SipTrunkEntity::find_by_id(id).one(db).await;

    let tenant_id = sip_trunk_tenants::get_trunk_tenant_id(&state, id).await;
    if let Some(tid) = tenant_id {
        warn!("Found tenant link for trunk {}: tenant_id={}", id, tid);
    }

    let current_user = state.build_current_user_ctx(&user).await;

    match result {
        Ok(Some(model)) => {
            let mut model_json = serde_json::to_value(&model).unwrap_or(json!({}));

            if let (Some(tid), Some(obj)) = (tenant_id, model_json.as_object_mut()) {
                obj.insert("tenant_id".to_string(), json!(tid));
            }

            // Security: never embed the trunk auth password in the page
            // payload; the UI fetches it on demand via the reveal API.
            if let Some(obj) = model_json.as_object_mut() {
                obj.insert("auth_password".to_string(), serde_json::Value::Null);
            }

            let ami_endpoint = state
                .config()
                .proxy
                .ami_path
                .clone()
                .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());
            state.render_with_headers(
                "console/sip_trunk_detail.html",
                json!({
                    "nav_active": "sip-trunk",
                    "model": model_json,
                    "filters": filters,
                    "tenants": tenants,
                    "mode": "edit",
                    "update_url": state.api_url_for(&format!("/sip-trunk/{id}")),
                    "current_user": current_user,
                    "ami_endpoint": ami_endpoint,
                    "network_profiles": network_profiles_payload(&state),
                }),
                &headers,
            )
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "SIP trunk not found"})),
        )
            .into_response(),
        Err(err) => {
            warn!("failed to load sip trunk {}: {}", id, err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to load SIP trunk: {}", err)})),
            )
                .into_response()
        }
    }
}

async fn create_sip_trunk(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(form): Json<SipTrunkForm>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "trunks", "write").await {
        return resp;
    }
    let db = state.db();
    let now = Utc::now();
    let mut active = SipTrunkActiveModel {
        ..Default::default()
    };

    let mut form = form;
    if let Err(response) = encipher_trunk_form_credentials(&state, &mut form).await {
        return response;
    }
    if let Err(response) = apply_form_to_active_model(&mut active, &form, now, false) {
        return response;
    }

    match active.insert(db).await {
        Ok(model) => {
            if let Err(err) = sip_trunk_tenants::handle_tenant_update(
                &state,
                model.id,
                form.tenant_id,
                form.clear_tenant.unwrap_or(false),
            )
            .await
            {
                warn!(
                    "failed to update tenant link for trunk {}: {}",
                    model.id, err
                );
            }

            state.mark_pending_reload(ReloadTarget::Trunks);
            Json(json!({"status": "ok", "id": model.id})).into_response()
        }
        Err(err) => {
            warn!("failed to create sip trunk: {}", err);
            internal_error(format!("Failed to create SIP trunk: {}", err))
        }
    }
}

async fn update_sip_trunk(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(form): Json<SipTrunkForm>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "trunks", "write").await {
        return resp;
    }
    let db = state.db();
    let model = find_or_404!(SipTrunkEntity, id, db, "SIP trunk");

    let mut active: SipTrunkActiveModel = model.into();
    let now = Utc::now();
    let mut form = form;
    if let Err(response) = encipher_trunk_form_credentials(&state, &mut form).await {
        return response;
    }
    if let Err(response) = apply_form_to_active_model(&mut active, &form, now, true) {
        return response;
    }

    match active.update(db).await {
        Ok(model) => {
            if let Err(err) = sip_trunk_tenants::handle_tenant_update(
                &state,
                model.id,
                form.tenant_id,
                form.clear_tenant.unwrap_or(false),
            )
            .await
            {
                warn!(
                    "failed to update tenant link for trunk {}: {}",
                    model.id, err
                );
            }

            state.mark_pending_reload(ReloadTarget::Trunks);
            Json(json!({"status": "ok"})).into_response()
        }
        Err(err) => {
            warn!("failed to update sip trunk {}: {}", id, err);
            internal_error(format!("Failed to update SIP trunk: {}", err))
        }
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TrunkRouteRef {
    id: i64,
    name: String,
    role: String,
}

async fn trunk_dependencies(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_): AuthRequired,
) -> Response {
    let db = state.db();

    let trunk = find_or_404!(SipTrunkEntity, id, db, "SIP trunk");

    let trunk_name = trunk.name.clone();

    let all_routes: Vec<RoutingModel> = match RoutingEntity::find().all(db).await {
        Ok(routes) => routes,
        Err(err) => {
            warn!("failed to load routes for trunk dependency check: {}", err);
            return internal_error(format!("Failed to check dependencies: {}", err));
        }
    };

    let mut refs: Vec<TrunkRouteRef> = Vec::new();

    for route in &all_routes {
        if route.source_trunk_id == Some(id) {
            refs.push(TrunkRouteRef {
                id: route.id,
                name: route.name.clone(),
                role: "source".into(),
            });
        }
        if route.default_trunk_id == Some(id) {
            refs.push(TrunkRouteRef {
                id: route.id,
                name: route.name.clone(),
                role: "default".into(),
            });
        }
        if let Some(target_json) = &route.target_trunks {
            if let Some(arr) = target_json.as_array() {
                for entry in arr {
                    if entry.get("name").and_then(|v| v.as_str()) == Some(&trunk_name) {
                        refs.push(TrunkRouteRef {
                            id: route.id,
                            name: route.name.clone(),
                            role: "target".into(),
                        });
                        break;
                    }
                }
            }
        }
    }

    let mut seen = std::collections::HashSet::new();
    refs.sort_by(|a, b| a.id.cmp(&b.id));
    refs.retain(|r| seen.insert((r.id, r.role.clone())));

    Json(json!({
        "trunk_id": id,
        "trunk_name": trunk_name,
        "routes": refs,
    }))
    .into_response()
}

async fn delete_sip_trunk(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "trunks", "write").await {
        return resp;
    }
    let db = state.db();
    let model = find_or_404!(SipTrunkEntity, id, db, "SIP trunk");

    let active: SipTrunkActiveModel = model.into();
    match active.delete(db).await {
        Ok(_) => {
            state.mark_pending_reload(ReloadTarget::Trunks);
            Json(json!({"status": "ok"})).into_response()
        }
        Err(err) => {
            warn!("failed to delete sip trunk {}: {}", id, err);
            internal_error(format!("Failed to delete SIP trunk: {}", err))
        }
    }
}

async fn query_sip_trunks(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<ListQuery<QuerySipTrunkFilters>>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "trunks", "read").await {
        return resp;
    }
    let db = state.db();
    let filters_payload;
    {
        let (payload, _) = build_filters_payload(&state).await;
        filters_payload = payload;
    }

    let filters = payload.filters.clone().unwrap_or_default();
    let (_, per_page) = payload.normalize();

    let mut selector = SipTrunkEntity::find();

    if let Some(ref q_raw) = filters.q {
        let trimmed = q_raw.trim();
        if !trimmed.is_empty() {
            let mut condition = Condition::any();
            condition = condition.add(SipTrunkColumn::Name.contains(trimmed));
            condition = condition.add(SipTrunkColumn::DisplayName.contains(trimmed));
            condition = condition.add(SipTrunkColumn::Carrier.contains(trimmed));
            condition = condition.add(SipTrunkColumn::SipServer.contains(trimmed));
            selector = selector.filter(condition);
        }
    }

    if let Some(status) = filters.status {
        selector = selector.filter(SipTrunkColumn::Status.eq(status));
    }

    if let Some(direction) = filters.direction {
        selector = selector.filter(SipTrunkColumn::Direction.eq(direction));
    }

    if let Some(transport) = filters.transport {
        selector = selector.filter(SipTrunkColumn::SipTransport.eq(transport));
    }

    if filters.only_active.unwrap_or(false) {
        selector = selector.filter(SipTrunkColumn::IsActive.eq(true));
    }

    let sort_key = payload.sort.as_deref().unwrap_or("updated_at_desc");
    match sort_key {
        "updated_at_asc" => {
            selector = selector.order_by(SipTrunkColumn::UpdatedAt, Order::Asc);
        }
        "name_asc" => {
            selector = selector
                .order_by(SipTrunkColumn::DisplayName, Order::Asc)
                .order_by(SipTrunkColumn::Name, Order::Asc);
        }
        "name_desc" => {
            selector = selector
                .order_by(SipTrunkColumn::DisplayName, Order::Desc)
                .order_by(SipTrunkColumn::Name, Order::Desc);
        }
        "carrier_asc" => {
            selector = selector.order_by(SipTrunkColumn::Carrier, Order::Asc);
        }
        "carrier_desc" => {
            selector = selector.order_by(SipTrunkColumn::Carrier, Order::Desc);
        }
        "status_asc" => {
            selector = selector.order_by(SipTrunkColumn::Status, Order::Asc);
        }
        "status_desc" => {
            selector = selector.order_by(SipTrunkColumn::Status, Order::Desc);
        }
        _ => {
            selector = selector.order_by(SipTrunkColumn::UpdatedAt, Order::Desc);
        }
    }
    selector = selector.order_by(SipTrunkColumn::Id, Order::Desc);

    let paginator = selector.paginate(db, per_page);
    let pagination = match forms::paginate(paginator, &payload).await {
        Ok(pagination) => pagination,
        Err(err) => {
            warn!("failed to paginate sip trunks: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to query SIP trunks: {}", err)})),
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

    let enriched_items: Vec<Value> = items
        .into_iter()
        .map(|model| {
            let mut value = serde_json::to_value(&model).unwrap_or_else(|_| json!({}));
            // Security: carrier credentials never leave through the list API.
            if let Some(obj) = value.as_object_mut() {
                obj.insert("auth_password".to_string(), serde_json::Value::Null);
            }
            value
        })
        .collect();

    // Issue #179: collect file-sourced trunks from in-memory snapshot
    let file_trunks: Vec<Value> = if let Some(app_state) = state.app_state() {
        let snapshot = app_state.sip_server().inner.data_context.trunks_snapshot();
        let mut file_items: Vec<Value> = snapshot
            .into_iter()
            .filter_map(|(name, trunk)| {
                if let ConfigOrigin::File(ref path) = trunk.origin {
                    Some(json!({
                        "id": null,
                        "name": name,
                        "display_name": name,
                        "dest": trunk.dest,
                        "source": "file",
                        "source_file": path,
                        "readonly": true,
                        "is_active": trunk.disabled.map(|d| !d).unwrap_or(true),
                        "direction": trunk.direction,
                        "disabled": trunk.disabled.unwrap_or(false),
                    }))
                } else {
                    None
                }
            })
            .collect();
        file_items.sort_by(|a, b| {
            let a_name = a["name"].as_str().unwrap_or("");
            let b_name = b["name"].as_str().unwrap_or("");
            a_name.cmp(b_name)
        });
        file_items
    } else {
        vec![]
    };

    Json(json!({
        "page": current_page,
        "per_page": per_page,
        "total_items": total_items,
        "total_pages": total_pages,
        "has_prev": has_prev,
        "has_next": has_next,
        "items": enriched_items,
        "file_trunks": file_trunks,
        "filters": filters_payload,
    }))
    .into_response()
}

async fn build_filters_payload(state: &ConsoleState) -> (Value, Vec<Value>) {
    let tenants = sip_trunk_tenants::load_tenants(state).await;

    (
        json!({
            "statuses": SipTrunkStatus::iter()
                .map(|status| status.as_str())
                .collect::<Vec<_>>(),
            "directions": SipTrunkDirection::iter()
                .map(|direction| direction.as_str())
                .collect::<Vec<_>>(),
            "transports": SipTransport::iter()
                .map(|transport| transport.as_str())
                .collect::<Vec<_>>(),
        }),
        tenants,
    )
}

fn network_profiles_payload(state: &ConsoleState) -> Value {
    let config = state.config();
    json!({
        "default": config.default_network_profile_id(),
        "profiles": config.network_profiles.iter().map(|p| {
            json!({
                "id": p.id,
                "label": p.label,
            })
        }).collect::<Vec<_>>(),
    })
}

#[allow(clippy::result_large_err)]

/// Encrypt credential fields on an incoming form before they reach the DB
/// (credential scope, fail-closed: an encryption failure rejects the save
/// instead of storing plaintext). Disabled posture stores the values as
/// they arrive; already-encoded inputs pass through unchanged. One batched
/// cipher call for all fields.
pub(crate) async fn encipher_credential_fields(
    state: &ConsoleState,
    fields: &mut [&mut Option<String>],
) -> Result<(), Response> {
    let Some(app) = state.app_state() else {
        return Ok(());
    };
    let cipher = app.core.cipher.credential.as_ref();
    if !cipher.is_enabled() {
        return Ok(());
    }
    let plain: Vec<&str> = fields
        .iter()
        .filter_map(|field| field.as_deref())
        .filter(|value| !value.is_empty() && !cipher.is_encoded(value))
        .collect();
    if plain.is_empty() {
        return Ok(());
    }
    let encoded = match cipher.encode_many(&plain).await {
        Ok(encoded) => encoded,
        Err(error) => {
            return Err(bad_request(format!(
                "failed to encrypt credentials: {error}"
            )));
        }
    };
    // `values[i]` maps to `results[i]`: a short batch must be refused, or
    // the fields after its end would get no ciphertext.
    if encoded.len() != plain.len() {
        return Err(bad_request(format!(
            "cipher service returned {} values for {} credentials",
            encoded.len(),
            plain.len()
        )));
    }
    if encoded.iter().any(|value| !cipher.is_encoded(value)) {
        return Err(bad_request(
            "cipher service returned a value without the credential envelope",
        ));
    }
    let mut encoded = encoded.into_iter();
    for field in fields.iter_mut() {
        // Values become ciphertext between the check and the assignment, so
        // decide on the original text and consume the batch in order.
        if let Some(value) = field.as_deref()
            && !value.is_empty()
            && !cipher.is_encoded(value)
        {
            **field = encoded.next();
        }
    }
    debug_assert!(encoded.next().is_none(), "every plain field consumes one ciphertext");
    Ok(())
}

/// Trunk form variant of [`encipher_credential_fields`].
async fn encipher_trunk_form_credentials(
    state: &ConsoleState,
    form: &mut SipTrunkForm,
) -> Result<(), Response> {
    encipher_credential_fields(
        state,
        &mut [&mut form.auth_username, &mut form.auth_password],
    )
    .await
}

fn apply_form_to_active_model(
    active: &mut SipTrunkActiveModel,
    form: &SipTrunkForm,
    now: DateTime<Utc>,
    is_update: bool,
) -> Result<(), Response> {
    let allowed_ips = parse_list_field(
        &form.allowed_ips,
        "allowed_ips",
        &["cidr", "ip", "host", "value"],
    )?;
    let did_numbers = parse_list_field(
        &form.did_numbers,
        "did_numbers",
        &["number", "did", "value"],
    )?;
    let billing_snapshot = parse_json_field(&form.billing_snapshot, "billing_snapshot")?;
    let analytics = parse_json_field(&form.analytics, "analytics")?;
    let tags = parse_json_field(&form.tags, "tags")?;
    let metadata = parse_json_field(&form.metadata, "metadata")?;

    if !is_update {
        let name = super::require_field(&form.name, "name")?;
        active.name = Set(name);
        active.status = Set(form.status.unwrap_or_default());
        active.direction = Set(form.direction.unwrap_or_default());
        active.sip_transport = Set(form.sip_transport.unwrap_or_default());
        active.is_active = Set(form.is_active.unwrap_or(true));
        active.created_at = Set(now);
    } else {
        if let Some(name) = super::normalize_optional_string(&form.name) {
            active.name = Set(name);
        }
        if let Some(status) = form.status {
            active.status = Set(status);
        }
        if let Some(direction) = form.direction {
            active.direction = Set(direction);
        }
        if let Some(transport) = form.sip_transport {
            active.sip_transport = Set(transport);
        }
        if let Some(is_active) = form.is_active {
            active.is_active = Set(is_active);
        }
    }

    if !is_update || form.display_name.is_some() {
        active.display_name = Set(super::normalize_optional_string(&form.display_name));
    }
    if !is_update || form.carrier.is_some() {
        active.carrier = Set(super::normalize_optional_string(&form.carrier));
    }
    if !is_update || form.description.is_some() {
        active.description = Set(super::normalize_optional_string(&form.description));
    }
    if !is_update || form.sip_server.is_some() {
        active.sip_server = Set(super::normalize_optional_string(&form.sip_server));
    }
    if !is_update || form.outbound_proxy.is_some() {
        active.outbound_proxy = Set(super::normalize_optional_string(&form.outbound_proxy));
    }
    if !is_update || form.register_username.is_some() {
        active.register_username = Set(super::normalize_optional_string(&form.register_username));
    }
    if !is_update || form.auth_username.is_some() {
        active.auth_username = Set(super::normalize_optional_string(&form.auth_username));
    }
    if !is_update || form.auth_password.is_some() {
        active.auth_password = Set(super::normalize_optional_string(&form.auth_password));
    }
    if !is_update || form.default_route_label.is_some() {
        active.default_route_label =
            Set(super::normalize_optional_string(&form.default_route_label));
    }

    if !is_update || form.max_cps.is_some() {
        active.max_cps = Set(form.max_cps);
    }
    if !is_update || form.max_concurrent.is_some() {
        active.max_concurrent = Set(form.max_concurrent);
    }
    if !is_update || form.max_call_duration.is_some() {
        active.max_call_duration = Set(form.max_call_duration);
    }
    if !is_update || form.utilisation_percent.is_some() {
        active.utilisation_percent = Set(form.utilisation_percent);
    }
    if !is_update || form.warning_threshold_percent.is_some() {
        active.warning_threshold_percent = Set(form.warning_threshold_percent);
    }

    if !is_update || form.allowed_ips.is_some() {
        active.allowed_ips = Set(allowed_ips);
    }
    if !is_update || form.did_numbers.is_some() {
        active.did_numbers = Set(did_numbers);
    }
    if !is_update || form.billing_snapshot.is_some() {
        active.billing_snapshot = Set(billing_snapshot);
    }
    if !is_update || form.analytics.is_some() {
        active.analytics = Set(analytics);
    }
    if !is_update || form.tags.is_some() {
        active.tags = Set(tags);
    }
    if !is_update || form.incoming_from_user_prefix.is_some() {
        active.incoming_from_user_prefix = Set(super::normalize_optional_string(
            &form.incoming_from_user_prefix,
        ));
    }
    if !is_update || form.incoming_to_user_prefix.is_some() {
        active.incoming_to_user_prefix = Set(super::normalize_optional_string(
            &form.incoming_to_user_prefix,
        ));
    }
    // Merge the structured ICE-lite switch into `metadata.sbc.ice_lite`
    // before the raw metadata JSON is persisted. `Some(true)`/`Some(false)`
    // write the flag explicitly; when the form omits `ice_lite` the stored
    // metadata is left untouched (key absent = inherit the global default).
    let metadata = match form.ice_lite {
        Some(ice_lite) => {
            let mut base = match metadata {
                Some(value) => value,
                None => existing_metadata_value(&active.metadata).unwrap_or(Value::Null),
            };
            if !base.is_object() {
                base = json!({});
            }
            let base_obj = base.as_object_mut().expect("base checked as object");
            let sbc = base_obj
                .entry("sbc")
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if let Some(sbc_obj) = sbc.as_object_mut() {
                sbc_obj.insert("ice_lite".to_string(), Value::Bool(ice_lite));
            }
            Some(base)
        }
        None => metadata,
    };
    if let Some(policy) = metadata
        .as_ref()
        .and_then(|meta| meta.get("sbc"))
        .and_then(|sbc| sbc.get("retry_policy"))
        .filter(|policy| !policy.is_null())
    {
        let policy: RetryPolicy = serde_json::from_value(policy.clone())
            .map_err(|err| bad_request(format!("metadata.sbc.retry_policy is invalid: {err}")))?;
        policy.validate().map_err(|err| bad_request(err.to_string()))?;
    }
    if !is_update || form.metadata.is_some() || form.ice_lite.is_some() {
        active.metadata = Set(metadata);
    }

    if !is_update {
        active.register_enabled = Set(form.register_enabled.unwrap_or(false));
    } else if let Some(enabled) = form.register_enabled {
        active.register_enabled = Set(enabled);
    }
    if !is_update || form.register_expires.is_some() {
        active.register_expires = Set(form.register_expires);
    }
    if !is_update || form.register_extra_headers.is_some() {
        let register_extra_headers =
            parse_json_field(&form.register_extra_headers, "register_extra_headers")?;
        active.register_extra_headers = Set(register_extra_headers);
    }

    active.updated_at = Set(now);

    Ok(())
}

#[allow(clippy::result_large_err)]
pub fn parse_list_field(
    value: &Option<String>,
    field: &str,
    preferred_keys: &[&str],
) -> Result<Option<Value>, Response> {
    let Some(raw) = value.as_ref().map(|v| v.trim()).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };

    if let Ok(json_value) = serde_json::from_str::<Value>(raw) {
        let normalized = normalize_list_json(json_value, field, preferred_keys)?;
        return Ok(
            normalized.map(|list| Value::Array(list.into_iter().map(Value::String).collect()))
        );
    }

    let entries: Vec<Value> = raw
        .lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .map(|line| Value::String(line.to_string()))
        .collect();

    if entries.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Value::Array(entries)))
    }
}

#[allow(clippy::result_large_err)]
fn normalize_list_json(
    value: Value,
    field: &str,
    preferred_keys: &[&str],
) -> Result<Option<Vec<String>>, Response> {
    match value {
        Value::Null => Ok(None),
        Value::Array(items) => {
            let mut entries = Vec::new();
            for item in items {
                match extract_list_entry(item, preferred_keys) {
                    Ok(Some(entry)) => entries.push(entry),
                    Ok(None) => {}
                    Err(_) => {
                        return Err(bad_request(format!(
                            "{field} entries must resolve to plain text values"
                        )));
                    }
                }
            }
            if entries.is_empty() {
                Ok(None)
            } else {
                Ok(Some(entries))
            }
        }
        other => match extract_list_entry(other, preferred_keys) {
            Ok(Some(entry)) => Ok(Some(vec![entry])),
            Ok(None) => Ok(None),
            Err(_) => Err(bad_request(format!(
                "{field} entries must resolve to plain text values"
            ))),
        },
    }
}

fn extract_list_entry(value: Value, preferred_keys: &[&str]) -> Result<Option<String>, ()> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Value::Number(n) => Ok(Some(n.to_string())),
        Value::Bool(b) => Ok(Some(b.to_string())),
        Value::Object(mut map) => {
            for key in preferred_keys {
                if let Some(Value::String(s)) = map.remove(*key) {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(trimmed.to_string()));
                }
            }
            for (_, candidate) in map.into_iter() {
                if let Value::String(s) = candidate {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    return Ok(Some(trimmed.to_string()));
                }
            }
            Err(())
        }
        _ => Err(()),
    }
}

#[allow(clippy::result_large_err)]
fn parse_json_field(value: &Option<String>, field: &str) -> Result<Option<Value>, Response> {
    let Some(raw) = value.as_ref().map(|v| v.trim()).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };

    serde_json::from_str(raw)
        .map(Some)
        .map_err(|err| bad_request(format!("{} must be valid JSON: {}", field, err)))
}

/// Read the metadata currently held by the active model (the value loaded
/// from the database on the update path, `ActiveValue::Unchanged`) so
/// structured form fields like `ice_lite` can merge into it without the
/// caller re-sending the whole JSON blob.
fn existing_metadata_value(value: &ActiveValue<Option<Value>>) -> Option<Value> {
    match value {
        ActiveValue::Set(existing) | ActiveValue::Unchanged(existing) => existing.clone(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::console::handlers::test_helpers::{setup_state, superuser, unprivileged_user};
    use super::*;
    use crate::console::middleware::AuthRequired;
    use crate::models::sip_trunk::Model as SipTrunkModel;
    use axum::{extract::State, http::StatusCode};

    #[tokio::test]
    async fn create_sip_trunk_denied_without_permission() {
        let state = setup_state().await;
        let user = unprivileged_user();
        let form = SipTrunkForm::default();
        let resp = create_sip_trunk(State(state), AuthRequired(user), axum::Json(form)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn update_sip_trunk_denied_without_permission() {
        let state = setup_state().await;
        let user = unprivileged_user();
        let form = SipTrunkForm::default();
        let resp = update_sip_trunk(
            AxumPath(999i64),
            State(state),
            AuthRequired(user),
            axum::Json(form),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn delete_sip_trunk_denied_without_permission() {
        let state = setup_state().await;
        let user = unprivileged_user();
        let resp = delete_sip_trunk(AxumPath(999i64), State(state), AuthRequired(user)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn create_sip_trunk_allowed_for_superuser() {
        let state = setup_state().await;
        let user = superuser();
        let mut form = SipTrunkForm::default();
        form.name = Some("test-trunk".into());
        form.sip_server = Some("sip.example.com".into());
        let resp = create_sip_trunk(State(state), AuthRequired(user), axum::Json(form)).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn registration_identity_persists_and_can_be_cleared() {
        use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel};
        let state = setup_state().await;
        let mut active: SipTrunkActiveModel = Default::default();
        let form = SipTrunkForm {
            name: Some("ims-identities".into()),
            sip_server: Some("ims.test".into()),
            register_username: Some(" +12025550123 ".into()),
            auth_username: Some("12025550123@ims.test".into()),
            ..Default::default()
        };
        apply_form_to_active_model(&mut active, &form, Utc::now(), false).unwrap();
        let model = active.insert(state.db()).await.unwrap();
        let stored = SipTrunkEntity::find_by_id(model.id).one(state.db()).await.unwrap().unwrap();
        assert_eq!(stored.register_username.as_deref(), Some("+12025550123"));
        assert_eq!(stored.auth_username.as_deref(), Some("12025550123@ims.test"));
        let mut active = stored.into_active_model();
        apply_form_to_active_model(&mut active, &SipTrunkForm::default(), Utc::now(), true).unwrap();
        let stored = active.update(state.db()).await.unwrap();
        assert_eq!(stored.register_username.as_deref(), Some("+12025550123"));
        let mut active = stored.into_active_model();
        let clear = SipTrunkForm { register_username: Some(String::new()), ..Default::default() };
        apply_form_to_active_model(&mut active, &clear, Utc::now(), true).unwrap();
        let stored = active.update(state.db()).await.unwrap();
        assert_eq!(stored.register_username, None);
        assert_eq!(stored.auth_username.as_deref(), Some("12025550123@ims.test"));
    }

    // ── ICE-lite switch → metadata.sbc.ice_lite merge ──────────────────────

    #[test]
    fn ice_lite_true_merges_into_empty_metadata_on_create() {
        let mut form = SipTrunkForm::default();
        form.name = Some("teams".into());
        form.sip_server = Some("sip.example.com".into());
        form.ice_lite = Some(true);
        let mut active: SipTrunkActiveModel = Default::default();
        apply_form_to_active_model(&mut active, &form, Utc::now(), false).expect("apply");
        let metadata = active.metadata.unwrap().expect("metadata must be set");
        assert_eq!(
            metadata.get("sbc").and_then(|s| s.get("ice_lite")),
            Some(&Value::Bool(true))
        );
    }

    #[test]
    fn ice_lite_false_merges_into_existing_metadata_on_update() {
        let model = SipTrunkModel {
            id: 7,
            name: "teams".to_string(),
            sip_server: Some("sip.example.com".to_string()),
            metadata: Some(json!({
                "sbc": {"media_mode": "bypass", "ice_lite": true}
            })),
            ..Default::default()
        };
        let mut active: SipTrunkActiveModel = model.into();
        let mut form = SipTrunkForm::default();
        form.ice_lite = Some(false);
        apply_form_to_active_model(&mut active, &form, Utc::now(), true).expect("apply");
        let metadata = active.metadata.unwrap().expect("metadata must be set");
        let sbc = metadata.get("sbc").expect("sbc preserved");
        assert_eq!(sbc.get("ice_lite"), Some(&Value::Bool(false)));
        // Existing sibling SBC fields survive the merge.
        assert_eq!(sbc.get("media_mode"), Some(&Value::String("bypass".into())));
    }

    #[test]
    fn ice_lite_absent_leaves_metadata_untouched_on_update() {
        let model = SipTrunkModel {
            id: 7,
            name: "teams".to_string(),
            sip_server: Some("sip.example.com".to_string()),
            metadata: Some(json!({"sbc": {"ice_lite": true}})),
            ..Default::default()
        };
        let mut active: SipTrunkActiveModel = model.into();
        let mut form = SipTrunkForm::default();
        form.display_name = Some("renamed".into());
        apply_form_to_active_model(&mut active, &form, Utc::now(), true).expect("apply");
        // Neither metadata nor ice_lite touched: ActiveValue stays Unchanged,
        // so the UPDATE statement won't rewrite the column at all.
        assert!(
            matches!(active.metadata, ActiveValue::Unchanged(_)),
            "metadata must remain unchanged when neither metadata nor ice_lite set"
        );
    }

    #[test]
    fn retry_policy_rejects_invalid_metadata_settings() {
        for policy in [
            json!({"status_codes": [200]}),
            json!({"status_codes": [700]}),
        ] {
            let form = SipTrunkForm {
                metadata: Some(json!({"sbc": {"retry_policy": policy}}).to_string()),
                ..Default::default()
            };
            let mut active: SipTrunkActiveModel = Default::default();
            let response = apply_form_to_active_model(&mut active, &form, Utc::now(), true)
                .expect_err("invalid retry policy must be rejected");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
    }

    // ── Credential encryption at the trunk write path ─────────────────────

    use crate::console::handlers::call_record::tests::{FakeCipher, cipher_app, credential_handles};

    async fn console_with(
        handles: rustpbx_crypto::CipherHandles,
    ) -> (Arc<ConsoleState>, tempfile::TempDir) {
        let (app, dir) = cipher_app(handles).await;
        let state = ConsoleState::initialize(
            app.db().clone(),
            crate::config::ConsoleConfig::default(),
            None,
        )
        .await
        .unwrap();
        state.set_app_state(Some(Arc::downgrade(&app)));
        (state, dir)
    }

    /// Review BUG-1: with encryption DISABLED but a real AppState attached
    /// (IdentityCipher), saving trunk credentials must succeed unchanged.
    /// The original code validated the encode output against the `e1.`
    /// envelope and rejected the plaintext (existing tests never reached it:
    /// their `app_state()` was None).
    #[tokio::test]
    async fn identity_cipher_stores_trunk_credentials_unchanged() {
        let (state, _dir) = console_with(rustpbx_crypto::CipherHandles::identity()).await;
        let (mut user, mut pass) = (
            Some("plain-user".to_string()),
            Some("plain-secret".to_string()),
        );
        encipher_credential_fields(&state, &mut [&mut user, &mut pass])
            .await
            .expect("disabled posture must accept plaintext credentials");
        assert_eq!(user.as_deref(), Some("plain-user"));
        assert_eq!(pass.as_deref(), Some("plain-secret"));
    }

    #[tokio::test]
    async fn enabled_cipher_envelopes_trunk_credentials_once() {
        let cipher = FakeCipher::new("e1.cred.");
        let (state, _dir) = console_with(credential_handles(cipher.clone())).await;
        let (mut user, mut pass) = (
            Some("plain-user".to_string()),
            Some("plain-secret".to_string()),
        );
        encipher_credential_fields(&state, &mut [&mut user, &mut pass])
            .await
            .unwrap();
        assert_eq!(user.as_deref(), Some("e1.cred.plain-user"));
        assert_eq!(pass.as_deref(), Some("e1.cred.plain-secret"));
        assert_eq!(cipher.calls().0, 1, "one batched call for both fields");

        // Already-encoded values are left alone: no double encryption and no
        // extra cipher call.
        encipher_credential_fields(&state, &mut [&mut user, &mut pass])
            .await
            .unwrap();
        assert_eq!(pass.as_deref(), Some("e1.cred.plain-secret"));
        assert_eq!(cipher.calls().0, 1);
    }

    #[tokio::test]
    async fn trunk_credentials_fail_closed_on_encode_error() {
        let (state, _dir) =
            console_with(credential_handles(FakeCipher::failing("e1.cred."))).await;
        let (mut user, mut pass) = (
            Some("plain-user".to_string()),
            Some("plain-secret".to_string()),
        );
        let result = encipher_credential_fields(&state, &mut [&mut user, &mut pass]).await;
        assert!(result.is_err(), "an encryption failure must reject the save");
        // Nothing was replaced by a half-written value.
        assert_eq!(pass.as_deref(), Some("plain-secret"));
    }


        /// A cipher that returns fewer items than it was given violates the
        /// batch contract: the save must be refused — never a panic, never a
        /// half-encoded credential (review 2026-12-14 #10).
        #[tokio::test]
        async fn trunk_credentials_reject_a_mismatched_cipher_batch() {
            struct ShortCipher;
            #[async_trait::async_trait]
            impl rustpbx_crypto::FieldCipher for ShortCipher {
                fn is_encoded(&self, value: &str) -> bool {
                    value.starts_with("e1.cred.")
                }

                async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
                    Ok(values.iter().take(1).map(|v| format!("e1.cred.{v}")).collect())
                }

                async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
                    Ok(values.iter().map(|v| v.to_string()).collect())
                }
            }
            let (state, _dir) = console_with(credential_handles(Arc::new(ShortCipher))).await;
            let (mut user, mut pass) = (
                Some("plain-user".to_string()),
                Some("plain-secret".to_string()),
            );
            let result = encipher_credential_fields(&state, &mut [&mut user, &mut pass]).await;
            assert!(result.is_err(), "a short batch must reject the save");
            assert_eq!(user.as_deref(), Some("plain-user"));
            assert_eq!(pass.as_deref(), Some("plain-secret"));
        }

}