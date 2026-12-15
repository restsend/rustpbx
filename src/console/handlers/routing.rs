use crate::console::config_helpers::{find_or_404, internal_error};
use crate::console::handlers::{bad_request, forms, sanitize_optional_string};
use crate::console::{ConsoleState, ReloadTarget, middleware::AuthRequired};
use crate::models::{
    routing::{
        ActiveModel as RoutingActiveModel, Column as RoutingColumn, Entity as RoutingEntity,
        Model as RoutingModel, RoutingDirection, RoutingSelectionStrategy,
    },
    sip_trunk::{Column as SipTrunkColumn, Entity as SipTrunkEntity, Model as SipTrunkModel},
};
use crate::proxy::routing::{
    ConfigOrigin, MatchConditions, PrefixContainment, PrefixRelation, PrefixRuleFacts,
    prefix_containment,
};
use axum::{
    body::Body,
    Router,
    extract::{Json, Path as AxumPath, Query, State},
    http::{
        HeaderMap, StatusCode,
        header::{CONTENT_DISPOSITION, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use chrono::{DateTime, Utc};
use regex::Regex;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, DatabaseConnection, DbErr,
    EntityTrait, Iterable, PaginatorTrait, QueryFilter, QueryOrder, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tracing::warn;

const DEFAULT_PRIORITY: i32 = 100;
const MAX_PRIORITY: i32 = 10_000;
const DEFAULT_DIRECTION: RoutingDirection = RoutingDirection::Outbound;
const DEFAULT_SELECTION: RoutingSelectionStrategy = RoutingSelectionStrategy::RoundRobin;

mod csv;

pub fn urls() -> Router<Arc<ConsoleState>> {
    Router::new()
        .route(
            "/routing",
            get(page_routing).post(query_routing).put(create_routing),
        )
        .route("/routing/new", get(page_routing_create))
        .route(
            "/routing/{id}",
            get(page_routing_edit)
                .patch(update_routing)
                .delete(delete_routing),
        )
        .route("/routing/import", post(import_routing))
        .route("/routing/export.csv", get(export_routing_csv))
        .route("/routing/containment", get(get_routing_containment))
        .route("/routing/{id}/clone", post(clone_routing))
        .route("/routing/{id}/toggle", post(toggle_routing))
        .route("/routing/{id}/data", get(route_detail_data))
}

pub fn api_urls() -> Router<Arc<ConsoleState>> {
    Router::new()
        .route("/routing", post(query_routing).put(create_routing))
        .route("/routing/import", post(import_routing))
        .route("/routing/export.csv", get(export_routing_csv))
        .route("/routing/containment", get(get_routing_containment))
        .route("/routing-stack", get(get_routing_stack))
        .route("/routing-stack/{id}", patch(patch_routing_stack))
        .route(
            "/routing/{id}",
            patch(update_routing).delete(delete_routing),
        )
        .route("/routing/{id}/clone", post(clone_routing))
        .route("/routing/{id}/toggle", post(toggle_routing))
        .route("/routing/{id}/data", get(route_detail_data))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchRoutingStackRequest {
    enabled: Option<bool>,
    priority: Option<i32>,
    eval_mode: Option<String>,
}

async fn load_routing_stack_warnings(
    state: &ConsoleState,
    config: &crate::config::Config,
) -> Vec<crate::proxy::routing::stack::RoutingStackWarning> {
    let shortcode = check_voicemail_shortcode(config);
    let db = state.db();
    let Ok(mut routes) = RoutingEntity::find().all(db).await else {
        return Vec::new();
    };
    // Lowest id first: the order the engine stores, and so tries, rules that
    // share a priority and a prefix length.
    routes.sort_by_key(|route| route.id);
    let pattern_refs: Vec<(i64, String, bool, Option<&str>, Option<&str>)> = routes
        .iter()
        .map(|route| {
            (
                route.id,
                route.name.clone(),
                route.is_active,
                route.destination_pattern.as_deref(),
                route.source_pattern.as_deref(),
            )
        })
        .collect();
    let mut warnings =
        crate::proxy::routing::stack::detect_route_pattern_conflicts(&shortcode, &pattern_refs);
    warnings.extend(prefix_shadow_warnings(&routes));
    warnings
}

/// Stored routes ordered by id: the order the engine stores them in.
async fn load_routes_by_id(db: &DatabaseConnection) -> Result<Vec<RoutingModel>, DbErr> {
    RoutingEntity::find()
        .order_by_asc(RoutingColumn::Id)
        .all(db)
        .await
}

/// The destination-prefix rules among active routes, in the given order.
fn prefix_facts(docs: &[RouteDocument]) -> Vec<PrefixRuleFacts> {
    docs.iter()
        .filter(|doc| !doc.disabled)
        .filter_map(|doc| {
            let prefix = csv::matcher_value(doc, "to_user_prefix")?;
            if prefix.is_empty() {
                return None;
            }
            Some(PrefixRuleFacts {
                id: doc.id,
                name: doc.name.clone(),
                priority: doc.priority,
                prefix,
                has_other_conditions: doc.source_trunk.is_some()
                    || doc.matchers.iter().any(|(key, value)| {
                        canonical_route_key(key) != "to.user.prefix"
                            && !extract_string(value.clone()).is_empty()
                    }),
            })
        })
        .collect()
}

/// Nested prefix rules that can never match — a wider rule on a higher
/// priority takes every one of their calls.
fn prefix_shadow_warnings(routes: &[RoutingModel]) -> Vec<crate::proxy::routing::stack::RoutingStackWarning> {
    let docs: Vec<RouteDocument> = routes.iter().map(RouteDocument::from_model).collect();
    prefix_containment(&prefix_facts(&docs))
        .into_iter()
        .filter(|relation| relation.relation == PrefixRelation::Shadowed)
        .map(|relation| crate::proxy::routing::stack::RoutingStackWarning {
            code: "prefix_rule_shadowed".to_string(),
            message: format!(
                "Route \"{}\" (to.user_prefix \"{}\", priority {}) can never match: \"{}\" (to.user_prefix \"{}\", priority {}) is tried first and matches every number it does",
                relation.narrower.name,
                relation.narrower.prefix,
                relation.narrower.priority,
                relation.wider.name,
                relation.wider.prefix,
                relation.wider.priority
            ),
            route_id: relation.narrower.id,
            route_name: Some(relation.narrower.name.clone()),
        })
        .collect()
}

fn check_voicemail_shortcode(config: &crate::config::Config) -> String {
    #[cfg(feature = "commerce")]
    {
        // Read the shared settings contract without depending on the external
        // addon crate. Missing or invalid settings use the addon's defaults.
        #[derive(Default, Deserialize)]
        struct VoicemailShortcode {
            check_voicemail_number: Option<String>,
        }
        let path = config.config_dir().join("voicemail.toml");
        let settings = std::fs::read_to_string(path)
            .ok()
            .and_then(|content| toml::from_str::<VoicemailShortcode>(&content).ok())
            .unwrap_or_default();
        settings.check_voicemail_number.unwrap_or_else(|| "*97".into())
    }
    #[cfg(not(feature = "commerce"))]
    {
        let _ = config;
        "*97".to_string()
    }
}

pub async fn get_routing_stack(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_): AuthRequired,
) -> Response {
    let config = state.config();
    let warnings = load_routing_stack_warnings(state.as_ref(), config.as_ref()).await;
    let addon_contributions = state
        .app_state()
        .map(|app| app.addon_registry.routing_contributions(config.as_ref()))
        .unwrap_or_default();
    let stack = crate::proxy::routing::stack::build_routing_stack(
        config.as_ref(),
        addon_contributions,
        warnings,
    );
    Json(stack).into_response()
}

pub async fn patch_routing_stack(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_): AuthRequired,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<PatchRoutingStackRequest>,
) -> Response {
    let config = state.config();
    let addon_contributions = state
        .app_state()
        .map(|app| app.addon_registry.routing_contributions(config.as_ref()))
        .unwrap_or_default();
    let baseline = crate::proxy::routing::stack::build_routing_stack(
        config.as_ref(),
        addon_contributions,
        vec![],
    );
    let Some(contribution) = baseline.contributions.iter().find(|c| c.id == id) else {
        return bad_request(format!("Unknown routing stack contribution: {id}"));
    };
    if !contribution.editable {
        return bad_request(format!(
            "Contribution \"{id}\" is not editable from the routing stack"
        ));
    }
    if let Some(priority) = body.priority
        && !(0..=10_000).contains(&priority)
    {
        return bad_request("priority must be between 0 and 10000");
    }
    let eval_mode = match body.eval_mode.as_deref() {
        None => None,
        Some(value) => match crate::proxy::routing::stack::eval_mode_from_str(value) {
            Some(mode) => Some(mode),
            None => return bad_request("eval_mode must be pre_route or post_route"),
        },
    };

    let mut file = crate::proxy::routing::stack::load_routing_stack_file(config.as_ref());
    crate::proxy::routing::stack::upsert_contribution_override(
        &mut file,
        &id,
        body.enabled,
        body.priority,
        eval_mode,
    );
    if let Err(err) = crate::proxy::routing::stack::save_routing_stack_file(config.as_ref(), &file)
    {
        warn!(error = %err, "failed to persist routing_stack.toml");
        return internal_error(format!("Failed to save routing stack: {err}"));
    }
    if let Some(server) = state.sip_server() {
        server.reapply_routing_stack_inspectors(config.as_ref());
    }

    let warnings = load_routing_stack_warnings(state.as_ref(), config.as_ref()).await;
    let addon_contributions = state
        .app_state()
        .map(|app| app.addon_registry.routing_contributions(config.as_ref()))
        .unwrap_or_default();
    let stack = crate::proxy::routing::stack::build_routing_stack(
        config.as_ref(),
        addon_contributions,
        warnings,
    );
    Json(stack).into_response()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RouteDocument {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default = "default_direction_value")]
    direction: RoutingDirection,
    #[serde(default = "default_priority_value")]
    priority: i32,
    #[serde(default)]
    disabled: bool,
    #[serde(rename = "match", default)]
    matchers: JsonMap<String, Value>,
    #[serde(default)]
    rewrite: JsonMap<String, Value>,
    #[serde(default)]
    action: RouteActionDocument,
    #[serde(rename = "source_trunk", default)]
    source_trunk: Option<String>,
    #[serde(default)]
    notes: Vec<String>,
}

impl Default for RouteDocument {
    fn default() -> Self {
        Self {
            id: None,
            name: String::new(),
            description: None,
            owner: None,
            direction: DEFAULT_DIRECTION,
            priority: DEFAULT_PRIORITY,
            disabled: false,
            matchers: JsonMap::new(),
            rewrite: JsonMap::new(),
            action: RouteActionDocument::default(),
            source_trunk: None,
            notes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub(crate) enum RouteTargetKind {
    #[default]
    SipTrunk,
    Queue,
    Voicemail,
    Ivr,
    Realtime,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RouteActionDocument {
    select: RoutingSelectionStrategy,
    #[serde(default)]
    hash_key: Option<String>,
    #[serde(default)]
    trunks: Vec<RouteTrunkDocument>,
    #[serde(default)]
    target_type: RouteTargetKind,
    #[serde(default)]
    queue_file: Option<String>,
    #[serde(default)]
    voicemail_extension: Option<String>,
    #[serde(default)]
    ivr_file: Option<String>,
    #[serde(default)]
    realtime_preset: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RouteTrunkDocument {
    name: String,
    weight: i32,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub(crate) struct QueryRoutingFilters {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    source_context: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    selection: Option<String>,
    #[serde(default)]
    owner: Option<String>,
}

#[derive(Debug)]
struct RouteError {
    message: String,
}

impl RouteError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    fn message(&self) -> &str {
        &self.message
    }
}

impl Default for RouteActionDocument {
    fn default() -> Self {
        Self {
            select: DEFAULT_SELECTION,
            hash_key: None,
            trunks: Vec::new(),
            target_type: RouteTargetKind::SipTrunk,
            queue_file: None,
            voicemail_extension: None,
            ivr_file: None,
            realtime_preset: None,
        }
    }
}
impl RouteDocument {
    fn from_model(model: &RoutingModel) -> Self {
        if let Some(meta) = model.metadata.clone()
            && let Ok(mut doc) = serde_json::from_value::<RouteDocument>(meta)
        {
            doc.id = Some(model.id);
            doc.name = model.name.clone();
            doc.description = model.description.clone();
            doc.owner = model.owner.clone();
            doc.direction = model.direction;
            doc.priority = model.priority;
            doc.disabled = !model.is_active;
            doc.action.select = model.selection_strategy;
            doc.action.hash_key = if doc.action.select == RoutingSelectionStrategy::Hash {
                sanitize_optional_string(model.hash_key.clone()).or(doc.action.hash_key)
            } else {
                None
            };
            if let Some(filters) = model.header_filters.clone() {
                doc.matchers = value_to_map(filters);
            }
            if let Some(rewrites) = model.rewrite_rules.clone() {
                doc.rewrite = value_to_map(rewrites);
            }
            let assignments = parse_trunk_assignments(model.target_trunks.clone());
            if !assignments.is_empty() {
                doc.action.trunks = assignments;
            }
            if let Some(notes) = model.notes.clone() {
                doc.notes = parse_notes_value(Some(notes));
            }
            doc.ensure_consistency();
            return doc;
        }

        let mut doc = RouteDocument {
            id: Some(model.id),
            name: model.name.clone(),
            description: model.description.clone(),
            owner: model.owner.clone(),
            direction: model.direction,
            priority: model.priority,
            disabled: !model.is_active,
            matchers: model
                .header_filters
                .clone()
                .map(value_to_map)
                .unwrap_or_default(),
            rewrite: model
                .rewrite_rules
                .clone()
                .map(value_to_map)
                .unwrap_or_default(),
            action: RouteActionDocument {
                select: model.selection_strategy,
                hash_key: if model.selection_strategy == RoutingSelectionStrategy::Hash {
                    sanitize_optional_string(model.hash_key.clone())
                } else {
                    None
                },
                trunks: parse_trunk_assignments(model.target_trunks.clone()),
                ..RouteActionDocument::default()
            },
            source_trunk: None,
            notes: parse_notes_value(model.notes.clone()),
        };
        doc.ensure_consistency();
        doc
    }

    fn validate(&self) -> Result<(), RouteError> {
        if self.name.trim().is_empty() {
            return Err(RouteError::new("Route name is required"));
        }
        validate_match_patterns(&self.matchers)?;
        validate_rewrite_templates(&self.rewrite, &self.matchers)?;
        match self.action.target_type {
            RouteTargetKind::SipTrunk => {}
            RouteTargetKind::Queue => {
                let has_queue_file = self
                    .action
                    .queue_file
                    .as_ref()
                    .and_then(|value| sanitize_optional_string(Some(value.clone())));
                if has_queue_file.is_none() {
                    return Err(RouteError::new(
                        "Queue destination requires a queue file reference",
                    ));
                }
            }
            RouteTargetKind::Voicemail => {
                let has_ext = self
                    .action
                    .voicemail_extension
                    .as_ref()
                    .and_then(|value| sanitize_optional_string(Some(value.clone())));
                if has_ext.is_none() {
                    return Err(RouteError::new(
                        "Voicemail destination requires an extension",
                    ));
                }
            }
            RouteTargetKind::Ivr => {
                let has_file = self
                    .action
                    .ivr_file
                    .as_ref()
                    .and_then(|value| sanitize_optional_string(Some(value.clone())));
                if has_file.is_none() {
                    return Err(RouteError::new(
                        "IVR destination requires an IVR project file",
                    ));
                }
            }
            RouteTargetKind::Realtime => {
                let has_preset = self
                    .action
                    .realtime_preset
                    .as_ref()
                    .and_then(|value| sanitize_optional_string(Some(value.clone())));
                if has_preset.is_none() {
                    return Err(RouteError::new(
                        "Realtime destination requires a [[realtime]] preset name",
                    ));
                }
            }
        }
        Ok(())
    }

    fn ensure_consistency(&mut self) {
        if self.action.select != RoutingSelectionStrategy::Hash {
            self.action.hash_key = None;
        }

        self.action.queue_file = sanitize_optional_string(self.action.queue_file.take());
        self.action.voicemail_extension =
            sanitize_optional_string(self.action.voicemail_extension.take());
        self.action.ivr_file = sanitize_optional_string(self.action.ivr_file.take());
        self.action.realtime_preset =
            sanitize_optional_string(self.action.realtime_preset.take());

        match self.action.target_type {
            RouteTargetKind::SipTrunk => {
                self.action.queue_file = None;
                self.action.voicemail_extension = None;
                self.action.ivr_file = None;
                self.action.realtime_preset = None;
            }
            RouteTargetKind::Queue => {
                self.action.trunks.clear();
                self.action.select = DEFAULT_SELECTION;
                self.action.hash_key = None;
                self.action.voicemail_extension = None;
                self.action.ivr_file = None;
                self.action.realtime_preset = None;
            }
            RouteTargetKind::Voicemail => {
                self.action.trunks.clear();
                self.action.select = DEFAULT_SELECTION;
                self.action.hash_key = None;
                self.action.queue_file = None;
                self.action.ivr_file = None;
                self.action.realtime_preset = None;
            }
            RouteTargetKind::Ivr => {
                self.action.trunks.clear();
                self.action.select = DEFAULT_SELECTION;
                self.action.hash_key = None;
                self.action.queue_file = None;
                self.action.voicemail_extension = None;
                self.action.realtime_preset = None;
            }
            RouteTargetKind::Realtime => {
                self.action.trunks.clear();
                self.action.select = DEFAULT_SELECTION;
                self.action.hash_key = None;
                self.action.queue_file = None;
                self.action.voicemail_extension = None;
                self.action.ivr_file = None;
            }
        }

        let mut dedup = HashSet::new();
        let mut unique_trunks = Vec::new();

        for trunk in std::mem::take(&mut self.action.trunks) {
            if dedup.insert(trunk.name.clone()) {
                unique_trunks.push(trunk);
            }
        }
        self.action.trunks = unique_trunks;

        self.notes = self
            .notes
            .iter()
            .filter_map(|note| sanitize_optional_string(Some(note.clone())))
            .collect();
    }

    fn metadata_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    fn display_label(&self, fallback_id: Option<i64>) -> String {
        if !self.name.trim().is_empty() {
            return self.name.clone();
        }
        fallback_id
            .map(|id| format!("Route #{id}"))
            .unwrap_or_else(|| "New route".to_string())
    }

    fn apply_trunk_context(&mut self, model: &RoutingModel, trunks: &HashMap<i64, SipTrunkModel>) {
        if let Some(source_id) = model.source_trunk_id
            && let Some(trunk) = trunks.get(&source_id)
        {
            self.source_trunk = Some(trunk.name.clone());
        }

        if !matches!(self.action.target_type, RouteTargetKind::SipTrunk) {
            return;
        }

        if self.action.trunks.is_empty() {
            if let Some(default_id) = model.default_trunk_id
                && let Some(trunk) = trunks.get(&default_id)
                && !self
                    .action
                    .trunks
                    .iter()
                    .any(|t| t.name.eq_ignore_ascii_case(&trunk.name))
            {
                self.action.trunks.push(RouteTrunkDocument {
                    name: trunk.name.clone(),
                    weight: DEFAULT_PRIORITY,
                });
            }
            self.ensure_consistency();
        }
    }
}

fn default_direction_value() -> RoutingDirection {
    DEFAULT_DIRECTION
}

fn default_priority_value() -> i32 {
    DEFAULT_PRIORITY
}

fn normalize_selection(value: Option<String>) -> RoutingSelectionStrategy {
    value
        .and_then(|v| match v.trim().to_ascii_lowercase().as_str() {
            "rr" | "round_robin" | "round-robin" => Some(RoutingSelectionStrategy::RoundRobin),
            "weight" | "weighted" => Some(RoutingSelectionStrategy::Weighted),
            "hash" => Some(RoutingSelectionStrategy::Hash),
            _ => None,
        })
        .unwrap_or(DEFAULT_SELECTION)
}

fn extract_string(value: Value) -> String {
    match value {
        Value::String(s) => s.trim().to_string(),
        Value::Number(num) => num.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => String::new(),
        other => serde_json::to_string(&other).unwrap_or_default(),
    }
}

fn value_to_map(value: Value) -> JsonMap<String, Value> {
    match value {
        Value::Object(map) => map
            .into_iter()
            .filter_map(|(key, value)| {
                let trimmed_key = key.trim();
                if trimmed_key.is_empty() {
                    return None;
                }
                let str_value = extract_string(value);
                if str_value.is_empty() {
                    return None;
                }
                Some((trimmed_key.to_string(), Value::String(str_value)))
            })
            .collect(),
        _ => JsonMap::new(),
    }
}

fn parse_trunk_assignments(value: Option<Value>) -> Vec<RouteTrunkDocument> {
    match value {
        Some(Value::Array(items)) => items
            .into_iter()
            .filter_map(|item| {
                if let Value::Object(mut obj) = item {
                    let name = obj
                        .remove("name")
                        .and_then(|v| sanitize_optional_string(v.as_str().map(|s| s.to_string())));
                    let weight = obj
                        .remove("weight")
                        .and_then(|v| v.as_i64())
                        .map(|w| w.clamp(0, MAX_PRIORITY as i64) as i32)
                        .unwrap_or(0);
                    name.map(|n| RouteTrunkDocument { name: n, weight })
                } else {
                    None
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_notes_value(value: Option<Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .into_iter()
            .filter_map(|item| sanitize_optional_string(item.as_str().map(|s| s.to_string())))
            .collect(),
        Some(Value::String(note)) => sanitize_optional_string(Some(note)).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn value_from_map(map: &JsonMap<String, Value>) -> Option<Value> {
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map.clone()))
    }
}

const REGEX_HINT_CHARS: [char; 8] = ['^', '$', '*', '+', '?', '[', '(', '\\'];

fn canonical_route_key(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace(['_', '-'], ".")
}

fn match_pattern_field(canonical: &str) -> Option<&'static str> {
    match canonical {
        "from.user" | "caller" | "from" => Some("from.user"),
        "from.host" => Some("from.host"),
        "to.user" | "callee" | "to" => Some("to.user"),
        "to.host" => Some("to.host"),
        "request.uri.user" => Some("request_uri.user"),
        "request.uri.host" => Some("request_uri.host"),
        _ => None,
    }
}

fn matchers_by_field(matchers: &JsonMap<String, Value>) -> HashMap<&'static str, String> {
    let mut fields = HashMap::new();
    for (key, value) in matchers {
        let pattern = extract_string(value.clone());
        if pattern.is_empty() {
            continue;
        }
        if let Some(field) = match_pattern_field(&canonical_route_key(key)) {
            fields.insert(field, pattern);
        }
    }
    fields
}

fn validate_match_patterns(matchers: &JsonMap<String, Value>) -> Result<(), RouteError> {
    for (key, value) in matchers {
        // Prefix conditions are literal strings (`+86` is a prefix, and an
        // invalid regex): nothing to compile.
        if MatchConditions::is_prefix_condition_key(&canonical_route_key(key)) {
            continue;
        }
        let pattern = extract_string(value.clone());
        if pattern.is_empty() || !pattern.chars().any(|c| REGEX_HINT_CHARS.contains(&c)) {
            continue;
        }
        if let Err(err) = Regex::new(&pattern) {
            return Err(RouteError::new(format!(
                "Invalid regex in match condition \"{}\": {}",
                key, err
            )));
        }
    }
    Ok(())
}

fn rewrite_capture_indexes(template: &str) -> Result<Vec<usize>, RouteError> {
    if !template.contains('{') {
        return Ok(Vec::new());
    }
    let mut indexes = Vec::new();
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '{' {
            continue;
        }
        let mut buffer = String::new();
        let mut closed = false;
        while let Some(&next) = chars.peek() {
            chars.next();
            if next == '}' {
                closed = true;
                break;
            }
            buffer.push(next);
        }
        if !closed {
            return Err(RouteError::new(format!(
                "Unclosed capture group placeholder in rewrite template '{}'",
                template
            )));
        }
        if buffer.is_empty() {
            return Err(RouteError::new(format!(
                "Empty capture group placeholder in rewrite template '{}'",
                template
            )));
        }
        let index = buffer.parse::<usize>().map_err(|_| {
            RouteError::new(format!(
                "Invalid capture group index '{}' in rewrite template '{}'",
                buffer, template
            ))
        })?;
        indexes.push(index);
    }
    Ok(indexes)
}

fn explicit_group_count(pattern: &str) -> Option<usize> {
    let regex = Regex::new(pattern).ok()?;
    Some(regex.capture_names().count().saturating_sub(1))
}

fn validate_rewrite_templates(
    rewrite: &JsonMap<String, Value>,
    matchers: &JsonMap<String, Value>,
) -> Result<(), RouteError> {
    let matched_fields = matchers_by_field(matchers);
    for (key, value) in rewrite {
        let template = extract_string(value.clone());
        if template.is_empty() {
            continue;
        }
        let indexes = rewrite_capture_indexes(&template)?;
        if indexes.is_empty() {
            continue;
        }
        let canonical = canonical_route_key(key);
        let Some(field) = match_pattern_field(&canonical) else {
            continue;
        };
        let Some(pattern) = matched_fields.get(field) else {
            continue;
        };
        if !pattern.chars().any(|c| REGEX_HINT_CHARS.contains(&c)) {
            continue;
        }
        if let Some(groups) = explicit_group_count(pattern) {
            for index in indexes {
                if index > groups {
                    return Err(RouteError::new(format!(
                        "Rewrite \"{}\" references {{{}}} but match pattern \"{}\" only has {} capture group(s)",
                        key, index, pattern, groups
                    )));
                }
            }
        }
    }
    Ok(())
}

fn value_from_trunks(trunks: &[RouteTrunkDocument]) -> Option<Value> {
    if trunks.is_empty() {
        None
    } else {
        Some(json!(trunks))
    }
}

fn resolve_trunk_id(lookup: &HashMap<String, i64>, name: Option<&str>) -> Option<i64> {
    name.and_then(|raw| {
        lookup
            .get(raw)
            .copied()
            .or_else(|| lookup.get(&raw.to_ascii_lowercase()).copied())
    })
}

fn validate_target_trunks(
    doc: &RouteDocument,
    trunk_lookup: &HashMap<String, i64>,
) -> Result<(), RouteError> {
    if !matches!(doc.action.target_type, RouteTargetKind::SipTrunk) {
        return Ok(());
    }
    for trunk in &doc.action.trunks {
        if trunk.name.trim().is_empty() {
            return Err(RouteError::new("Target trunk name cannot be empty"));
        }
        if resolve_trunk_id(trunk_lookup, Some(trunk.name.as_str())).is_none() {
            return Err(RouteError::new(format!(
                "Target trunk \"{}\" was not found",
                trunk.name
            )));
        }
    }
    Ok(())
}

fn build_trunk_name_lookup(trunks: &[SipTrunkModel]) -> HashMap<String, i64> {
    let mut map = HashMap::new();
    for trunk in trunks {
        map.insert(trunk.name.clone(), trunk.id);
        map.insert(trunk.name.to_ascii_lowercase(), trunk.id);
    }
    map
}

fn notes_value(notes: &[String]) -> Option<Value> {
    if notes.is_empty() {
        None
    } else {
        Some(json!(notes))
    }
}

async fn generate_clone_name(db: &DatabaseConnection, original: &str) -> Result<String, DbErr> {
    let trimmed = original.trim();
    let base = if trimmed.is_empty() {
        "Route copy".to_string()
    } else {
        format!("{trimmed} (copy)")
    };

    let mut candidate = base.clone();
    let mut suffix = 2;
    loop {
        let existing = RoutingEntity::find()
            .filter(RoutingColumn::Name.eq(candidate.clone()))
            .one(db)
            .await?;
        if existing.is_none() {
            return Ok(candidate);
        }
        candidate = format!("{base} {suffix}");
        suffix += 1;
    }
}

async fn load_trunks(db: &DatabaseConnection) -> Result<Vec<SipTrunkModel>, DbErr> {
    SipTrunkEntity::find()
        .order_by_asc(SipTrunkColumn::Name)
        .all(db)
        .await
}

async fn load_catalogs(state: &ConsoleState) -> crate::console::catalog::ForwardingCatalog {
    match crate::console::catalog::load_proxy_config(state.app_state().as_ref()) {
        Some(proxy_config) => {
            let realtime_presets = state
                .app_state()
                .and_then(|app| app.config().realtime.clone())
                .unwrap_or_default();
            let store = state.app_state().and_then(|app| {
                let config = app.config();
                if config.proxy.use_db_config() {
                    Some(crate::config_store::GeneratedConfigStore::from_config(
                        config,
                        app.db(),
                    ))
                } else {
                    None
                }
            });
            let catalog = crate::console::catalog::build_forwarding_catalog_opt(
                &proxy_config,
                store.as_ref(),
                &realtime_presets,
            )
            .await;
            tracing::info!(
                queue_count = catalog.queues.len(),
                ivr_count = catalog.ivr_projects.len(),
                realtime_count = catalog.realtime_presets.len(),
                "load_catalogs: scanned catalogs for routing form"
            );
            catalog
        }
        None => {
            tracing::warn!("load_catalogs: app_state not available, returning empty catalogs");
            crate::console::catalog::ForwardingCatalog::empty()
        }
    }
}

fn build_trunk_options(trunks: &[SipTrunkModel]) -> Vec<Value> {
    trunks
        .iter()
        .map(|trunk| {
            json!({
                "id": trunk.id,
                "name": trunk.name,
                "display_name": trunk
                    .display_name
                    .clone()
                    .unwrap_or_else(|| trunk.name.clone()),
                "carrier": trunk.carrier.clone().unwrap_or_default(),
                "status": trunk.status,
                "direction": trunk.direction,
            })
        })
        .collect()
}

fn build_route_console_payload(
    state: &ConsoleState,
    doc: &RouteDocument,
    model: &RoutingModel,
) -> Value {
    let status = if doc.disabled { "paused" } else { "active" };
    let source_context = if doc.source_trunk.is_some() || model.source_trunk_id.is_some() {
        "from_trunk"
    } else {
        "any"
    };
    json!({
        "id": model.id,
        "name": doc.name,
        "description": doc.description.clone().unwrap_or_default(),
        "owner": doc.owner.clone().unwrap_or_default(),
        "source_context": source_context,
        "direction": doc.direction,
        "priority": doc.priority,
        "disabled": doc.disabled,
        "match": doc.matchers.clone(),
        "rewrite": doc.rewrite.clone(),
        "action": {
            "select": doc.action.select,
            "hash_key": doc.action.hash_key.clone(),
            "trunks": doc.action.trunks.clone(),
            "target_type": doc.action.target_type,
            "queue_file": doc.action.queue_file.clone(),
            "voicemail_extension": doc.action.voicemail_extension.clone(),
            "ivr_file": doc.action.ivr_file.clone(),
            "realtime_preset": doc.action.realtime_preset.clone(),
        },
        "source_trunk": doc.source_trunk.clone(),
        "target_trunks": doc.action.trunks.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
        "notes": doc.notes.clone(),
        "created_at": model.created_at.to_rfc3339(),
        "last_modified": model.updated_at.to_rfc3339(),
        "last_deploy": model.last_deployed_at.map(|t|t.to_rfc3339()),
        "status": status,
        "detail_url": state.url_for(&format!("/routing/{}", model.id)),
        "edit_url": state.url_for(&format!("/routing/{}", model.id)),
        "delete_url": state.url_for(&format!("/routing/{}", model.id)),
        "toggle_url": state.url_for(&format!("/routing/{}/toggle", model.id)),
        "clone_url": state.url_for(&format!("/routing/{}/clone", model.id)),
    })
}

fn build_routes_summary(routes: &[RoutingModel]) -> Value {
    let total_routes = routes.len();
    let active_routes = routes.iter().filter(|route| route.is_active).count();
    let last_deploy = routes
        .iter()
        .filter_map(|route| route.last_deployed_at)
        .max()
        .map(|t| t.to_rfc3339());

    json!({
        "total_routes": total_routes,
        "active_routes": active_routes,
        "last_deploy": last_deploy,
    })
}

fn selection_algorithms() -> Vec<Value> {
    RoutingSelectionStrategy::iter()
        .map(|strategy| {
            let label = match strategy {
                RoutingSelectionStrategy::RoundRobin => "Round robin",
                RoutingSelectionStrategy::Weighted => "Weighted",
                RoutingSelectionStrategy::Hash => "Deterministic hash",
            };
            json!({
                "value": strategy.as_str(),
                "label": label,
            })
        })
        .collect()
}

fn selection_algorithms_value() -> Value {
    Value::Array(selection_algorithms())
}

fn direction_options_value() -> Value {
    json!(
        RoutingDirection::iter()
            .map(|direction| direction.as_str())
            .collect::<Vec<_>>()
    )
}

fn status_options_value() -> Value {
    json!([
        {"value": false, "label": "Active"},
        {"value": true, "label": "Paused"},
    ])
}

#[allow(clippy::too_many_arguments)]
fn render_route_form(
    state: &ConsoleState,
    mode: &str,
    doc: &RouteDocument,
    trunks: &[SipTrunkModel],
    forwarding_catalog: &crate::console::catalog::ForwardingCatalog,
    error_message: Option<String>,
    form_action: String,
    headers: &HeaderMap,
    current_user: &serde_json::Value,
) -> Response {
    let route_value = serde_json::to_value(doc).unwrap_or(Value::Null);
    let trunk_options = Value::Array(build_trunk_options(trunks));
    let selection_algorithms = selection_algorithms_value();
    let direction_options = direction_options_value();
    let status_options = status_options_value();
    let submit_label = if mode == "edit" {
        "Save changes"
    } else {
        "Create routing rule"
    };
    let page_title = if mode == "edit" {
        format!("Edit routing · {}", doc.display_label(doc.id))
    } else {
        "Create routing rule".to_string()
    };

    let script_path = if mode == "edit" {
        if let Some(id) = doc.id {
            format!("{}/routing/{}", state.base_path(), id)
        } else {
            format!("{}/routing/edit", state.base_path())
        }
    } else {
        format!("{}/routing/new", state.base_path())
    };

    state.render_with_headers(
        "console/routing_form.html",
        json!({
            "nav_active": "routing",
            "mode": mode,
            "page_title": page_title,
            "submit_label": submit_label,
            "route_data": route_value,
            "trunk_options": trunk_options,
            "forwarding_catalog": forwarding_catalog,
            "selection_algorithms": selection_algorithms,
            "direction_options": direction_options,
            "status_options": status_options,
            "form_action": form_action,
            "back_url": state.url_for("/routing"),
            "error_message": error_message,
            "addon_scripts": state.get_injected_scripts(&script_path),
            "current_user": current_user,
        }),
        headers,
    )
}

fn apply_document_to_active(
    active: &mut RoutingActiveModel,
    doc: &RouteDocument,
    trunk_lookup: &HashMap<String, i64>,
    now: DateTime<Utc>,
) {
    active.name = Set(doc.name.clone());
    active.description = Set(doc.description.clone());
    active.owner = Set(doc.owner.clone());
    active.direction = Set(doc.direction);
    active.priority = Set(doc.priority);
    active.is_active = Set(!doc.disabled);
    active.selection_strategy = Set(doc.action.select);
    active.hash_key = Set(doc.action.hash_key.clone());
    active.header_filters = Set(value_from_map(&doc.matchers));
    active.rewrite_rules = Set(value_from_map(&doc.rewrite));
    active.target_trunks = Set(value_from_trunks(&doc.action.trunks));
    active.source_trunk_id = Set(resolve_trunk_id(trunk_lookup, doc.source_trunk.as_deref()));
    let default_target = doc.action.trunks.first().map(|t| t.name.as_str());
    active.default_trunk_id = Set(resolve_trunk_id(trunk_lookup, default_target));
    active.notes = Set(notes_value(&doc.notes));
    let metadata = doc.metadata_value();
    active.metadata = Set(if metadata.is_null() {
        None
    } else {
        Some(metadata)
    });
    active.updated_at = Set(now);
}

pub async fn page_routing(
    State(state): State<Arc<ConsoleState>>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
) -> Response {
    let db = state.db();
    let trunk_options = match load_trunks(db).await {
        Ok(trunks) => Value::Array(build_trunk_options(&trunks)),
        Err(err) => {
            warn!("failed to load trunks for routing filters: {}", err);
            Value::Array(vec![])
        }
    };

    let current_user = state.build_current_user_ctx(&user).await;

    let has_file_routes = state
        .app_state()
        .map(|app| {
            app.sip_server()
                .inner
                .data_context
                .routes_snapshot()
                .iter()
                .any(|r| matches!(r.origin, ConfigOrigin::File(_)))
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
    let catalog = load_catalogs(state.as_ref()).await;

    state.render_with_headers(
        "console/routing.html",
        json!({
            "nav_active": "routing",
            "filters": {
                "trunks": trunk_options,
                "selection_algorithms": selection_algorithms_value(),
                "direction_options": direction_options_value(),
                "status_options": status_options_value(),
            },
            "forwarding_catalog": catalog,
            "create_url": state.url_for("/routing/new"),
            "current_user": current_user,
            "has_file_routes": has_file_routes,
            "ami_endpoint": ami_endpoint,
            "is_cluster": is_cluster,
        }),
        &headers,
    )
}

pub(crate) async fn query_routing(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_): AuthRequired,
    Json(payload): Json<forms::ListQuery<QueryRoutingFilters>>,
) -> Response {
    let db = state.db();
    let mut selector = RoutingEntity::find()
        .order_by_desc(RoutingColumn::Priority)
        .order_by_asc(RoutingColumn::Name);

    if let Some(filters) = &payload.filters {
        if let Some(ref raw_q) = filters.q {
            let trimmed = raw_q.trim();
            if !trimmed.is_empty() {
                let mut condition = Condition::any();
                condition = condition.add(RoutingColumn::Name.contains(trimmed));
                condition = condition.add(RoutingColumn::Description.contains(trimmed));
                condition = condition.add(RoutingColumn::Owner.contains(trimmed));
                selector = selector.filter(condition);
            }
        }

        if let Some(ref raw_source) = filters.source_context {
            match raw_source.trim().to_ascii_lowercase().as_str() {
                "from_trunk" => {
                    selector = selector.filter(RoutingColumn::SourceTrunkId.is_not_null());
                }
                "internal" | "any" => {
                    selector = selector.filter(RoutingColumn::SourceTrunkId.is_null());
                }
                _ => {}
            }
        }

        if let Some(ref raw_status) = filters.status {
            match raw_status.trim().to_ascii_lowercase().as_str() {
                "active" => selector = selector.filter(RoutingColumn::IsActive.eq(true)),
                "paused" | "disabled" => {
                    selector = selector.filter(RoutingColumn::IsActive.eq(false))
                }
                _ => {}
            }
        }

        if let Some(ref raw_selection) = filters.selection {
            let strategy = normalize_selection(Some(raw_selection.clone()));
            selector = selector.filter(RoutingColumn::SelectionStrategy.eq(strategy));
        }

        if let Some(ref owner) = filters.owner {
            let trimmed = owner.trim();
            if !trimmed.is_empty() {
                selector = selector.filter(RoutingColumn::Owner.contains(trimmed));
            }
        }
    }

    let trunks = match load_trunks(db).await {
        Ok(trunks) => trunks,
        Err(err) => {
            warn!("failed to load trunks for routing query: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to load routing data: {}", err)})),
            )
                .into_response();
        }
    };
    let trunk_map: HashMap<i64, SipTrunkModel> =
        trunks.iter().cloned().map(|t| (t.id, t)).collect();

    let summary_routes = match selector.clone().all(db).await {
        Ok(list) => list,
        Err(err) => {
            warn!("failed to load routes for summary: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to load routing data: {}", err)})),
            )
                .into_response();
        }
    };

    let (_, per_page) = payload.normalize();
    let paginator = selector.clone().paginate(db, per_page);
    let pagination = match forms::paginate(paginator, &payload).await {
        Ok(pagination) => pagination,
        Err(err) => {
            warn!("failed to paginate routing list: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to load routing data: {}", err)})),
            )
                .into_response();
        }
    };

    let items: Vec<Value> = pagination
        .items
        .into_iter()
        .map(|model| {
            let mut doc = RouteDocument::from_model(&model);
            doc.apply_trunk_context(&model, &trunk_map);
            build_route_console_payload(state.as_ref(), &doc, &model)
        })
        .collect();

    // Issue #179: collect file-sourced routes from in-memory snapshot
    let file_routes: Vec<Value> = if let Some(app_state) = state.app_state() {
        let snapshot = app_state.sip_server().inner.data_context.routes_snapshot();
        let mut file_items: Vec<Value> = snapshot
            .into_iter()
            .filter_map(|route| {
                if let ConfigOrigin::File(ref path) = route.origin {
                    let action_payload =
                        serde_json::to_value(&route.action).unwrap_or_else(|_| json!({}));
                    let source_context = if !route.source_trunks.is_empty() {
                        "from_trunk"
                    } else {
                        "any"
                    };
                    Some(json!({
                        "id": null,
                        "name": route.name,
                        "description": route.description,
                        "priority": route.priority,
                        "source_context": source_context,
                        "disabled": route.disabled.unwrap_or(false),
                        "source": "file",
                        "source_file": path,
                        "readonly": true,
                        "match": route.match_conditions,
                        "rewrite": route.rewrite,
                        "action": action_payload,
                        "source_trunk": route.source_trunks.first().cloned().unwrap_or_default(),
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
        "page": pagination.current_page,
        "per_page": pagination.per_page,
        "total_pages": pagination.total_pages,
        "total_items": pagination.total_items,
        "items": items,
        "file_routes": file_routes,
        "summary": build_routes_summary(&summary_routes),
        "filters": {
            "trunks": build_trunk_options(&trunks),
            "selection_algorithms": selection_algorithms(),
            "direction_options": direction_options_value(),
            "status_options": status_options_value(),
        },
    }))
    .into_response()
}

pub async fn page_routing_create(
    State(state): State<Arc<ConsoleState>>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
) -> Response {
    let db = state.db();
    let trunks = match load_trunks(db).await {
        Ok(list) => list,
        Err(err) => {
            warn!("failed to load trunks for route create page: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to load routing form: {}", err),
            )
                .into_response();
        }
    };

    let catalog = load_catalogs(state.as_ref()).await;
    let current_user = state.build_current_user_ctx(&user).await;

    let doc = RouteDocument::default();
    render_route_form(
        state.as_ref(),
        "create",
        &doc,
        &trunks,
        &catalog,
        None,
        state.api_url_for("/routing"),
        &headers,
        &current_user,
    )
}

pub async fn page_routing_edit(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    headers: HeaderMap,
    AuthRequired(user): AuthRequired,
) -> Response {
    let db = state.db();
    let model = crate::console::config_helpers::find_or_404!(RoutingEntity, id, db, "Route");

    let trunks = match load_trunks(db).await {
        Ok(list) => list,
        Err(err) => {
            warn!("failed to load trunks for route edit page: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to load routing form: {}", err),
            )
                .into_response();
        }
    };

    let trunk_map: HashMap<i64, SipTrunkModel> = trunks
        .iter()
        .cloned()
        .map(|trunk| (trunk.id, trunk))
        .collect();

    let catalog = load_catalogs(state.as_ref()).await;
    let current_user = state.build_current_user_ctx(&user).await;

    let mut doc = RouteDocument::from_model(&model);
    doc.apply_trunk_context(&model, &trunk_map);

    render_route_form(
        state.as_ref(),
        "edit",
        &doc,
        &trunks,
        &catalog,
        None,
        state.api_url_for(&format!("/routing/{}", id)),
        &headers,
        &current_user,
    )
}

pub async fn route_detail_data(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_): AuthRequired,
) -> Response {
    let db = state.db();
    let model = crate::console::config_helpers::find_or_404!(RoutingEntity, id, db, "Route");

    let trunks = match load_trunks(db).await {
        Ok(list) => list,
        Err(err) => {
            warn!("failed to load trunks for route detail {}: {}", id, err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to load routing data: {}", err)})),
            )
                .into_response();
        }
    };

    let catalog = load_catalogs(state.as_ref()).await;

    let trunk_map: HashMap<i64, SipTrunkModel> =
        trunks.iter().cloned().map(|t| (t.id, t)).collect();
    let mut doc = RouteDocument::from_model(&model);
    doc.apply_trunk_context(&model, &trunk_map);

    Json(json!({
        "route": doc,
        "trunk_options": build_trunk_options(&trunks),
        "forwarding_catalog": catalog,
        "selection_algorithms": selection_algorithms(),
        "direction_options": direction_options_value(),
        "status_options": status_options_value(),
        "meta": {
            "update_url": state.url_for(&format!("/routing/{}", id)),
            "delete_url": state.url_for(&format!("/routing/{}", id)),
            "detail_url": state.url_for(&format!("/routing/{}", id)),
            "toggle_url": state.url_for(&format!("/routing/{}/toggle", id)),
            "clone_url": state.url_for(&format!("/routing/{}/clone", id)),
        }
    }))
    .into_response()
}

