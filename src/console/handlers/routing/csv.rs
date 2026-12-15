//! Tabular import and export of console routes (CSV).
//!
//! A CSV row is the tabular form of a route. **The columns in the header are
//! the fields an import writes — nothing else.** A sheet with `name` and
//! `to_user_prefix` changes exactly those of the named routes and leaves the
//! rest as it is; the export carries every column, so exporting and importing
//! back changes nothing. Only a route's notes have no column — an import
//! never touches them, but they are not in an export either.
//!
//! Within a column the cell is authoritative: an empty cell clears the value
//! (for the fields that can be empty). `name` is the key — a row whose name
//! exists updates that route, any other creates one.
//!
//! The text is parsed here, not in the browser, so an import is the same
//! whether it comes from the console or from a script.

use std::collections::{HashMap, HashSet};

use serde_json::{Map as JsonMap, Value};

use super::{
    MAX_PRIORITY, RouteDocument, RouteTargetKind, RouteTrunkDocument, RoutingDirection,
    RoutingSelectionStrategy, canonical_route_key, extract_string,
};

/// The fixed columns, in export order. Besides these, a `header.<Name>`
/// column is a header matcher (every header matcher used is exported).
pub(super) const COLUMNS: &[&str] = &[
    "name",
    "description",
    "owner",
    "direction",
    "priority",
    "active",
    "to_user_prefix",
    "to_user",
    "from_user",
    "from_host",
    "to_host",
    "request_uri_user",
    "source_trunk",
    "target_type",
    "trunks",
    "select",
    "hash_key",
    "target",
    "rewrite_to_user",
    "rewrite_from_user",
    "rewrite_to_host",
    "rewrite_from_host",
    "rewrite_request_uri_user",
    "rewrite_request_uri_host",
];

/// Match-condition columns and the matcher key each holds.
const MATCHER_COLUMNS: &[(&str, &str)] = &[
    ("to_user_prefix", "to_user_prefix"),
    ("to_user", "to_user"),
    ("from_user", "from_user"),
    ("from_host", "from_host"),
    ("to_host", "to_host"),
    ("request_uri_user", "request_uri_user"),
];

/// Rewrite columns and the rewrite key each holds.
const REWRITE_COLUMNS: &[(&str, &str)] = &[
    ("rewrite_to_user", "to_user"),
    ("rewrite_from_user", "from_user"),
    ("rewrite_to_host", "to_host"),
    ("rewrite_from_host", "from_host"),
    ("rewrite_request_uri_user", "request_uri_user"),
    ("rewrite_request_uri_host", "request_uri_host"),
];

const HEADER_PREFIX: &str = "header.";
const REWRITE_HEADER_PREFIX: &str = "rewrite_header.";
/// Kept within the 2 MiB a request body may take by default: larger tables
/// come in several files.
const MAX_IMPORT_ROWS: usize = 20_000;

/// A parsed table.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Table {
    /// Normalised column names, as they appear in the header row.
    pub columns: Vec<String>,
    /// Data rows, each with the line it starts on (1-based, in the text).
    /// Every column of the header is present in a row's map, empty or not.
    pub rows: Vec<(usize, HashMap<String, String>)>,
}

/// The column name as the import reads it: lower-case with `-` read as `_`
/// (like every condition key), except the header name after `header.` /
/// `rewrite_header.` (a SIP header name keeps its case on the wire).
pub(super) fn normalize_column(raw: &str) -> String {
    let trimmed = raw.trim();
    for prefix in [REWRITE_HEADER_PREFIX, HEADER_PREFIX] {
        if trimmed
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        {
            return format!("{prefix}{}", trimmed[prefix.len()..].trim());
        }
    }
    trimmed
        .to_ascii_lowercase()
        .replace('-', "_")
}

/// Whether a column may be imported.
pub(super) fn is_known_column(column: &str) -> bool {
    if COLUMNS.contains(&column) {
        return true;
    }
    [HEADER_PREFIX, REWRITE_HEADER_PREFIX].iter().any(|prefix| {
        column
            .strip_prefix(prefix)
            .is_some_and(|name| !name.is_empty())
    })
}

