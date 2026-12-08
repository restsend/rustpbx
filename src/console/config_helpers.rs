use crate::config::Config;
use crate::console::ConsoleState;
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::fs;
use toml_edit::{DocumentMut, Item, Table};

pub(crate) fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "status": "error",
            "message": message.into(),
        })),
    )
        .into_response()
}

pub(crate) fn permission_denied() -> Response {
    json_error(StatusCode::FORBIDDEN, "Permission denied")
}

pub(crate) fn not_found(label: impl Into<String>) -> Response {
    json_error(StatusCode::NOT_FOUND, format!("{} not found", label.into()))
}

pub(crate) fn bad_request(msg: impl Into<String>) -> Response {
    json_error(StatusCode::BAD_REQUEST, msg)
}

pub(crate) fn internal_error(msg: impl Into<String>) -> Response {
    json_error(StatusCode::INTERNAL_SERVER_ERROR, msg)
}

pub(crate) fn ok_json(data: serde_json::Value) -> Response {
    (StatusCode::OK, Json(data)).into_response()
}

/// Look up an entity by primary key.  Returns the model on success,
/// `not_found(label)` on `Ok(None)`, or `internal_error(...)` on `Err`.
macro_rules! find_or_404 {
    ($entity:ty, $id:expr, $db:expr, $label:literal) => {{
        use sea_orm::EntityTrait;
        match <$entity>::find_by_id($id).one($db).await {
            Ok(Some(model)) => model,
            Ok(None) => {
                return $crate::console::config_helpers::not_found($label).into_response()
            }
            Err(err) => {
                tracing::warn!(id = %$id, ?err, "failed to load {}", $label);
                return $crate::console::config_helpers::internal_error(format!(
                    "Failed to load {}: {}",
                    $label, err
                ))
                .into_response();
            }
        }
    }};
}
pub(crate) use find_or_404;

#[allow(clippy::result_large_err)]
pub(crate) fn get_config_path(state: &ConsoleState) -> Result<String, Response> {
    let Some(app_state) = state.app_state() else {
        return Err(json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Application state is unavailable.",
        ));
    };

    let Some(path) = app_state.config_path.clone() else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Configuration file path is unknown. Start the service with --conf to enable editing.",
        ));
    };
    Ok(path)
}

#[allow(clippy::result_large_err)]
pub(crate) fn load_document(path: &str) -> Result<DocumentMut, Response> {
    let contents = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) => {
            return Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read configuration file: {}", err),
            ));
        }
    };

    contents.parse::<DocumentMut>().map_err(|err| {
        json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Configuration file is not valid TOML: {}", err),
        )
    })
}

#[allow(clippy::result_large_err)]
pub(crate) fn persist_document(path: &str, contents: String) -> Result<(), Response> {
    fs::write(path, contents).map_err(|err| {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to write configuration file: {}", err),
        )
    })
}

#[allow(clippy::result_large_err)]
pub(crate) fn parse_config_from_str(contents: &str) -> Result<Config, Response> {
    toml::from_str::<Config>(contents)
        .map(|mut cfg| {
            cfg.ensure_recording_defaults();
            cfg
        })
        .map_err(|err| {
            json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Configuration validation failed: {}", err),
            )
        })
}

pub(crate) fn ensure_table_mut<'doc>(doc: &'doc mut DocumentMut, key: &str) -> &'doc mut Table {
    let needs_init = doc
        .as_table()
        .get(key)
        .map(|item| !item.is_table())
        .unwrap_or(true);

    if needs_init {
        doc.insert(key, Item::Table(Table::new()));
    }

    doc.as_table_mut()
        .get_mut(key)
        .and_then(Item::as_table_mut)
        .expect("table")
}

#[cfg(test)]
mod envelope_preservation_tests {
    use super::*;

    /// A config.toml containing cipher envelopes must survive a settings
    /// edit byte-for-byte: the edit path re-reads the on-disk raw document
    /// (`load_document`) and must never replace stored ciphertext with
    /// in-memory plaintext.
    #[test]
    fn editing_a_key_preserves_cipher_envelopes_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "http_addr = \"127.0.0.1:8080\"\n\n[console]\nsession_secret = \"e1.cfg.sk-real\"\n";
        fs::write(&path, original).unwrap();

        // The settings edit flow: parse the on-disk raw doc, touch one
        // non-sensitive key, persist.
        let mut doc = load_document(path.to_str().unwrap()).unwrap();
        doc["http_addr"] = toml_edit::value("127.0.0.1:9090");
        persist_document(path.to_str().unwrap(), doc.to_string()).unwrap();

        let edited = fs::read_to_string(&path).unwrap();
        assert!(
            edited.contains("session_secret = \"e1.cfg.sk-real\""),
            "envelope must survive the edit: {edited}"
        );
        assert!(edited.contains("127.0.0.1:9090"));

        // And a plain re-read of the untouched original keeps it too.
        let mut doc = load_document(path.to_str().unwrap()).unwrap();
        persist_document(path.to_str().unwrap(), doc.to_string()).unwrap();
        let roundtripped = fs::read_to_string(&path).unwrap();
        assert!(roundtripped.contains("e1.cfg.sk-real"));
    }
}