pub async fn clone_routing(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_): AuthRequired,
) -> Response {
    let db = state.db();
    let model = crate::console::config_helpers::find_or_404!(RoutingEntity, id, db, "Route");

    let mut doc = RouteDocument::from_model(&model);
    doc.id = None;

    let name = match generate_clone_name(db, &doc.name).await {
        Ok(name) => name,
        Err(err) => {
            warn!("failed to generate clone name for route {}: {}", id, err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to clone routing rule: {}", err)})),
            )
                .into_response();
        }
    };
    doc.name = name;
    doc.ensure_consistency();

    if let Err(err) = doc.validate() {
        return bad_request(err.message().to_string());
    }

    let trunks = match load_trunks(db).await {
        Ok(list) => list,
        Err(err) => {
            warn!("failed to load trunks for route clone {}: {}", id, err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to clone routing rule: {}", err)})),
            )
                .into_response();
        }
    };
    let trunk_lookup = build_trunk_name_lookup(&trunks);

    let _catalog = load_catalogs(state.as_ref()).await;

    doc.source_trunk = sanitize_optional_string(doc.source_trunk.take());
    if let Some(ref name) = doc.source_trunk
        && resolve_trunk_id(&trunk_lookup, Some(name.as_str())).is_none()
    {
        return bad_request(format!("Source trunk \"{}\" was not found", name));
    }

    let tx = match db.begin().await {
        Ok(tx) => tx,
        Err(err) => {
            warn!(
                "failed to start transaction for route clone {}: {}",
                id, err
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to clone routing rule: {}", err)})),
            )
                .into_response();
        }
    };

    let now = Utc::now();
    let mut active = RoutingActiveModel {
        created_at: Set(now),
        ..Default::default()
    };
    apply_document_to_active(&mut active, &doc, &trunk_lookup, now);

    let new_model = match active.insert(&tx).await {
        Ok(model) => model,
        Err(err) => {
            warn!("failed to insert cloned routing rule from {}: {}", id, err);
            let _ = tx.rollback().await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to clone routing rule: {}", err)})),
            )
                .into_response();
        }
    };

    if let Err(err) = tx.commit().await {
        warn!("failed to commit cloned routing rule from {}: {}", id, err);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"message": format!("Failed to clone routing rule: {}", err)})),
        )
            .into_response();
    }

    Json(json!({"status": "ok", "id": new_model.id, "name": new_model.name})).into_response()
}