/// Parse CSV text: a header row, then data rows. A quoted field may contain
/// commas, line breaks and doubled quotes. Blank lines and lines starting
/// with `#` are skipped (quote a value that starts with `#`).
pub(super) fn parse_csv(text: &str) -> Result<Table, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let chars: Vec<char> = text.chars().collect();
    let mut columns: Vec<String> = Vec::new();
    let mut rows: Vec<(usize, HashMap<String, String>)> = Vec::new();
    let mut at = 0usize;
    let mut line = 1usize;

    while at < chars.len() {
        // Blank lines and comment lines are not records.
        while at < chars.len() && chars[at].is_whitespace() && chars[at] != '\n' {
            at += 1;
        }
        if at >= chars.len() {
            break;
        }
        if chars[at] == '#' {
            while at < chars.len() && chars[at] != '\n' {
                at += 1;
            }
            if at < chars.len() {
                at += 1;
                line += 1;
            }
            continue;
        }
        if chars[at] == '\n' {
            at += 1;
            line += 1;
            continue;
        }

        let record_line = line;
        let mut record: Vec<String> = Vec::new();
        loop {
            let mut field = String::new();
            // A record may end right after a comma: the last field is empty.
            if chars.get(at) == Some(&'"') {
                at += 1;
                loop {
                    let Some(&ch) = chars.get(at) else {
                        return Err(format!("Line {record_line}: a quoted field is not closed"));
                    };
                    if ch == '"' {
                        if chars.get(at + 1) == Some(&'"') {
                            field.push('"');
                            at += 2;
                            continue;
                        }
                        at += 1;
                        break;
                    }
                    if ch == '\n' {
                        line += 1;
                    }
                    field.push(ch);
                    at += 1;
                }
            }
            while at < chars.len() && chars[at] != ',' && chars[at] != '\n' {
                if chars[at] != '\r' {
                    field.push(chars[at]);
                }
                at += 1;
            }
            record.push(field.trim().to_string());
            if chars.get(at) == Some(&',') {
                at += 1;
                continue;
            }
            break;
        }
        if at < chars.len() {
            at += 1;
            line += 1;
        }

        if record.iter().all(String::is_empty) {
            continue;
        }
        if columns.is_empty() {
            columns = record.iter().map(|cell| normalize_column(cell)).collect();
            if let Some(empty) = columns.iter().position(String::is_empty) {
                return Err(format!("The header has an empty column name (column {})", empty + 1));
            }
            let mut seen = HashSet::new();
            for column in &columns {
                if !seen.insert(column.clone()) {
                    return Err(format!("The header repeats the column \"{column}\""));
                }
            }
            if !columns.iter().any(|column| column == "name") {
                return Err("The header has no \"name\" column".to_string());
            }
        } else {
            if record.len() > columns.len() {
                return Err(format!(
                    "Line {record_line}: {} values for {} columns",
                    record.len(),
                    columns.len()
                ));
            }
            if rows.len() >= MAX_IMPORT_ROWS {
                return Err(format!("More than {MAX_IMPORT_ROWS} rows: split the file"));
            }
            let empty = String::new();
            let row = columns
                .iter()
                .cloned()
                .zip(record.iter().chain(std::iter::repeat(&empty)))
                .map(|(column, value)| (column, value.clone()))
                .collect();
            rows.push((record_line, row));
        }
    }
    if columns.is_empty() {
        return Err("The file has no header row".to_string());
    }
    if rows.is_empty() {
        return Err("The file has no data rows".to_string());
    }
    Ok(Table { columns, rows })
}

/// A column's cell of a row (`""` when the row has no such column).
fn cell<'a>(row: &'a HashMap<String, String>, column: &str) -> &'a str {
    row.get(column).map(String::as_str).unwrap_or("")
}

/// An optional text field from its cell: an empty cell clears it.
fn text_field(cell: &str) -> Option<String> {
    (!cell.is_empty()).then(|| cell.to_string())
}

/// Set a map entry from a cell, under any spelling the key was stored in:
/// an empty cell removes it.
fn set_map_value(map: &mut JsonMap<String, Value>, key: &str, cell: &str) {
    let canonical = canonical_route_key(key);
    map.retain(|stored, _| canonical_route_key(stored) != canonical);
    if !cell.is_empty() {
        map.insert(key.to_string(), Value::String(cell.to_string()));
    }
}

/// A map entry read back under any spelling of its key.
fn map_value(map: &JsonMap<String, Value>, key: &str) -> Option<String> {
    let canonical = canonical_route_key(key);
    map.iter()
        .find(|(stored, _)| canonical_route_key(stored) == canonical)
        .map(|(_, value)| extract_string(value.clone()))
        .filter(|value| !value.is_empty())
}

fn parse_bool(cell: &str) -> Result<bool, String> {
    match cell.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!("active \"{other}\" is not true or false")),
    }
}

fn parse_select(cell: &str) -> Result<RoutingSelectionStrategy, String> {
    match cell.to_ascii_lowercase().as_str() {
        "rr" | "round_robin" | "roundrobin" => Ok(RoutingSelectionStrategy::RoundRobin),
        "weight" | "weighted" => Ok(RoutingSelectionStrategy::Weighted),
        "hash" => Ok(RoutingSelectionStrategy::Hash),
        other => Err(format!(
            "select \"{other}\" is not roundrobin, weighted or hash"
        )),
    }
}

/// `name[:weight]` entries separated by `|`; a name given twice is kept once.
fn parse_trunks(cell: &str) -> Result<Vec<RouteTrunkDocument>, String> {
    let mut trunks: Vec<RouteTrunkDocument> = Vec::new();
    for entry in cell.split('|').map(str::trim).filter(|entry| !entry.is_empty()) {
        let (name, weight) = match entry.split_once(':') {
            Some((name, weight)) => {
                let weight: i32 = weight
                    .trim()
                    .parse()
                    .map_err(|_| format!("trunks: weight \"{weight}\" is not a whole number"))?;
                (name.trim(), weight)
            }
            None => (entry, 0),
        };
        if name.is_empty() {
            return Err("trunks: an entry has no name".to_string());
        }
        if !trunks.iter().any(|trunk| trunk.name == name) {
            trunks.push(RouteTrunkDocument {
                name: name.to_string(),
                weight,
            });
        }
    }
    Ok(trunks)
}

fn target_type_label(kind: &RouteTargetKind) -> &'static str {
    match kind {
        RouteTargetKind::SipTrunk => "sip_trunk",
        RouteTargetKind::Queue => "queue",
        RouteTargetKind::Voicemail => "voicemail",
        RouteTargetKind::Ivr => "ivr",
        RouteTargetKind::Realtime => "realtime",
    }
}

fn selection_label(strategy: RoutingSelectionStrategy) -> &'static str {
    match strategy {
        RoutingSelectionStrategy::RoundRobin => "roundrobin",
        RoutingSelectionStrategy::Weighted => "weighted",
        RoutingSelectionStrategy::Hash => "hash",
    }
}