pub async fn toggle_routing(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(_): AuthRequired,
) -> Response {
    let db = state.db();
    let model = crate::console::config_helpers::find_or_404!(RoutingEntity, id, db, "Route");

    let mut doc = RouteDocument::from_model(&model);
    doc.disabled = !doc.disabled;
    doc.ensure_consistency();

    let new_is_active = !model.is_active;
    let mut active: RoutingActiveModel = model.into();
    active.is_active = Set(new_is_active);
    active.updated_at = Set(Utc::now());
    let metadata = doc.metadata_value();
    active.metadata = Set(if metadata.is_null() {
        None
    } else {
        Some(metadata)
    });

    match active.update(db).await {
        Ok(updated) => {
            let disabled = !updated.is_active;
            // Pause/resume must go through the same reload flow as
            // create/update/delete so the UI prompts for a routes reload.
            state.mark_pending_reload(ReloadTarget::Routes);
            Json(json!({
                "status": "ok",
                "id": id,
                "disabled": disabled,
                "is_active": updated.is_active,
            }))
            .into_response()
        }
        Err(err) => {
            warn!("failed to toggle routing rule {}: {}", id, err);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to toggle routing rule: {}", err)})),
            )
                .into_response()
        }
    }
}

pub(crate) async fn create_routing(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(mut doc): Json<RouteDocument>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "routes", "write").await {
        return resp;
    }
    let db = state.db();
    doc.id = None;
    doc.ensure_consistency();

    if let Err(err) = doc.validate() {
        return bad_request(err.message().to_string());
    }

    let trunks = match load_trunks(db).await {
        Ok(list) => list,
        Err(err) => {
            warn!("failed to load trunks for route create: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to create routing rule: {}", err)})),
            )
                .into_response();
        }
    };

    let trunk_lookup = build_trunk_name_lookup(&trunks);
    doc.source_trunk = sanitize_optional_string(doc.source_trunk.take());
    if let Some(ref name) = doc.source_trunk
        && resolve_trunk_id(&trunk_lookup, Some(name.as_str())).is_none()
    {
        return bad_request(format!("Source trunk \"{}\" was not found", name));
    }
    if let Err(err) = validate_target_trunks(&doc, &trunk_lookup) {
        return bad_request(err.message().to_string());
    }

    let tx = match db.begin().await {
        Ok(tx) => tx,
        Err(err) => {
            warn!("failed to start transaction for route create: {}", err);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to create routing rule: {}", err)})),
            )
                .into_response();
        }
    };

    match RoutingEntity::find()
        .filter(RoutingColumn::Name.eq(doc.name.clone()))
        .one(&tx)
        .await
    {
        Ok(Some(_)) => {
            let _ = tx.rollback().await;
            return bad_request("Route name already exists");
        }
        Ok(None) => {}
        Err(err) => {
            warn!("failed to check route uniqueness: {}", err);
            let _ = tx.rollback().await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to create routing rule: {}", err)})),
            )
                .into_response();
        }
    }

    let now = Utc::now();
    let mut active = RoutingActiveModel {
        created_at: Set(now),
        ..Default::default()
    };
    apply_document_to_active(&mut active, &doc, &trunk_lookup, now);

    let model = match active.insert(&tx).await {
        Ok(model) => model,
        Err(err) => {
            warn!("failed to insert routing rule {}: {}", doc.name, err);
            let _ = tx.rollback().await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to create routing rule: {}", err)})),
            )
                .into_response();
        }
    };

    if let Err(err) = tx.commit().await {
        warn!("failed to commit routing rule create {}: {}", doc.name, err);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"message": format!("Failed to create routing rule: {}", err)})),
        )
            .into_response();
    }

    state.mark_pending_reload(ReloadTarget::Routes);
    Json(json!({"status": "ok", "id": model.id})).into_response()
}

pub(crate) async fn update_routing(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(mut doc): Json<RouteDocument>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "routes", "write").await {
        return resp;
    }
    let db = state.db();

    let model = find_or_404!(RoutingEntity, id, db, "Route");

    let trunks = match load_trunks(db).await {
        Ok(list) => list,
        Err(err) => {
            warn!("failed to load trunks for route update: {}", err);
            return internal_error(format!("Failed to update routing rule: {}", err));
        }
    };

    let trunk_lookup = build_trunk_name_lookup(&trunks);

    doc.id = Some(id);
    doc.ensure_consistency();

    if let Err(err) = doc.validate() {
        return bad_request(err.message().to_string());
    }

    doc.source_trunk = sanitize_optional_string(doc.source_trunk.take());
    if let Some(ref name) = doc.source_trunk
        && resolve_trunk_id(&trunk_lookup, Some(name.as_str())).is_none()
    {
        return bad_request(format!("Source trunk \"{}\" was not found", name));
    }
    if let Err(err) = validate_target_trunks(&doc, &trunk_lookup) {
        return bad_request(err.message().to_string());
    }

    let tx = match db.begin().await {
        Ok(tx) => tx,
        Err(err) => {
            warn!(
                "failed to start transaction for route update {}: {}",
                id, err
            );
            return internal_error(format!("Failed to update routing rule: {}", err));
        }
    };

    match RoutingEntity::find()
        .filter(RoutingColumn::Name.eq(doc.name.clone()))
        .one(&tx)
        .await
    {
        Ok(Some(existing)) if existing.id != id => {
            let _ = tx.rollback().await;
            return bad_request("Route name already exists");
        }
        Ok(_) => {}
        Err(err) => {
            warn!(
                "failed to check route uniqueness for update {}: {}",
                id, err
            );
            let _ = tx.rollback().await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": format!("Failed to update routing rule: {}", err)})),
            )
                .into_response();
        }
    }

    let mut active: RoutingActiveModel = model.clone().into();
    let now = Utc::now();
    apply_document_to_active(&mut active, &doc, &trunk_lookup, now);

    if let Err(err) = active.update(&tx).await {
        warn!("failed to update routing rule {}: {}", id, err);
        let _ = tx.rollback().await;
        return internal_error(format!("Failed to update routing rule: {}", err));
    }

    if let Err(err) = tx.commit().await {
        warn!("failed to commit routing rule update {}: {}", id, err);
        return internal_error(format!("Failed to update routing rule: {}", err));
    }

    // Issue #175: mark routes as pending reload.
    state.mark_pending_reload(ReloadTarget::Routes);
    Json(json!({"status": "ok", "id": id})).into_response()
}