/// The document a row stands for: `doc` — the stored route of that name, or
/// a new one — with the row's columns applied. Validates every cell it reads;
/// the document still needs the route-level validation afterwards.
pub(super) fn apply_row(
    mut doc: RouteDocument,
    row: &HashMap<String, String>,
) -> Result<RouteDocument, String> {
    let name = cell(row, "name").trim();
    if name.is_empty() {
        return Err("name is required".to_string());
    }
    doc.name = name.to_string();

    // A column the row does not have leaves its field alone.
    if let Some(value) = row.get("description") {
        doc.description = text_field(value);
    }
    if let Some(value) = row.get("owner") {
        doc.owner = text_field(value);
    }

    // Enumerations and numbers have no "empty": an empty cell leaves them.
    match cell(row, "direction").to_ascii_lowercase().as_str() {
        "" => {}
        "any" => doc.direction = RoutingDirection::Any,
        "inbound" => doc.direction = RoutingDirection::Inbound,
        "outbound" => doc.direction = RoutingDirection::Outbound,
        other => return Err(format!("direction \"{other}\" is not any, inbound or outbound")),
    }
    let priority = cell(row, "priority");
    if !priority.is_empty() {
        let value: i32 = priority
            .parse()
            .map_err(|_| format!("priority \"{priority}\" is not a whole number"))?;
        if !(0..=MAX_PRIORITY).contains(&value) {
            return Err(format!("priority {value} is not between 0 and {MAX_PRIORITY}"));
        }
        doc.priority = value;
    }
    let active = cell(row, "active");
    if !active.is_empty() {
        doc.disabled = !parse_bool(active)?;
    }

    for (column, key) in MATCHER_COLUMNS {
        if let Some(value) = row.get(*column) {
            set_map_value(&mut doc.matchers, key, value);
        }
    }
    for (column, value) in row {
        if let Some(name) = column.strip_prefix(HEADER_PREFIX) {
            set_map_value(&mut doc.matchers, &format!("{HEADER_PREFIX}{name}"), value);
        }
        if let Some(name) = column.strip_prefix(REWRITE_HEADER_PREFIX) {
            set_map_value(&mut doc.rewrite, &format!("{HEADER_PREFIX}{name}"), value);
        }
    }
    if let Some(value) = row.get("source_trunk") {
        doc.source_trunk = text_field(value);
    }

    match cell(row, "target_type")
        .to_ascii_lowercase()
        .replace('-', "_")
        .as_str()
    {
        "" => {}
        "sip_trunk" | "trunk" => doc.action.target_type = RouteTargetKind::SipTrunk,
        "queue" => doc.action.target_type = RouteTargetKind::Queue,
        "voicemail" => doc.action.target_type = RouteTargetKind::Voicemail,
        "ivr" => doc.action.target_type = RouteTargetKind::Ivr,
        "realtime" => doc.action.target_type = RouteTargetKind::Realtime,
        other => {
            return Err(format!(
                "target_type \"{other}\" is not one of sip_trunk, queue, voicemail, ivr, realtime"
            ));
        }
    }
    if let Some(value) = row.get("trunks") {
        doc.action.trunks = parse_trunks(value)?;
    }
    let select = cell(row, "select");
    if !select.is_empty() {
        doc.action.select = parse_select(select)?;
    }
    if let Some(value) = row.get("hash_key") {
        doc.action.hash_key = text_field(value);
    }

    // `target` is the destination of everything but a trunk route.
    let target = cell(row, "target");
    match doc.action.target_type {
        RouteTargetKind::SipTrunk => {
            if !target.is_empty() {
                return Err(
                    "target is only for queue, voicemail, ivr and realtime routes (a trunk route uses trunks)"
                        .to_string(),
                );
            }
        }
        RouteTargetKind::Queue => {
            doc.action.queue_file = text_field(target);
        }
        RouteTargetKind::Voicemail => {
            doc.action.voicemail_extension = text_field(target);
        }
        RouteTargetKind::Ivr => doc.action.ivr_file = text_field(target),
        RouteTargetKind::Realtime => doc.action.realtime_preset = text_field(target),
    }
    for (column, key) in REWRITE_COLUMNS {
        if let Some(value) = row.get(*column) {
            set_map_value(&mut doc.rewrite, key, value);
        }
    }

    // Fields the target type or selection does not keep are dropped by the
    // consistency pass — a cell that asked for one is a mistake, not a no-op.
    let label = target_type_label(&doc.action.target_type);
    let trunks_given = row
        .get("trunks")
        .is_some_and(|value| !value.is_empty());
    let hash_key_given = !cell(row, "hash_key").is_empty();
    doc.ensure_consistency();
    if trunks_given && doc.action.trunks.is_empty() {
        return Err(format!(
            "trunks do not apply to a {label} route (set target_type to sip_trunk)"
        ));
    }
    if hash_key_given && doc.action.hash_key.is_none() {
        return Err(
            "hash_key only applies to hash selection (set select to hash)".to_string(),
        );
    }
    Ok(doc)
}

/// A value as a CSV cell.