#[derive(Deserialize)]
pub struct ImportRoutingPayload {
    csv: String,
    /// Validate and report only; write nothing.
    #[serde(default)]
    dry_run: bool,
}

/// Import routes from CSV text. All-or-nothing: one bad row and nothing is
/// written. A dry run reports exactly what the import would do, the prefix
/// containments the imported rules take part in included.
pub async fn import_routing(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Json(payload): Json<ImportRoutingPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "routes", "write").await {
        return resp;
    }
    let table = match csv::parse_csv(&payload.csv) {
        Ok(table) => table,
        Err(message) => return bad_request(message),
    };
    let unknown: Vec<String> = table
        .columns
        .iter()
        .filter(|column| !csv::is_known_column(column))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        return bad_request(format!("Unknown column(s): {}", unknown.join(", ")));
    }

    let db = state.db();
    let trunks = match load_trunks(db).await {
        Ok(list) => list,
        Err(err) => {
            warn!("failed to load trunks for route import: {}", err);
            return internal_error(format!("Failed to import routing rules: {}", err));
        }
    };
    let trunk_lookup = build_trunk_name_lookup(&trunks);
    let models = match load_routes_by_id(db).await {
        Ok(list) => list,
        Err(err) => {
            warn!("failed to load routes for import: {}", err);
            return internal_error(format!("Failed to import routing rules: {}", err));
        }
    };
    let stored: HashMap<&str, &RoutingModel> = models
        .iter()
        .map(|model| (model.name.as_str(), model))
        .collect();

    let mut errors: Vec<Value> = Vec::new();
    let mut imported_names: HashSet<String> = HashSet::new();
    let mut imports: Vec<RouteDocument> = Vec::new();
    for (line, row) in &table.rows {
        let name = row.get("name").cloned().unwrap_or_default();
        // Each imported document passes the same checks as a saved route.
        let outcome = if !imported_names.insert(name.clone()) {
            Err("the same name appears twice in this file".to_string())
        } else {
            let base = match stored.get(name.as_str()) {
                Some(model) => RouteDocument::from_model(model),
                None => RouteDocument::default(),
            };
            csv::apply_row(base, row).and_then(|mut doc| {
                doc.ensure_consistency();
                doc.validate().map_err(|err| err.message().to_string())?;
                doc.source_trunk = sanitize_optional_string(doc.source_trunk.take());
                if let Some(source) = doc.source_trunk.as_deref()
                    && resolve_trunk_id(&trunk_lookup, Some(source)).is_none()
                {
                    return Err(format!("Source trunk \"{}\" was not found", source));
                }
                validate_target_trunks(&doc, &trunk_lookup)
                    .map_err(|err| err.message().to_string())?;
                Ok(doc)
            })
        };
        match outcome {
            Ok(doc) => imports.push(doc),
            Err(message) => errors.push(json!({"row": line, "name": name, "message": message})),
        }
    }
    if !errors.is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"status": "error", "applied": false, "errors": errors})),
        )
            .into_response();
    }

    // The prefix rules as they will stand: the stored routes with the
    // imported ones in their place (an updated route keeps its position, a
    // new one comes last).
    let mut after: Vec<RouteDocument> = models
        .iter()
        .filter(|model| !imported_names.contains(&model.name))
        .map(RouteDocument::from_model)
        .collect();
    after.extend(imports.iter().cloned());
    let relations: Vec<PrefixContainment> = prefix_containment(&prefix_facts(&after))
        .into_iter()
        .filter(|relation| {
            imported_names.contains(&relation.wider.name)
                || imported_names.contains(&relation.narrower.name)
        })
        .collect();

    let created = imports.iter().filter(|doc| doc.id.is_none()).count();
    let updated = imports.len() - created;
    let summary = json!({
        "status": "ok",
        "dry_run": payload.dry_run,
        "created": created,
        "updated": updated,
        "errors": [],
        "relations": relations,
    });
    if payload.dry_run {
        return Json(summary).into_response();
    }

    let tx = match db.begin().await {
        Ok(tx) => tx,
        Err(err) => {
            warn!("failed to start transaction for route import: {}", err);
            return internal_error(format!("Failed to import routing rules: {}", err));
        }
    };
    for doc in &imports {
        let now = Utc::now();
        let saved = match doc.id {
            Some(id) => {
                let Some(model) = models.iter().find(|model| model.id == id) else {
                    continue;
                };
                let mut active: RoutingActiveModel = model.clone().into();
                apply_document_to_active(&mut active, doc, &trunk_lookup, now);
                active.update(&tx).await.map(|_| ())
            }
            None => {
                let mut active = RoutingActiveModel {
                    created_at: Set(now),
                    ..Default::default()
                };
                apply_document_to_active(&mut active, doc, &trunk_lookup, now);
                active.insert(&tx).await.map(|_| ())
            }
        };
        if let Err(err) = saved {
            warn!("failed to import routing rule {}: {}", doc.name, err);
            let _ = tx.rollback().await;
            return internal_error(format!(
                "Failed to import routing rules ({}): {}; nothing was written",
                doc.name, err
            ));
        }
    }
    if let Err(err) = tx.commit().await {
        warn!("failed to commit route import: {}", err);
        return internal_error(format!("Failed to import routing rules: {}", err));
    }
    state.mark_pending_reload(ReloadTarget::Routes);
    Json(summary).into_response()
}

/// Every route as CSV (the full column set — see [`csv`]).
pub async fn export_routing_csv(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "routes", "read").await {
        return resp;
    }
    let models = match RoutingEntity::find()
        .order_by_desc(RoutingColumn::Priority)
        .order_by_asc(RoutingColumn::Name)
        .all(state.db())
        .await
    {
        Ok(list) => list,
        Err(err) => {
            warn!("failed to load routes for export: {}", err);
            return internal_error(format!("Failed to export routing rules: {}", err));
        }
    };
    let docs: Vec<RouteDocument> = models.iter().map(RouteDocument::from_model).collect();
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/csv; charset=utf-8")
        .header(CONTENT_DISPOSITION, "attachment; filename=\"routes.csv\"")
        .body(Body::from(csv::export_csv(&docs)))
        .unwrap_or_else(|err| internal_error(format!("Failed to export routing rules: {}", err)))
}

#[derive(Deserialize)]
pub struct ContainmentQuery {
    /// A prefix being drafted, checked against the stored routes.
    prefix: Option<String>,
    /// The draft's priority (the routes' default when left out).
    priority: Option<i32>,
    /// The route being edited, left out of the stored set.
    exclude: Option<i64>,
}

/// Containments between the stored destination-prefix rules (active ones),
/// optionally with a drafted prefix. The draft is the rule without an id.
pub async fn get_routing_containment(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Query(query): Query<ContainmentQuery>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "routes", "read").await {
        return resp;
    }
    let models = match load_routes_by_id(state.db()).await {
        Ok(list) => list,
        Err(err) => {
            warn!("failed to load routes for containment: {}", err);
            return internal_error(format!("Failed to load routes: {}", err));
        }
    };
    let docs: Vec<RouteDocument> = models
        .iter()
        .filter(|model| Some(model.id) != query.exclude)
        .map(RouteDocument::from_model)
        .collect();
    let mut facts = prefix_facts(&docs);
    if let Some(prefix) = query
        .prefix
        .as_deref()
        .map(str::trim)
        .filter(|prefix| !prefix.is_empty())
    {
        facts.push(PrefixRuleFacts {
            id: None,
            name: String::new(),
            priority: query.priority.unwrap_or(DEFAULT_PRIORITY),
            prefix: prefix.to_string(),
            has_other_conditions: false,
        });
    }
    let relations = prefix_containment(&facts);
    let shadowed = relations
        .iter()
        .filter(|relation| relation.relation == PrefixRelation::Shadowed)
        .count();
    Json(json!({"relations": relations, "shadowed": shadowed})).into_response()
}

pub async fn delete_routing(
    AxumPath(id): AxumPath<i64>,
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "routes", "write").await {
        return resp;
    }
    let db = state.db();
    match RoutingEntity::delete_by_id(id).exec(db).await {
        Ok(result) => {
            if result.rows_affected == 0 {
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({"message": "Route not found"})),
                )
                    .into_response()
            } else {
                state.mark_pending_reload(ReloadTarget::Routes);
                Json(json!({"status": "ok", "rows_affected": result.rows_affected})).into_response()
            }
        }
        Err(err) => {
            warn!("failed to delete routing rule {}: {}", id, err);
            internal_error(format!("Failed to delete routing rule: {}", err))
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::console::handlers::test_helpers::{setup_state, superuser, unprivileged_user};

    use super::*;
    use crate::console::middleware::AuthRequired;
    use axum::{Json, extract::State, http::StatusCode};

    #[test]
    fn voicemail_shortcode_respects_commerce_and_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.proxy.generated_dir = dir.path().to_string_lossy().into_owned();
        let path = config.config_dir().join("voicemail.toml");
        assert_eq!(check_voicemail_shortcode(&config), "*97");
        for (content, expected) in [
            ("", "*97"),
            ("check_voicemail_number = \"*98\"", "*98"),
            ("check_voicemail_enabled = false", "*97"),
            ("check_voicemail_number = \"*98\"\ncheck_voicemail_enabled = false", "*98"),
            ("invalid toml", "*97"),
        ] {
            std::fs::write(&path, content).unwrap();
            assert_eq!(
                check_voicemail_shortcode(&config),
                if cfg!(feature = "commerce") { expected } else { "*97" }
            );
        }
    }

    #[tokio::test]
    async fn create_routing_denied_without_permission() {
        let state = setup_state().await;
        let user = unprivileged_user();
        let doc = RouteDocument {
            name: "test-route".into(),
            ..Default::default()
        };
        let resp = create_routing(State(state), AuthRequired(user), Json(doc)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn update_routing_denied_without_permission() {
        let state = setup_state().await;
        let user = unprivileged_user();
        let doc = RouteDocument {
            name: "test-route".into(),
            ..Default::default()
        };
        let resp = update_routing(
            AxumPath(999i64),
            State(state),
            AuthRequired(user),
            Json(doc),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn delete_routing_denied_without_permission() {
        let state = setup_state().await;
        let user = unprivileged_user();
        let resp = delete_routing(AxumPath(999i64), State(state), AuthRequired(user)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn create_routing_allowed_for_superuser() {
        let state = setup_state().await;
        let user = superuser();
        let doc = RouteDocument {
            name: "allowed-route".into(),
            ..Default::default()
        };
        let resp = create_routing(State(state), AuthRequired(user), Json(doc)).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn toggle_routing_marks_routes_pending_reload() {
        use sea_orm::ActiveModelTrait;

        let state = setup_state().await;
        let db = state.db();
        let model = RoutingActiveModel {
            name: Set("toggle-route".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert route");

        assert!(
            !state
                .pending_reload_targets()
                .contains(&ReloadTarget::Routes)
        );

        let resp = toggle_routing(
            AxumPath(model.id),
            State(state.clone()),
            AuthRequired(superuser()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        assert!(
            state
                .pending_reload_targets()
                .contains(&ReloadTarget::Routes),
            "toggling a route must mark routes pending reload"
        );
    }

    #[test]
    fn forwarding_catalog_queue_has_reference() {
        use crate::console::catalog::{ForwardingCatalog, ForwardingQueue};
        let catalog = ForwardingCatalog {
            queues: vec![ForwardingQueue {
                reference: "db-42".to_string(),
                name: "Customer calls back".to_string(),
                description: Some("Main support queue".to_string()),
            }],
            ivr_projects: vec![],
            realtime_presets: vec![],
        };
        assert_eq!(catalog.queues.len(), 1);
        assert_eq!(catalog.queues[0].reference, "db-42");
        assert_eq!(catalog.queues[0].name, "Customer calls back");
    }

    #[test]
    fn route_document_serialization_preserves_source_trunk_and_trunks() {
        let doc = RouteDocument {
            id: Some(1),
            name: "test-route".into(),
            description: Some("desc".into()),
            owner: Some("admin".into()),
            direction: RoutingDirection::Outbound,
            priority: 10,
            disabled: false,
            matchers: JsonMap::new(),
            rewrite: JsonMap::new(),
            action: RouteActionDocument {
                select: RoutingSelectionStrategy::RoundRobin,
                hash_key: None,
                trunks: vec![
                    RouteTrunkDocument {
                        name: "trunk-b".into(),
                        weight: 100,
                    },
                    RouteTrunkDocument {
                        name: "trunk-c".into(),
                        weight: 50,
                    },
                ],
                target_type: RouteTargetKind::SipTrunk,
                queue_file: None,
                voicemail_extension: None,
                ivr_file: None,
                realtime_preset: None,
            },
            source_trunk: Some("trunk-a".into()),
            notes: vec![],
        };

        let value = serde_json::to_value(&doc).unwrap();
        let obj = value.as_object().expect("value should be object");

        let source_trunk_val = obj
            .get("source_trunk")
            .expect("source_trunk key should exist");
        assert_eq!(source_trunk_val, &Value::String("trunk-a".into()));

        let action = obj
            .get("action")
            .expect("action key should exist")
            .as_object()
            .expect("action should be object");
        let trunks = action
            .get("trunks")
            .expect("action.trunks key should exist")
            .as_array()
            .expect("trunks should be array");
        assert_eq!(trunks.len(), 2);
        assert_eq!(trunks[0].get("name").unwrap().as_str().unwrap(), "trunk-b");
        assert_eq!(trunks[0].get("weight").unwrap().as_i64().unwrap(), 100);
        assert_eq!(trunks[1].get("name").unwrap().as_str().unwrap(), "trunk-c");
        assert_eq!(trunks[1].get("weight").unwrap().as_i64().unwrap(), 50);
        assert_eq!(
            action.get("target_type").unwrap().as_str().unwrap(),
            "sip_trunk"
        );
    }

    #[test]
    fn route_document_roundtrip_through_metadata() {
        let doc = RouteDocument {
            id: Some(1),
            name: "test-route".into(),
            description: Some("desc".into()),
            owner: Some("admin".into()),
            direction: RoutingDirection::Outbound,
            priority: 10,
            disabled: false,
            matchers: JsonMap::new(),
            rewrite: JsonMap::new(),
            action: RouteActionDocument {
                select: RoutingSelectionStrategy::RoundRobin,
                hash_key: None,
                trunks: vec![RouteTrunkDocument {
                    name: "trunk-b".into(),
                    weight: 100,
                }],
                target_type: RouteTargetKind::SipTrunk,
                queue_file: None,
                voicemail_extension: None,
                ivr_file: None,
                realtime_preset: None,
            },
            source_trunk: Some("trunk-a".into()),
            notes: vec![],
        };

        let metadata = doc.metadata_value();
        let doc2: RouteDocument = serde_json::from_value(metadata).unwrap();
        assert_eq!(doc2.source_trunk, Some("trunk-a".into()));
        assert_eq!(doc2.action.trunks.len(), 1);
        assert_eq!(doc2.action.trunks[0].name, "trunk-b");
        assert_eq!(doc2.action.trunks[0].weight, 100);
        assert_eq!(doc2.action.target_type, RouteTargetKind::SipTrunk);
    }

    #[test]
    fn realtime_document_roundtrip_and_validation() {
        let mut doc = RouteDocument {
            id: Some(2),
            name: "ai-route".into(),
            action: RouteActionDocument {
                target_type: RouteTargetKind::Realtime,
                realtime_preset: Some("support-bot".into()),
                ..Default::default()
            },
            ..Default::default()
        };

        doc.validate().expect("realtime preset present should pass");

        let doc2: RouteDocument = serde_json::from_value(doc.metadata_value()).unwrap();
        assert_eq!(doc2.action.target_type, RouteTargetKind::Realtime);
        assert_eq!(doc2.action.realtime_preset, Some("support-bot".into()));

        // ensure_consistency keeps the preset and clears sibling targets.
        doc.action.queue_file = Some("queues/leftover.toml".into());
        doc.action.trunks.push(RouteTrunkDocument {
            name: "trunk-x".into(),
            weight: 10,
        });
        doc.ensure_consistency();
        assert!(doc.action.queue_file.is_none());
        assert!(doc.action.trunks.is_empty());
        assert_eq!(
            doc.action.realtime_preset,
            Some("support-bot".into())
        );

        // Missing preset fails validation.
        let mut invalid = RouteDocument {
            name: "ai-route-broken".into(),
            action: RouteActionDocument {
                target_type: RouteTargetKind::Realtime,
                realtime_preset: None,
                ..Default::default()
            },
            ..Default::default()
        };
        invalid.ensure_consistency();
        let err = invalid
            .validate()
            .expect_err("realtime without preset must fail");
        assert!(err.message().contains("Realtime destination requires"));
    }

    fn doc_with_match_rewrite(
        matchers: JsonMap<String, Value>,
        rewrite: JsonMap<String, Value>,
    ) -> RouteDocument {
        RouteDocument {
            name: "validate-check".into(),
            matchers,
            rewrite,
            ..Default::default()
        }
    }

    #[test]
    fn validate_accepts_plain_literals_and_valid_regex() {
        let mut matchers = JsonMap::new();
        matchers.insert("to_user".into(), Value::String("1001".into()));
        matchers.insert("from_user".into(), Value::String("^86(\\d+)$".into()));
        let mut rewrite = JsonMap::new();
        rewrite.insert("to_user".into(), Value::String("0{1}".into()));
        doc_with_match_rewrite(matchers, rewrite)
            .validate()
            .expect("valid patterns should pass");
    }

    #[test]
    fn validate_rejects_invalid_match_regex() {
        let mut matchers = JsonMap::new();
        matchers.insert("to_user".into(), Value::String("^0(\\d+$".into()));
        let err = doc_with_match_rewrite(matchers, JsonMap::new())
            .validate()
            .expect_err("broken regex must fail validation");
        assert!(err.message().contains("Invalid regex"));
    }

    #[test]
    fn validate_rejects_bad_rewrite_placeholders() {
        let cases = [
            ("86{1", "Unclosed capture group placeholder"),
            ("86{}", "Empty capture group placeholder"),
            ("86{a}", "Invalid capture group index"),
        ];
        for (template, expected) in cases {
            let mut rewrite = JsonMap::new();
            rewrite.insert("to_user".into(), Value::String(template.into()));
            let err = doc_with_match_rewrite(JsonMap::new(), rewrite)
                .validate()
                .expect_err("bad placeholder must fail validation");
            assert!(
                err.message().contains(expected),
                "template '{}' should report '{}', got '{}'",
                template,
                expected,
                err.message()
            );
        }
    }

    #[test]
    fn validate_rejects_rewrite_group_out_of_range() {
        let mut matchers = JsonMap::new();
        matchers.insert("to_user".into(), Value::String("^0(\\d+)$".into()));
        let mut rewrite = JsonMap::new();
        rewrite.insert("to_user".into(), Value::String("86{2}".into()));
        let err = doc_with_match_rewrite(matchers.clone(), rewrite)
            .validate()
            .expect_err("out-of-range group must fail validation");
        assert!(err.message().contains("only has 1 capture group"));

        let mut ok_rewrite = JsonMap::new();
        ok_rewrite.insert("to_user".into(), Value::String("86{1}".into()));
        doc_with_match_rewrite(matchers, ok_rewrite)
            .validate()
            .expect("in-range group should pass");
    }

    #[tokio::test]
    async fn create_routing_rejects_unknown_target_trunk() {
        let state = setup_state().await;
        let user = superuser();
        let doc = RouteDocument {
            name: "bad-target-route".into(),
            matchers: JsonMap::new(),
            rewrite: JsonMap::new(),
            action: RouteActionDocument {
                trunks: vec![RouteTrunkDocument {
                    name: "no-such-trunk".into(),
                    weight: 0,
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        let resp = create_routing(State(state), AuthRequired(user), Json(doc)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn validate_treats_a_prefix_condition_as_a_literal_not_a_regex() {
        // `+86` is a prefix and an invalid regex: accepted as the former.
        for key in ["to_user_prefix", "To-User-Prefix"] {
            let mut matchers = JsonMap::new();
            matchers.insert(key.into(), Value::String("+86".into()));
            let mut rewrite = JsonMap::new();
            rewrite.insert("to_user".into(), Value::String("{1}".into()));
            doc_with_match_rewrite(matchers, rewrite)
                .validate()
                .unwrap_or_else(|error| panic!("{key}: {error:?}"));
        }
        // The skip is key-specific: the same value as a `to.user` pattern is
        // still compiled and rejected.
        let mut matchers = JsonMap::new();
        matchers.insert("to_user".into(), Value::String("+86".into()));
        let err = doc_with_match_rewrite(matchers, JsonMap::new())
            .validate()
            .expect_err("a broken to.user regex must still fail validation");
        assert!(err.message().contains("Invalid regex"));
    }

    #[tokio::test]
    async fn create_routing_persists_a_prefix_matcher_without_a_schema_change() {
        use crate::models::sip_trunk::ActiveModel as SipTrunkActiveModel;

        let state = setup_state().await;
        let db = state.db();
        SipTrunkActiveModel {
            name: Set("carrier-a".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert trunk");

        let payload = json!({
            "name": "international-to-carrier",
            "description": null,
            "owner": null,
            "direction": "outbound",
            "priority": 100,
            "disabled": false,
            "match": { "to_user_prefix": "+86" },
            "rewrite": { "to_user": "{1}" },
            "action": {
                "select": "roundrobin",
                "hash_key": null,
                "trunks": [{ "name": "carrier-a", "weight": 0 }],
                "target_type": "sip_trunk"
            },
            "source_trunk": null,
            "notes": []
        });
        let doc: RouteDocument =
            serde_json::from_value(payload).expect("payload should deserialize");
        let resp = create_routing(State(state.clone()), AuthRequired(superuser()), Json(doc)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let model = RoutingEntity::find()
            .filter(RoutingColumn::Name.eq("international-to-carrier"))
            .one(db)
            .await
            .expect("query route")
            .expect("route persisted");
        // The prefix lives in the existing match-filters column — no new column.
        let filters: Value = model.header_filters.clone().expect("match filters stored");
        assert_eq!(
            filters.get("to_user_prefix").and_then(|v| v.as_str()),
            Some("+86")
        );
        let rewrites: Value = model.rewrite_rules.clone().expect("rewrite rules stored");
        assert_eq!(rewrites.get("to_user").and_then(|v| v.as_str()), Some("{1}"));
    }

    #[tokio::test]
    async fn create_routing_accepts_quick_create_payload() {
        use crate::models::sip_trunk::ActiveModel as SipTrunkActiveModel;

        let state = setup_state().await;
        let db = state.db();
        SipTrunkActiveModel {
            name: Set("carrier-a".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert trunk");

        let payload = json!({
            "name": "strip-00-to-carrier",
            "description": null,
            "owner": null,
            "direction": "outbound",
            "priority": 100,
            "disabled": false,
            "match": { "to_user": "^00(\\d+)$" },
            "rewrite": { "to_user": "{1}" },
            "action": {
                "select": "roundrobin",
                "hash_key": null,
                "trunks": [{ "name": "carrier-a", "weight": 0 }],
                "target_type": "sip_trunk"
            },
            "source_trunk": null,
            "notes": []
        });
        let doc: RouteDocument =
            serde_json::from_value(payload).expect("quick create payload should deserialize");
        let resp = create_routing(State(state.clone()), AuthRequired(superuser()), Json(doc)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let model = RoutingEntity::find()
            .filter(RoutingColumn::Name.eq("strip-00-to-carrier"))
            .one(db)
            .await
            .expect("query route")
            .expect("quick-created route persisted");
        let filters: Value = model.header_filters.clone().expect("match filters stored");
        assert_eq!(
            filters.get("to_user").and_then(|v| v.as_str()),
            Some("^00(\\d+)$")
        );
        let rewrites: Value = model.rewrite_rules.clone().expect("rewrite rules stored");
        assert_eq!(
            rewrites.get("to_user").and_then(|v| v.as_str()),
            Some("{1}")
        );
        let trunks = model.target_trunks.expect("target trunks stored");
        assert!(
            serde_json::to_string(&trunks)
                .unwrap()
                .contains("carrier-a")
        );
    }

    #[tokio::test]
    async fn routing_console_page_renders_quick_create_modal() {
        let state = setup_state().await;
        let resp = page_routing(
            State(state.clone()),
            HeaderMap::new(),
            AuthRequired(superuser()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read routing page body");
        let html = std::str::from_utf8(&body).expect("routing page should be utf8");
        assert!(
            html.contains("openQuickCreate"),
            "quick create modal missing"
        );
    }

    #[tokio::test]
    async fn routing_form_page_renders() {
        let state = setup_state().await;
        let resp = page_routing_create(
            State(state.clone()),
            HeaderMap::new(),
            AuthRequired(superuser()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read routing form body");
        let html = std::str::from_utf8(&body).expect("routing form should be utf8");
        assert!(
            html.contains("routingForm"),
            "routing form component missing"
        );
    }

    /// Every `{{ "section.key" | t }}` the routing pages use resolves in each
    /// shipped locale: a key without a translation renders as its own name.
    #[tokio::test]
    async fn every_routing_page_key_resolves_in_every_locale() {
        let state = setup_state().await;
        let key_pattern = regex::Regex::new(
            r#""((?:routing|routing_form|routing_quick)\.[a-z_0-9]+)"\s*\|\s*t"#,
        )
        .unwrap();
        let mut keys = std::collections::BTreeSet::new();
        for name in ["routing.html", "routing_form.html"] {
            let source = std::fs::read_to_string(format!(
                "{}/templates/console/{name}",
                env!("CARGO_MANIFEST_DIR")
            ))
            .expect("routing template source");
            for key in key_pattern.captures_iter(&source) {
                keys.insert(key[1].to_string());
            }
        }
        assert!(keys.len() > 250, "the scan saw {} keys", keys.len());
        let mut missing = Vec::new();
        for key in &keys {
            for locale in ["en", "zh", "de"] {
                if state.i18n().t(locale, key) == *key {
                    missing.push(format!("{locale}:{key}"));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "keys without a translation: {}",
            missing.join(", ")
        );
        for key in [
            "routing.import_csv",
            "routing.prefix_title",
            "routing_form.match_to_user_prefix",
            "routing_quick.quick_containment_nested",
        ] {
            assert!(keys.contains(key), "{key} is used by the pages");
        }
    }

    /// Text inside a `<script>` is not HTML-unescaped by the browser: a
    /// translation with a quote, an ampersand or an angle bracket in it shows
    /// up as `&#x27;` / `&quot;` / `&amp;` / `&lt;` on the page.
    #[tokio::test]
    async fn no_html_entities_inside_the_routing_pages_scripts() {
        let state = setup_state().await;
        let list = page_html(
            page_routing(
                State(state.clone()),
                HeaderMap::new(),
                AuthRequired(superuser()),
            )
            .await,
        )
        .await;
        let form = page_html(
            page_routing_create(
                State(state.clone()),
                HeaderMap::new(),
                AuthRequired(superuser()),
            )
            .await,
        )
        .await;
        for (name, marker, html) in [
            ("routing", "Alpine.data('routingConsole'", &list),
            ("routing form", "Alpine.data('routingForm'", &form),
        ] {
            let mut scripts = Vec::new();
            let mut rest = html.as_str();
            while let Some(start) = rest.find("<script") {
                let after_tag = &rest[start..];
                let open_end = after_tag.find('>').expect("script tag closes");
                let attributes = &after_tag[..open_end];
                let body_start = open_end + 1;
                let body = &after_tag[body_start..];
                let end = body.find("</script>").expect("script body ends");
                // Only real programs: not external scripts, not data blocks.
                if !attributes.contains("src=") && !attributes.contains("json") {
                    scripts.push(&body[..end]);
                }
                rest = &body[end..];
            }
            assert!(
                scripts.iter().any(|script| script.contains(marker)),
                "{name}: the page's own script was not found"
            );
            for script in &scripts {
                for entity in ["&#x27;", "&quot;", "&amp;", "&lt;", "&gt;"] {
                    assert!(
                        !script.contains(entity),
                        "{name}: {entity} inside a script — a translation is escaped where the browser will not unescape it"
                    );
                }
            }
        }
    }

    /// Writes the rendered routing pages, in every shipped locale, for
    /// `scripts/check_console_js.mjs`, which checks the console's inline
    /// JavaScript without a browser:
    ///
    /// ```text
    /// cargo test --lib dump_routing_pages -- --ignored
    /// node scripts/check_console_js.mjs "$RUSTPBX_RENDER_DUMP_DIR"/*.html
    /// ```
    ///
    /// Ignored by default: it writes files instead of asserting.
    #[tokio::test]
    #[ignore = "writes the rendered routing pages for scripts/check_console_js.mjs"]
    async fn dump_routing_pages_for_the_js_check() {
        let dir = std::env::var("RUSTPBX_RENDER_DUMP_DIR")
            .unwrap_or_else(|_| "/tmp/opencode/routing-pages".to_string());
        std::fs::create_dir_all(&dir).expect("render dump directory");
        let state = setup_state().await;
        for locale in ["en", "zh", "de"] {
            let mut headers = HeaderMap::new();
            headers.insert(
                axum::http::header::ACCEPT_LANGUAGE,
                format!("{locale};q=1").parse().expect("Accept-Language value"),
            );
            let pages = [
                (
                    "routing",
                    page_routing(
                        State(state.clone()),
                        headers.clone(),
                        AuthRequired(superuser()),
                    )
                    .await,
                ),
                (
                    "routing_form",
                    page_routing_create(
                        State(state.clone()),
                        headers.clone(),
                        AuthRequired(superuser()),
                    )
                    .await,
                ),
            ];
            for (name, response) in pages {
                std::fs::write(
                    std::path::Path::new(&dir).join(format!("{name}.{locale}.html")),
                    page_html(response).await,
                )
                .expect("write rendered page");
            }
        }
    }

    async fn page_html(response: Response) -> String {
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read page body");
        std::str::from_utf8(&body).expect("page is utf8").to_string()
    }

    #[tokio::test]
    async fn routing_console_page_renders_import_export_and_prefix_containment() {
        let state = setup_state().await;
        let html = page_html(
            page_routing(
                State(state.clone()),
                HeaderMap::new(),
                AuthRequired(superuser()),
            )
            .await,
        )
        .await;
        for needle in [
            "/routing/export.csv",
            "/routing/containment",
            "/routing/import",
            "runImport(true)",
            "fetchPrefixContainment()",
            "quickMatchKey",
            "quickCheckContainment()",
            "'to_user_prefix': 'to.user_prefix'",
        ] {
            assert!(html.contains(needle), "{needle} missing from the routing page");
        }
        // The new texts come out translated, not as key names.
        for key in [
            "routing.import_title",
            "routing.prefix_title",
            "routing_quick.quick_prefix_stored",
        ] {
            let text = state.i18n().t("en", key);
            assert_ne!(text, key, "{key} untranslated");
            assert!(html.contains(&text), "{key} not on the routing page");
        }
    }

    #[tokio::test]
    async fn routing_form_offers_the_prefix_condition() {
        let state = setup_state().await;
        let html = page_html(
            page_routing_create(
                State(state.clone()),
                HeaderMap::new(),
                AuthRequired(superuser()),
            )
            .await,
        )
        .await;
        assert!(html.contains("key: 'to_user_prefix'"), "prefix match field missing");
        assert!(html.contains("literal: true"), "the prefix field is not flagged as literal");
        assert!(html.contains("x-show=\"!field.literal\""), "the regex helper must not open on a literal field");
        for key in ["routing_form.match_to_user_prefix", "routing_form.prefix_help"] {
            let text = state.i18n().t("en", key);
            assert_ne!(text, key, "{key} untranslated");
            assert!(html.contains(&text), "{key} not on the routing form");
        }
    }
}


#[cfg(test)]
mod import_export_tests {
    use crate::console::handlers::test_helpers::{setup_state, superuser, unprivileged_user};
    use crate::models::sip_trunk::ActiveModel as SipTrunkActiveModel;

    use super::*;
    use crate::console::middleware::AuthRequired;
    use axum::{Json, extract::State, http::StatusCode};

    async fn body_json(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        String::from_utf8(bytes.to_vec()).expect("utf-8 body")
    }

    async fn seed_trunk(state: &ConsoleState, name: &str) {
        SipTrunkActiveModel {
            name: Set(name.to_string()),
            ..Default::default()
        }
        .insert(state.db())
        .await
        .expect("insert trunk");
    }

    /// A route through the console's own create handler.
    async fn create(state: &Arc<ConsoleState>, doc: RouteDocument) {
        let response =
            create_routing(State(state.clone()), AuthRequired(superuser()), Json(doc)).await;
        assert_eq!(response.status(), StatusCode::OK, "route created");
    }

    fn prefix_route(name: &str, priority: i32, prefix: &str) -> RouteDocument {
        let mut matchers = JsonMap::new();
        matchers.insert("to_user_prefix".into(), Value::String(prefix.into()));
        RouteDocument {
            name: name.into(),
            priority,
            matchers,
            ..Default::default()
        }
    }

    async fn stored_doc(state: &ConsoleState, name: &str) -> RouteDocument {
        let model = RoutingEntity::find()
            .filter(RoutingColumn::Name.eq(name))
            .one(state.db())
            .await
            .expect("query route")
            .unwrap_or_else(|| panic!("route {name} stored"));
        RouteDocument::from_model(&model)
    }

    async fn stored_route_count(state: &ConsoleState) -> u64 {
        RoutingEntity::find()
            .count(state.db())
            .await
            .expect("count routes")
    }

    async fn import(state: &Arc<ConsoleState>, csv: &str, dry_run: bool) -> Response {
        import_routing(
            State(state.clone()),
            AuthRequired(superuser()),
            Json(ImportRoutingPayload {
                csv: csv.to_string(),
                dry_run,
            }),
        )
        .await
    }

    #[tokio::test]
    async fn a_dry_run_writes_nothing_and_the_import_writes_what_it_reported() {
        let state = setup_state().await;
        seed_trunk(&state, "carrier-a").await;
        let mut matchers = JsonMap::new();
        matchers.insert("to_user".into(), Value::String("^139".into()));
        create(
            &state,
            RouteDocument {
                name: "existing".into(),
                description: Some("kept".into()),
                matchers,
                ..Default::default()
            },
        )
        .await;
        // `to_user` is not a column: the existing route keeps it.
        let csv = "name,to_user_prefix,trunks\nexisting,139,\nmobile-138,138,carrier-a\nmobile-1380,1380,carrier-a\n";

        let report = body_json(import(&state, csv, true).await).await;
        assert_eq!(report["dry_run"], true);
        assert_eq!(report["created"], 2);
        assert_eq!(report["updated"], 1);
        assert_eq!(stored_route_count(&state).await, 1, "a dry run writes nothing");
        let existing = stored_doc(&state, "existing").await;
        assert!(existing.matchers.get("to_user_prefix").is_none());

        // The nested prefixes are reported, as the longest-prefix routing they are.
        let relations = report["relations"].as_array().expect("relations");
        assert_eq!(relations.len(), 1);
        assert_eq!(relations[0]["wider"]["name"], "mobile-138");
        assert_eq!(relations[0]["narrower"]["name"], "mobile-1380");
        assert_eq!(relations[0]["relation"], "narrower_wins");

        let report = body_json(import(&state, csv, false).await).await;
        assert_eq!(report["dry_run"], false);
        assert_eq!(report["created"], 2);
        assert_eq!(report["updated"], 1);
        assert_eq!(stored_route_count(&state).await, 3);

        let existing = stored_doc(&state, "existing").await;
        assert_eq!(existing.description.as_deref(), Some("kept"), "not a column, untouched");
        assert_eq!(
            existing.matchers.get("to_user").and_then(Value::as_str),
            Some("^139"),
            "not a column, untouched"
        );
        assert_eq!(
            existing.matchers.get("to_user_prefix").and_then(Value::as_str),
            Some("139")
        );
        assert!(existing.action.trunks.is_empty(), "an empty cell clears");
        let mobile = stored_doc(&state, "mobile-138").await;
        assert_eq!(mobile.priority, 100, "a new route takes the default");
        assert_eq!(
            mobile.action.trunks,
            [RouteTrunkDocument { name: "carrier-a".into(), weight: 0 }]
        );

        // Like the console's own save, an import waits for the routes reload.
        let pending = crate::console::handlers::pending_reloads_handler(State(state.clone())).await;
        let pending = body_json(pending.into_response()).await;
        assert_eq!(pending["pending"]["routes"], true);
    }

    #[tokio::test]
    async fn one_bad_row_and_nothing_is_written() {
        let state = setup_state().await;
        seed_trunk(&state, "carrier-a").await;
        let csv = "name,priority,to_user_prefix\nfine-1,100,138\nfine-2,100,139\nbroken,high,140\n";

        let response = import(&state, csv, false).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let report = body_json(response).await;
        assert_eq!(report["applied"], false);
        let errors = report["errors"].as_array().expect("errors");
        assert_eq!(errors.len(), 1, "{report}");
        assert_eq!(errors[0]["row"], 4, "the line in the file");
        assert_eq!(errors[0]["name"], "broken");
        assert_eq!(stored_route_count(&state).await, 0, "the two good rows are not written either");

        // The same file as a dry run reports the same thing.
        let report = body_json(import(&state, csv, true).await).await;
        assert_eq!(report["errors"][0]["row"], 4);
        assert_eq!(stored_route_count(&state).await, 0);
    }

    #[tokio::test]
    async fn malformed_text_is_refused_as_a_whole_with_its_line() {
        let state = setup_state().await;
        // One line with more values than columns: the file cannot be read.
        let response = import(&state, "name,to_user_prefix\nfine-1,138\nbroken,140,extra\n", false).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let text = body_text(response).await;
        assert!(text.contains("Line 3") && text.contains("3 values for 2 columns"), "{text}");
        assert_eq!(stored_route_count(&state).await, 0);
    }

    #[tokio::test]
    async fn a_bad_cell_is_reported_with_its_row_and_name() {
        let state = setup_state().await;
        seed_trunk(&state, "carrier-a").await;
        let csv = "name,priority,to_user_prefix,trunks\nok,100,138,carrier-a\nno-priority,high,139,\nno-trunk,100,140,no-such-trunk\n";

        let report = body_json(import(&state, csv, false).await).await;
        let errors = report["errors"].as_array().expect("errors");
        assert_eq!(errors.len(), 2, "{report}");
        assert_eq!(errors[0]["row"], 3);
        assert_eq!(errors[0]["name"], "no-priority");
        assert_eq!(errors[0]["message"], "priority \"high\" is not a whole number");
        assert_eq!(errors[1]["row"], 4);
        assert!(errors[1]["message"].as_str().unwrap().contains("no-such-trunk"), "{report}");
        assert_eq!(stored_route_count(&state).await, 0);
    }

    #[tokio::test]
    async fn unknown_columns_and_unusable_text_are_refused_up_front() {
        let state = setup_state().await;
        let response = import(&state, "name,to_user_prefix,notes\na,138,x\n", false).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(body_text(response).await.contains("notes"));

        let response = import(&state, "name,to_user_prefix\n", false).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(body_text(response).await.contains("no data rows"));
    }

    #[tokio::test]
    async fn export_import_through_the_store_changes_nothing() {
        let state = setup_state().await;
        for trunk in ["carrier-a", "carrier-b"] {
            seed_trunk(&state, trunk).await;
        }
        let mut intl = prefix_route("international", 250, "+86");
        intl.description = Some("a, \"quoted\"".into());
        intl.matchers.insert("header.Diversion".into(), "unconditional".into());
        intl.rewrite.insert("to_user".into(), "{1}".into());
        intl.action.trunks = vec![
            RouteTrunkDocument { name: "carrier-a".into(), weight: 0 },
            RouteTrunkDocument { name: "carrier-b".into(), weight: 30 },
        ];
        intl.action.select = RoutingSelectionStrategy::Weighted;
        let mut queued = RouteDocument {
            name: "to-queue".into(),
            disabled: true,
            ..Default::default()
        };
        queued.matchers.insert("to_user".into(), "^139".into());
        queued.action.target_type = RouteTargetKind::Queue;
        queued.action.queue_file = Some("db://queues/main.generated.toml".into());
        let mut hashed = prefix_route("hashed", 50, "95");
        hashed.matchers.insert("from_user".into(), "^86".into());
        hashed.action.trunks = vec![RouteTrunkDocument { name: "carrier-a".into(), weight: 0 }];
        hashed.action.select = RoutingSelectionStrategy::Hash;
        hashed.action.hash_key = Some("from.user".into());
        for doc in [intl, queued, hashed] {
            create(&state, doc).await;
        }
        let response = export_routing_csv(State(state.clone()), AuthRequired(superuser())).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "text/csv; charset=utf-8"
        );
        assert_eq!(
            response.headers().get(CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"routes.csv\""
        );
        let text = body_text(response).await;
        assert!(text.contains("header.Diversion"), "{text}");

        let report = body_json(import(&state, &text, false).await).await;
        assert_eq!(report["created"], 0, "{report}");
        assert_eq!(report["updated"], 3, "{report}");
        for name in ["international", "to-queue", "hashed"] {
            let doc = stored_doc(&state, name).await;
            let mut expected = match name {
                "international" => {
                    let mut doc = prefix_route("international", 250, "+86");
                    doc.description = Some("a, \"quoted\"".into());
                    doc.matchers.insert("header.Diversion".into(), "unconditional".into());
                    doc.rewrite.insert("to_user".into(), "{1}".into());
                    doc.action.trunks = vec![
                        RouteTrunkDocument { name: "carrier-a".into(), weight: 0 },
                        RouteTrunkDocument { name: "carrier-b".into(), weight: 30 },
                    ];
                    doc.action.select = RoutingSelectionStrategy::Weighted;
                    doc
                }
                "to-queue" => {
                    let mut doc = RouteDocument { name: "to-queue".into(), disabled: true, ..Default::default() };
                    doc.matchers.insert("to_user".into(), "^139".into());
                    doc.action.target_type = RouteTargetKind::Queue;
                    doc.action.queue_file = Some("db://queues/main.generated.toml".into());
                    doc
                }
                _ => {
                    let mut doc = prefix_route("hashed", 50, "95");
                    doc.matchers.insert("from_user".into(), "^86".into());
                    doc.action.trunks = vec![RouteTrunkDocument { name: "carrier-a".into(), weight: 0 }];
                    doc.action.select = RoutingSelectionStrategy::Hash;
                    doc.action.hash_key = Some("from.user".into());
                    doc
                }
            };
            expected.ensure_consistency();
            expected.id = doc.id;
            assert_eq!(json_of_doc(&doc), json_of_doc(&expected), "{name}");
        }
    }

    fn json_of_doc(doc: &RouteDocument) -> Value {
        serde_json::to_value(doc).expect("document json")
    }

    fn relation_text(relation: &Value) -> String {
        fn name_of(rule: &Value) -> &str {
            match rule["name"].as_str() {
                Some("") | None => "(draft)",
                Some(name) => name,
            }
        }
        format!(
            "{} {} {}",
            name_of(&relation["wider"]),
            relation["relation"].as_str().unwrap_or(""),
            name_of(&relation["narrower"])
        )
    }

    fn warnings_of(report: &Value) -> Vec<Value> {
        // The stack leaves the key out when there is nothing to warn about.
        report["warnings"].as_array().cloned().unwrap_or_default()
    }

    async fn containment(state: &Arc<ConsoleState>, query: ContainmentQuery) -> Value {
        let response = get_routing_containment(
            State(state.clone()),
            AuthRequired(superuser()),
            Query(query),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        body_json(response).await
    }

    #[tokio::test]
    async fn containment_reports_dead_and_nested_prefix_rules_and_checks_a_draft() {
        let state = setup_state().await;
        for (name, priority, prefix) in [
            ("r1380", 100, "1380"),
            ("r95", 50, "95"),
            ("r138", 100, "138"),
            ("r9", 200, "9"),
        ] {
            create(&state, prefix_route(name, priority, prefix)).await;
        }
        let mut paused = prefix_route("paused", 500, "1");
        paused.disabled = true;
        create(&state, paused).await;

        let report = containment(
            &state,
            ContainmentQuery { prefix: None, priority: None, exclude: None },
        )
        .await;
        let relations = report["relations"].as_array().expect("relations");
        let lines: Vec<String> = relations.iter().map(relation_text).collect();
        assert_eq!(
            lines,
            ["r9 shadowed r95", "r138 narrower_wins r1380"],
            "a paused rule takes no part"
        );
        assert_eq!(report["shadowed"], 1);
        assert_eq!(relations[0]["wider"]["prefix"], "9");
        assert_eq!(relations[0]["wider"]["priority"], 200);

        // A drafted prefix on a higher priority would kill every rule under it.
        let report = containment(
            &state,
            ContainmentQuery { prefix: Some("138".into()), priority: Some(300), exclude: None },
        )
        .await;
        let relations = report["relations"].as_array().expect("relations");
        let drafted: Vec<&Value> = relations
            .iter()
            .filter(|relation| relation["wider"].get("id").is_none())
            .collect();
        assert_eq!(
            drafted.iter().map(|relation| relation_text(relation)).collect::<Vec<_>>(),
            ["(draft) shadowed r138", "(draft) shadowed r1380"]
        );
        assert!(drafted[0]["wider"].get("id").is_none(), "the draft has no id");
        assert_eq!(report["shadowed"], 3, "r95 and the two the draft covers");

        // The rule being edited is left out of the stored set.
        let r1380 = RoutingEntity::find()
            .filter(RoutingColumn::Name.eq("r1380"))
            .one(state.db())
            .await
            .unwrap()
            .unwrap();
        let report = containment(
            &state,
            ContainmentQuery { prefix: Some("1380".into()), priority: Some(100), exclude: Some(r1380.id) },
        )
        .await;
        let lines: Vec<String> = report["relations"].as_array().unwrap().iter().map(relation_text).collect();
        assert_eq!(lines, ["r9 shadowed r95", "r138 narrower_wins (draft)"]);
    }

    #[tokio::test]
    async fn the_routing_stack_warns_about_prefix_rules_that_can_never_match() {
        let state = setup_state().await;
        for (name, priority, prefix) in [("r1380", 100, "1380"), ("r138", 100, "138")] {
            create(&state, prefix_route(name, priority, prefix)).await;
        }
        let response =
            get_routing_stack(State(state.clone()), AuthRequired(superuser())).await;
        let report = body_json(response).await;
        let warnings = warnings_of(&report);
        let codes: Vec<&str> = warnings
            .iter()
            .filter_map(|warning| warning["code"].as_str())
            .collect();
        assert!(!codes.contains(&"prefix_rule_shadowed"), "longest prefix is not a fault: {codes:?}");

        create(&state, prefix_route("catch-all", 200, "1")).await;
        let response =
            get_routing_stack(State(state.clone()), AuthRequired(superuser())).await;
        let report = body_json(response).await;
        let all_warnings = warnings_of(&report);
        let warnings: Vec<&Value> = all_warnings
            .iter()
            .filter(|warning| warning["code"] == "prefix_rule_shadowed")
            .collect();
        assert_eq!(warnings.len(), 2, "{report}");
        assert_eq!(warnings[0]["routeName"], "r138", "the stack warnings are camelCase");
        assert!(warnings[0]["message"].as_str().unwrap().contains("catch-all"));
        assert!(warnings[1]["message"].as_str().unwrap().contains("r1380"));
    }

    #[tokio::test]
    async fn import_export_and_containment_need_the_routes_permission() {
        let state = setup_state().await;
        let user = unprivileged_user();
        let import = import_routing(
            State(state.clone()),
            AuthRequired(user.clone()),
            Json(ImportRoutingPayload { csv: "name\na\n".into(), dry_run: false }),
        )
        .await;
        assert_eq!(import.status(), StatusCode::FORBIDDEN);
        let export = export_routing_csv(State(state.clone()), AuthRequired(user.clone())).await;
        assert_eq!(export.status(), StatusCode::FORBIDDEN);
        let containment = get_routing_containment(
            State(state.clone()),
            AuthRequired(user),
            Query(ContainmentQuery { prefix: None, priority: None, exclude: None }),
        )
        .await;
        assert_eq!(containment.status(), StatusCode::FORBIDDEN);
    }
}