fn csv_cell(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if value.contains([',', '"', '\n', '\r'])
        || value.starts_with(' ')
        || value.ends_with(' ')
        || value.starts_with('#')
    {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// The matcher value for a column, read back under any spelling of its key.
pub(super) fn matcher_value(doc: &RouteDocument, column: &str) -> Option<String> {
    map_value(&doc.matchers, column)
}

/// The routes as CSV text: every column, then one `header.<Name>` column per
/// header matcher used (names in alphabetical order).
pub(super) fn export_csv(docs: &[RouteDocument]) -> String {
    // Header names as stored on the rules (the wire case), by name.
    let names_of = |map_of: fn(&RouteDocument) -> &JsonMap<String, Value>| {
        let mut names: Vec<String> = docs
            .iter()
            .flat_map(|doc| map_of(doc).keys())
            .filter_map(|key| {
                key.to_ascii_lowercase()
                    .starts_with(HEADER_PREFIX)
                    .then(|| key[HEADER_PREFIX.len()..].trim().to_string())
            })
            .filter(|name| !name.is_empty())
            .collect::<Vec<_>>();
        names.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()).then(a.cmp(b)));
        names.dedup();
        names
    };
    let header_names = names_of(|doc| &doc.matchers);
    let rewrite_header_names = names_of(|doc| &doc.rewrite);

    let mut columns: Vec<String> = COLUMNS.iter().map(|column| column.to_string()).collect();
    columns.extend(header_names.iter().map(|name| format!("{HEADER_PREFIX}{name}")));
    columns.extend(
        rewrite_header_names
            .iter()
            .map(|name| format!("{REWRITE_HEADER_PREFIX}{name}")),
    );

    let mut lines = Vec::with_capacity(docs.len() + 1);
    lines.push(columns.join(","));
    for doc in docs {
        let mut cells: Vec<String> = Vec::with_capacity(columns.len());
        for column in &columns {
            let value = match column.as_str() {
                "name" => doc.name.clone(),
                "description" => doc.description.clone().unwrap_or_default(),
                "owner" => doc.owner.clone().unwrap_or_default(),
                "direction" => doc.direction.as_str().to_string(),
                "priority" => doc.priority.to_string(),
                "active" => (!doc.disabled).to_string(),
                "source_trunk" => doc.source_trunk.clone().unwrap_or_default(),
                "target_type" => target_type_label(&doc.action.target_type).to_string(),
                "trunks" => doc
                    .action
                    .trunks
                    .iter()
                    .map(|trunk| {
                        if trunk.weight == 0 {
                            trunk.name.clone()
                        } else {
                            format!("{}:{}", trunk.name, trunk.weight)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("|"),
                "select" => selection_label(doc.action.select).to_string(),
                "hash_key" => doc.action.hash_key.clone().unwrap_or_default(),
                "target" => match doc.action.target_type {
                    RouteTargetKind::Queue => doc.action.queue_file.clone(),
                    RouteTargetKind::Voicemail => doc.action.voicemail_extension.clone(),
                    RouteTargetKind::Ivr => doc.action.ivr_file.clone(),
                    RouteTargetKind::Realtime => doc.action.realtime_preset.clone(),
                    RouteTargetKind::SipTrunk => None,
                }
                .unwrap_or_default(),
                other => {
                    if let Some(name) = other.strip_prefix(REWRITE_HEADER_PREFIX) {
                        doc.rewrite
                            .get(&format!("{HEADER_PREFIX}{name}"))
                            .map(|value| extract_string(value.clone()))
                            .unwrap_or_default()
                    } else if let Some(name) = other.strip_prefix(HEADER_PREFIX) {
                        doc.matchers
                            .get(&format!("{HEADER_PREFIX}{name}"))
                            .map(|value| extract_string(value.clone()))
                            .unwrap_or_default()
                    } else if let Some((_, key)) =
                        REWRITE_COLUMNS.iter().find(|(rewrite_column, _)| rewrite_column == &other)
                    {
                        map_value(&doc.rewrite, key).unwrap_or_default()
                    } else {
                        map_value(&doc.matchers, other).unwrap_or_default()
                    }
                }
            };
            cells.push(csv_cell(&value));
        }
        lines.push(cells.join(","));
    }
    lines.join("\n")
}


#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[(&str, &str)]) -> HashMap<String, String> {
        cells
            .iter()
            .map(|(column, value)| (column.to_string(), value.to_string()))
            .collect()
    }

    fn parsed(text: &str) -> Table {
        parse_csv(text).unwrap_or_else(|error| panic!("{error}: {text:?}"))
    }

    #[test]
    fn plain_rows_and_short_rows() {
        let table = parsed("Name,Priority,To_User_Prefix\ncarrier-a,100,138\ncarrier-b\n");
        assert_eq!(table.columns, ["name", "priority", "to_user_prefix"]);
        assert_eq!(table.rows.len(), 2);
        assert_eq!(table.rows[0], (2, row(&[("name", "carrier-a"), ("priority", "100"), ("to_user_prefix", "138")])));
        // A short row has every column; the missing ones are empty.
        assert_eq!(
            table.rows[1],
            (3, row(&[("name", "carrier-b"), ("priority", ""), ("to_user_prefix", "")]))
        );
    }

    #[test]
    fn quoted_fields_keep_commas_quotes_and_line_breaks() {
        let table = parsed("name,description\n\"a, b\",\"say \"\"hi\"\"\"\nmulti,\"two\nlines\"\n");
        assert_eq!(table.rows[0].1["description"], "say \"hi\"");
        assert_eq!(table.rows[1].0, 3, "the line the record starts on");
        assert_eq!(table.rows[1].1["description"], "two\nlines");
    }

    #[test]
    fn blank_lines_comments_bom_and_crlf_are_tolerated() {
        let table = parsed("\u{feff}# a comment\r\nname,to_user_prefix\r\n\r\n# another\n  a,138 \r\nb,139\r\n\r\n");
        assert_eq!(table.rows.len(), 2);
        assert_eq!(table.rows[0], (5, row(&[("name", "a"), ("to_user_prefix", "138")])));
        assert_eq!(table.rows[1].1["name"], "b");
    }

    #[test]
    fn a_table_may_have_twenty_thousand_rows_but_no_more() {
        let header = "name,priority\n";
        let row = "r,100\n";
        let at_limit = format!("{header}{}", row.repeat(20_000));
        assert_eq!(parse_csv(&at_limit).expect("20,000 rows import").rows.len(), 20_000);
        let over = format!("{at_limit}{row}");
        assert_eq!(parse_csv(&over).unwrap_err(), "More than 20000 rows: split the file");
    }

    #[test]
    fn a_record_may_end_right_after_a_comma() {
        let table = parsed("name,to_user_prefix,trunks\na,138,\nb,139,");
        assert_eq!(table.rows[0].1["trunks"], "");
        assert_eq!(table.rows[1], (3, row(&[("name", "b"), ("to_user_prefix", "139"), ("trunks", "")])));
        // The very last cell of the text, too.
        let table = parsed("name,priority\na,");
        assert_eq!(table.rows[0].1["priority"], "");
        let table = parsed("name,priority\na,\"138\"");
        assert_eq!(table.rows[0].1["priority"], "138");
    }

    #[test]
    fn a_quoted_value_may_start_with_a_hash() {
        let table = parsed("name\n\"#1 route\"\n");
        assert_eq!(table.rows[0].1["name"], "#1 route");
    }

    #[test]
    fn header_names_are_normalised_but_header_names_keep_their_case() {
        let table = parsed("NAME,To-User-Prefix,Header.Diversion,REWRITE_HEADER.Vendor-Notify\na,138,unconditional,1\n");
        assert_eq!(
            table.columns,
            ["name", "to_user_prefix", "header.Diversion", "rewrite_header.Vendor-Notify"]
        );
        assert_eq!(normalize_column(" Header.Vendor-Test "), "header.Vendor-Test");
        assert!(!is_known_column("header."));
        assert!(is_known_column("rewrite_header.X"));
        assert!(!is_known_column("notes"));
        assert!(!is_known_column("priority_y"));
    }

    #[test]
    fn malformed_text_is_refused_with_the_line() {
        assert!(parse_csv("").unwrap_err().contains("no header"));
        assert!(parse_csv("name,priority\n").unwrap_err().contains("no data rows"));
        assert_eq!(parse_csv("priority,to_user\n1,138\n").unwrap_err(), "The header has no \"name\" column");
        assert!(parse_csv("name,name\na,b\n").unwrap_err().contains("repeats the column \"name\""));
        assert!(parse_csv("name,,priority\na,b,c\n").unwrap_err().contains("empty column name (column 2)"));
        assert_eq!(parse_csv("name,priority\na,1,2\n").unwrap_err(), "Line 2: 3 values for 2 columns");
        assert_eq!(parse_csv("name,priority\na,\"1\n").unwrap_err(), "Line 2: a quoted field is not closed");
    }

    fn stored_doc() -> RouteDocument {
        // A route as the console stores it, in the spellings the form uses.
        let mut doc = RouteDocument {
            name: "international".into(),
            description: Some("keep me".into()),
            owner: Some("ops".into()),
            priority: 200,
            notes: vec!["a note the CSV has no column for".into()],
            ..Default::default()
        };
        doc.matchers
            .insert("to-user-prefix".into(), "+86".into());
        doc.matchers.insert("from_user".into(), "^1".into());
        doc.matchers.insert("header.Diversion".into(), "unconditional".into());
        doc
    }

    fn json_of(doc: &RouteDocument) -> Value {
        serde_json::to_value(doc).unwrap()
    }

    #[test]
    fn only_the_columns_present_are_written() {
        let after = apply_row(stored_doc(), &row(&[("name", "international"), ("to_user_prefix", "+852")])).unwrap();
        assert_eq!(map_value(&after.matchers, "to_user_prefix").as_deref(), Some("+852"));
        assert_eq!(after.description.as_deref(), Some("keep me"));
        assert_eq!(after.owner.as_deref(), Some("ops"));
        assert_eq!(after.priority, 200);
        assert_eq!(map_value(&after.matchers, "from_user").as_deref(), Some("^1"));
        assert_eq!(after.notes, ["a note the CSV has no column for"]);
        assert_eq!(map_value(&after.matchers, "header.Diversion").as_deref(), Some("unconditional"));
    }

    #[test]
    fn an_empty_cell_clears_its_column_in_any_spelling() {
        let after = apply_row(
            stored_doc(),
            &row(&[("name", "international"), ("to_user_prefix", ""), ("description", ""), ("header.diversion", "")]),
        )
        .unwrap();
        // The stored `to-user-prefix` spelling goes with the `to_user_prefix` column.
        assert!(map_value(&after.matchers, "to.user.prefix").is_none());
        assert!(!after.matchers.contains_key("to-user-prefix"));
        assert!(after.description.is_none());
        assert!(map_value(&after.matchers, "header.diversion").is_none(), "a header name matches whatever its case");
        assert_eq!(map_value(&after.matchers, "from_user").as_deref(), Some("^1"));
    }

    #[test]
    fn a_minimal_row_makes_a_default_route() {
        let after = apply_row(
            RouteDocument::default(),
            &row(&[("name", "mobile"), ("to_user_prefix", "138"), ("trunks", "carrier-a|carrier-b:30|carrier-a")]),
        )
        .unwrap();
        // A minimal row is unrestricted — `any` is the stored default since
        // the direction column started being enforced.
        assert_eq!(after.direction, RoutingDirection::Any);
        assert_eq!(after.priority, 100);
        assert!(!after.disabled);
        assert!(matches!(after.action.target_type, RouteTargetKind::SipTrunk));
        assert!(matches!(after.action.select, RoutingSelectionStrategy::RoundRobin));
        assert_eq!(
            after.action.trunks,
            [
                RouteTrunkDocument { name: "carrier-a".into(), weight: 0 },
                RouteTrunkDocument { name: "carrier-b".into(), weight: 30 },
            ]
        );
    }

    #[test]
    fn target_is_read_by_the_target_type() {
        let cases: [(&str, fn(&RouteDocument) -> Option<String>); 4] = [
            ("queue", |doc| doc.action.queue_file.clone()),
            ("voicemail", |doc| doc.action.voicemail_extension.clone()),
            ("ivr", |doc| doc.action.ivr_file.clone()),
            ("realtime", |doc| doc.action.realtime_preset.clone()),
        ];
        for (kind, read) in cases {
            let after = apply_row(
                RouteDocument::default(),
                &row(&[("name", "x"), ("target_type", kind), ("target", "main"), ("trunks", "")]),
            )
            .unwrap();
            assert_eq!(read(&after).as_deref(), Some("main"), "{kind}");
        }
        let after = apply_row(
            RouteDocument::default(),
            &row(&[("name", "x"), ("target_type", "SIP-TRUNK"), ("select", "hash"), ("hash_key", "to.user"), ("active", "no"), ("direction", "inbound"), ("priority", "0")]),
        )
        .unwrap();
        assert!(matches!(after.action.target_type, RouteTargetKind::SipTrunk));
        assert!(matches!(after.action.select, RoutingSelectionStrategy::Hash));
        assert_eq!(after.action.hash_key.as_deref(), Some("to.user"));
        assert!(after.disabled);
        assert_eq!(after.direction, RoutingDirection::Inbound);
        assert_eq!(after.priority, 0);

        let after = apply_row(
            RouteDocument::default(),
            &row(&[("name", "x"), ("direction", "any"), ("priority", "0")]),
        )
        .unwrap();
        assert_eq!(
            after.direction,
            RoutingDirection::Any,
            "\"any\" is accepted (rows upgraded by the route_direction_any migration)"
        );
    }

    #[test]
    fn rewrite_columns_and_rewrite_headers() {
        let after = apply_row(
            RouteDocument::default(),
            &row(&[
                ("name", "x"),
                ("to_user_prefix", "0"),
                ("rewrite_to_user", "{1}"),
                ("rewrite_from_host", "pbx.local"),
                ("rewrite_header.Vendor-Notify", "1"),
            ]),
        )
        .unwrap();
        assert_eq!(map_value(&after.rewrite, "to_user").as_deref(), Some("{1}"));
        assert_eq!(map_value(&after.rewrite, "from_host").as_deref(), Some("pbx.local"));
        assert_eq!(map_value(&after.rewrite, "header.Vendor-Notify").as_deref(), Some("1"));
    }

    #[test]
    fn bad_cells_are_errors_not_guesses() {
        let base = [("name", "x")];
        for (extra, expected) in [
            (vec![("priority", "high")], "priority \"high\" is not a whole number"),
            (vec![("priority", "10001")], "priority 10001 is not between 0 and 10000"),
            (vec![("priority", "-1")], "priority -1 is not between 0 and 10000"),
            (vec![("direction", "sideways")], "direction \"sideways\" is not any, inbound or outbound"),
            (vec![("active", "maybe")], "active \"maybe\" is not true or false"),
            (vec![("select", "random")], "select \"random\" is not roundrobin, weighted or hash"),
            (vec![("target_type", "fax")], "target_type \"fax\" is not one of"),
            (vec![("trunks", "carrier:x")], "trunks: weight \"x\" is not a whole number"),
            (vec![("trunks", "carrier|:30")], "trunks: an entry has no name"),
            // Dropped by the consistency pass, so refused rather than ignored.
            (vec![("target", "main")], "target is only for queue, voicemail, ivr and realtime routes"),
            (vec![("hash_key", "to.user")], "hash_key only applies to hash selection"),
            (vec![("target_type", "queue"), ("target", "main"), ("trunks", "carrier-a")], "trunks do not apply to a queue route"),
        ] {
            let mut cells: Vec<(&str, &str)> = base.to_vec();
            cells.extend(extra);
            let error = apply_row(RouteDocument::default(), &row(&cells)).err().unwrap_or_else(|| panic!("{cells:?} should be refused"));
            assert!(error.contains(expected), "{cells:?}: {error}");
        }
        assert_eq!(apply_row(RouteDocument::default(), &row(&[("name", " ")])).unwrap_err(), "name is required");
    }

    fn exportable_doc(name: &str) -> RouteDocument {
        let mut doc = RouteDocument {
            name: name.into(),
            description: Some("a, \"quoted\" #value".into()),
            owner: Some("ops".into()),
            direction: RoutingDirection::Inbound,
            priority: 250,
            disabled: true,
            source_trunk: Some("carrier-in".into()),
            notes: vec!["not in the CSV".into()],
            ..Default::default()
        };
        doc.matchers.insert("to_user_prefix".into(), "+8613".into());
        doc.matchers.insert("header.Diversion".into(), "unconditional".into());
        doc.matchers.insert("header.Vendor-Customer-Id".into(), "42".into());
        doc.rewrite.insert("to_user".into(), "{1}".into());
        doc.rewrite.insert("header.Vendor-Notify".into(), "1".into());
        doc.action.trunks = vec![
            RouteTrunkDocument { name: "carrier-a".into(), weight: 0 },
            RouteTrunkDocument { name: "carrier-b".into(), weight: 30 },
        ];
        doc.action.select = RoutingSelectionStrategy::Weighted;
        doc.ensure_consistency();
        doc
    }

    #[test]
    fn export_then_import_is_the_same_route() {
        let mut hashed = exportable_doc("#1 hash, route");
        hashed.matchers.clear();
        hashed.rewrite.clear();
        hashed.action.trunks.clear();
        hashed.action.select = RoutingSelectionStrategy::Hash;
        hashed.action.hash_key = Some("from.user".into());
        hashed.ensure_consistency();

        let mut queued = exportable_doc("to-queue");
        queued.matchers.clear();
        queued.action.trunks.clear();
        queued.action.target_type = RouteTargetKind::Queue;
        queued.action.queue_file = Some("db://queues/main.generated.toml".into());
        queued.ensure_consistency();

        let docs = vec![exportable_doc("international"), hashed, queued];
        let text = export_csv(&docs);
        let table = parsed(&text);
        assert_eq!(table.rows.len(), 3);

        for (doc, (_, cells)) in docs.iter().zip(&table.rows) {
            let after = apply_row(RouteDocument::default(), cells).unwrap();
            let mut expected = doc.clone();
            expected.notes.clear(); // the one field without a column
            assert_eq!(json_of(&after), json_of(&expected), "{}", doc.name);
        }
    }

    #[test]
    fn export_quotes_what_the_parser_needs() {
        let text = export_csv(&[exportable_doc("#1 route")]);
        let first = text.lines().nth(1).unwrap();
        assert!(first.starts_with("\"#1 route\","), "{first}");
        assert!(first.contains("\"a, \"\"quoted\"\" #value\""), "{first}");
        let columns: Vec<String> = text.lines().next().unwrap().split(',').map(str::to_string).collect();
        assert_eq!(columns.last().unwrap(), "rewrite_header.Vendor-Notify");
        assert_eq!(
            columns[columns.len() - 3..],
            ["header.Diversion", "header.Vendor-Customer-Id", "rewrite_header.Vendor-Notify"]
        );
    }
}
