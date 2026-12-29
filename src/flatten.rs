//! Flattening of Notion page property values into plain display strings.
//!
//! Notion returns each page property as an object like
//! `{ "id": "...", "type": "select", "select": { "id": "...", "name": "High", ... } }`.
//! [`flatten_property`] converts such a value into a single line of text. Missing, `null` or empty
//! values flatten to `""` so callers can tell "no value" apart from data; use
//! [`flatten_property_or_dash`] when a visible `"—"` placeholder is wanted.
//!
//! Display conventions (documented, covered by tests):
//! - `title` / `rich_text`: rich text items concatenated (prefers `plain_text`, falls back to
//!   `text.content` / `equation.expression` / mention details).
//! - `select` / `status`: option `name`.
//! - `multi_select`: option names joined with `", "`.
//! - `date`: `YYYY-MM-DD` for dates; datetimes as `YYYY-MM-DD HH:MM` (seconds kept when non-zero,
//!   `Z` shown as ` UTC`, numeric offsets as ` UTC+HH:MM`, fractional seconds dropped); ranges as
//!   `start → end`; a non-null `time_zone` is appended as ` (Zone/Name)`.
//! - `number`: integers without a trailing `.0`, other numbers as given.
//! - `checkbox` / boolean `formula`: `Yes` / `No`.
//! - `formula`: best effort for `number`, `string`, `boolean`, `date` results.
//! - `rollup`: best effort for `number`, `date`, `array` (each array item flattened and joined
//!   with `", "`); `unsupported` / `incomplete` flatten to `""`.
//! - `relation`: related page IDs joined with `", "`; when a name map is supplied
//!   ([`flatten_property_with_relations`]) names replace IDs where known.
//! - Extra best-effort types: `url`, `email`, `phone_number`, `created_time`,
//!   `last_edited_time`, `unique_id`, `people`, `files`, `created_by`, `last_edited_by`.
//! - Unknown types and unknown non-string payloads flatten to `""` (never panic).

use serde_json::{Map, Value};
use std::collections::HashMap;

/// Placeholder returned by [`flatten_property_or_dash`] for empty values.
pub const EMPTY_DISPLAY: &str = "—";

/// Flattens one Notion property value into plain text (`""` when missing/empty).
pub fn flatten_property(property: &Value) -> String {
    flatten_property_with_relations(property, &HashMap::new())
}

/// Flattens one Notion property value, returning `"—"` when the flattened text is empty.
pub fn flatten_property_or_dash(property: &Value) -> String {
    let value = flatten_property(property);
    if value.trim().is_empty() {
        EMPTY_DISPLAY.to_string()
    } else {
        value
    }
}

/// Flattens one Notion property value, resolving `relation` page IDs to names when present in
/// `relation_names` (keys may be dashed or undashed IDs).
pub fn flatten_property_with_relations(
    property: &Value,
    relation_names: &HashMap<String, String>,
) -> String {
    let Some(object) = property.as_object() else {
        return String::new();
    };
    flatten_typed_object(object, relation_names)
}

/// Flattens a page `properties` map into `(property name, flattened text)` pairs.
pub fn flatten_properties(properties: &Map<String, Value>) -> Vec<(String, String)> {
    properties
        .iter()
        .map(|(name, value)| (name.clone(), flatten_property(value)))
        .collect()
}

/// Extracts the related page IDs from a `relation` property value (empty for other shapes).
pub fn extract_relation_ids(property: &Value) -> Vec<String> {
    let Some(object) = property.as_object() else {
        return Vec::new();
    };
    if object.get("type").and_then(Value::as_str) != Some("relation") {
        return Vec::new();
    }
    let Some(items) = object.get("relation").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// Flattens an object shaped `{ "type": "<type>", "<type>": <payload> }` (a page property or a
/// rollup array item).
fn flatten_typed_object(object: &Map<String, Value>, relation_names: &HashMap<String, String>) -> String {
    let Some(type_name) = object.get("type").and_then(Value::as_str) else {
        return String::new();
    };
    let Some(payload) = object.get(type_name) else {
        return String::new();
    };
    if payload.is_null() {
        return String::new();
    }
    flatten_typed_payload(type_name, payload, relation_names)
}

fn flatten_typed_payload(
    type_name: &str,
    payload: &Value,
    relation_names: &HashMap<String, String>,
) -> String {
    match type_name {
        "title" | "rich_text" => rich_text_value(payload),
        "select" | "status" => payload
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        "date" => date_value(payload),
        "number" => format_number(payload),
        "checkbox" => format_bool(payload.as_bool()),
        "multi_select" => multi_select_value(payload),
        "formula" => formula_value(payload),
        "rollup" => rollup_value(payload, relation_names),
        "relation" => relation_value(payload, relation_names),
        "url" | "email" | "phone_number" => payload.as_str().unwrap_or("").to_string(),
        "created_time" | "last_edited_time" => payload
            .as_str()
            .map(format_datetime)
            .unwrap_or_default(),
        "unique_id" => unique_id_value(payload),
        "people" => people_value(payload),
        "created_by" | "last_edited_by" => user_value(payload),
        "files" => files_value(payload),
        "button" | "verification" => String::new(),
        // Safe fallback for unknown types: only plain scalar strings are shown.
        _ => payload.as_str().unwrap_or("").to_string(),
    }
}

fn rich_text_value(payload: &Value) -> String {
    let Some(items) = payload.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for item in items {
        out.push_str(&rich_text_item(item));
    }
    out
}

fn rich_text_item(item: &Value) -> String {
    let Some(object) = item.as_object() else {
        return String::new();
    };
    if let Some(plain) = object.get("plain_text").and_then(Value::as_str) {
        return plain.to_string();
    }
    if let Some(content) = object
        .get("text")
        .and_then(|text| text.get("content"))
        .and_then(Value::as_str)
    {
        return content.to_string();
    }
    if let Some(expression) = object
        .get("equation")
        .and_then(|equation| equation.get("expression"))
        .and_then(Value::as_str)
    {
        return expression.to_string();
    }
    if let Some(mention) = object.get("mention").and_then(Value::as_object) {
        let mention_type = mention.get("type").and_then(Value::as_str).unwrap_or("");
        match mention_type {
            "user" => {
                if let Some(user) = mention.get("user") {
                    return user_value(user);
                }
            }
            "page" => {
                if let Some(id) = mention.get("page").and_then(|p| p.get("id")).and_then(Value::as_str) {
                    return id.to_string();
                }
            }
            "database" => {
                if let Some(id) = mention
                    .get("database")
                    .and_then(|d| d.get("id"))
                    .and_then(Value::as_str)
                {
                    return id.to_string();
                }
            }
            "data_source" => {
                if let Some(id) = mention
                    .get("data_source")
                    .and_then(|d| d.get("id"))
                    .and_then(Value::as_str)
                {
                    return id.to_string();
                }
            }
            "date" => {
                if let Some(date) = mention.get("date") {
                    return date_value(date);
                }
            }
            "link_preview" => {
                if let Some(url) = mention
                    .get("link_preview")
                    .and_then(|l| l.get("url"))
                    .and_then(Value::as_str)
                {
                    return url.to_string();
                }
            }
            "link_mention" => {
                if let Some(href) = mention
                    .get("link_mention")
                    .and_then(|l| l.get("href"))
                    .and_then(Value::as_str)
                {
                    return href.to_string();
                }
            }
            "template_mention" => {
                if let Some(template) = mention.get("template_mention").and_then(Value::as_object) {
                    if let Some(date) = template.get("template_mention_date").and_then(Value::as_str) {
                        return date.to_string();
                    }
                    if template
                        .get("template_mention_user")
                        .and_then(Value::as_str)
                        .is_some()
                    {
                        return "@me".to_string();
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(href) = object.get("href").and_then(Value::as_str) {
        return href.to_string();
    }
    String::new()
}

fn date_value(payload: &Value) -> String {
    let Some(object) = payload.as_object() else {
        return String::new();
    };
    let Some(start) = object
        .get("start")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return String::new();
    };
    let end = object
        .get("end")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .filter(|value| *value != start);
    let time_zone = object
        .get("time_zone")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let mut out = match end {
        Some(end) => format!("{} → {}", format_datetime(start), format_datetime(end)),
        None => format_datetime(start),
    };
    if let Some(time_zone) = time_zone {
        out.push_str(&format!(" ({time_zone})"));
    }
    out
}

/// Formats an ISO-8601 date or datetime string into a readable form without external crates.
pub fn format_datetime(raw: &str) -> String {
    let value = raw.trim();
    let Some((date, time)) = value.split_once('T') else {
        return value.to_string();
    };
    let (main_time, suffix) = split_time_suffix(time);
    let mut parts: Vec<&str> = main_time.split(':').collect();
    if parts.len() >= 3 && parts[2] == "00" {
        parts.truncate(2);
    }
    let time_text = parts.join(":");
    let suffix_text = match suffix {
        Some("Z") | Some("z") => " UTC".to_string(),
        Some(offset) if !offset.is_empty() => format!(" UTC{offset}"),
        _ => String::new(),
    };
    format!("{date} {time_text}{suffix_text}")
}

fn split_time_suffix(time: &str) -> (&str, Option<&str>) {
    let suffix_index = time.find(['Z', 'z', '+', '-']);
    let (main, suffix) = match suffix_index {
        Some(index) => (&time[..index], Some(&time[index..])),
        None => (time, None),
    };
    let main = main.split('.').next().unwrap_or(main);
    (main, suffix)
}

fn format_number(payload: &Value) -> String {
    if let Some(integer) = payload.as_i64() {
        return integer.to_string();
    }
    if let Some(unsigned) = payload.as_u64() {
        return unsigned.to_string();
    }
    if let Some(float) = payload.as_f64() {
        if !float.is_finite() {
            return String::new();
        }
        if float.fract() == 0.0 && float.abs() < 1e15 {
            return format!("{}", float as i64);
        }
        return payload.to_string();
    }
    payload.as_str().unwrap_or("").to_string()
}

fn format_bool(value: Option<bool>) -> String {
    match value {
        Some(true) => "Yes".to_string(),
        Some(false) => "No".to_string(),
        None => String::new(),
    }
}

fn multi_select_value(payload: &Value) -> String {
    let Some(items) = payload.as_array() else {
        return String::new();
    };
    join_non_empty(
        items.iter().map(|item| {
            item.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        }),
        ", ",
    )
}

fn formula_value(payload: &Value) -> String {
    let Some(object) = payload.as_object() else {
        return String::new();
    };
    let result_type = object
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| {
            ["string", "number", "boolean", "date"]
                .into_iter()
                .find(|key| object.contains_key(*key))
        });
    let Some(result_type) = result_type else {
        return String::new();
    };
    match result_type {
        "string" => object
            .get("string")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        "number" => object.get("number").map(format_number).unwrap_or_default(),
        "boolean" => format_bool(object.get("boolean").and_then(Value::as_bool)),
        "date" => object.get("date").map(date_value).unwrap_or_default(),
        other => match object.get(other) {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Number(_)) => format_number(&object[other]),
            Some(Value::Bool(value)) => format_bool(Some(*value)),
            _ => String::new(),
        },
    }
}

fn rollup_value(payload: &Value, relation_names: &HashMap<String, String>) -> String {
    let Some(object) = payload.as_object() else {
        return String::new();
    };
    let rollup_type = object.get("type").and_then(Value::as_str).unwrap_or("");
    match rollup_type {
        "number" => object.get("number").map(format_number).unwrap_or_default(),
        "date" => object.get("date").map(date_value).unwrap_or_default(),
        "array" => rollup_array(object, relation_names),
        "unsupported" | "incomplete" => String::new(),
        _ => {
            if object.get("array").is_some() {
                rollup_array(object, relation_names)
            } else if let Some(number) = object.get("number") {
                format_number(number)
            } else if let Some(date) = object.get("date") {
                date_value(date)
            } else {
                String::new()
            }
        }
    }
}

fn rollup_array(object: &Map<String, Value>, relation_names: &HashMap<String, String>) -> String {
    let Some(items) = object.get("array").and_then(Value::as_array) else {
        return String::new();
    };
    join_non_empty(
        items.iter().map(|item| match item.as_object() {
            Some(item_object) => flatten_typed_object(item_object, relation_names),
            None => String::new(),
        }),
        ", ",
    )
}

fn relation_value(payload: &Value, relation_names: &HashMap<String, String>) -> String {
    let Some(items) = payload.as_array() else {
        return String::new();
    };
    join_non_empty(
        items.iter().map(|item| {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                return String::new();
            };
            if let Some(name) = relation_names.get(id).filter(|name| !name.trim().is_empty()) {
                return name.clone();
            }
            let undashed = id.replace('-', "");
            if let Some(name) = relation_names
                .get(&undashed)
                .filter(|name| !name.trim().is_empty())
            {
                return name.clone();
            }
            id.to_string()
        }),
        ", ",
    )
}

fn unique_id_value(payload: &Value) -> String {
    let Some(object) = payload.as_object() else {
        return String::new();
    };
    let prefix = object
        .get("prefix")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|prefix| !prefix.is_empty());
    let number = object.get("number").map(format_number).unwrap_or_default();
    if number.is_empty() {
        return prefix.unwrap_or("").to_string();
    }
    match prefix {
        Some(prefix) => format!("{prefix}-{number}"),
        None => number,
    }
}

fn people_value(payload: &Value) -> String {
    let Some(items) = payload.as_array() else {
        return String::new();
    };
    join_non_empty(items.iter().map(user_value), ", ")
}

fn user_value(payload: &Value) -> String {
    let Some(object) = payload.as_object() else {
        return String::new();
    };
    if let Some(name) = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        return name.to_string();
    }
    if let Some(email) = object
        .get("person")
        .and_then(Value::as_object)
        .and_then(|person| person.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|email| !email.is_empty())
    {
        return email.to_string();
    }
    object
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn files_value(payload: &Value) -> String {
    let Some(items) = payload.as_array() else {
        return String::new();
    };
    join_non_empty(
        items.iter().map(|item| {
            if let Some(name) = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                return name.to_string();
            }
            if let Some(caption) = item
                .get("caption")
                .and_then(Value::as_array)
                .map(|items| rich_text_value(&Value::Array(items.clone())))
                .filter(|caption| !caption.is_empty())
            {
                return caption;
            }
            item.pointer("/external/url")
                .and_then(Value::as_str)
                .or_else(|| item.pointer("/file/url").and_then(Value::as_str))
                .unwrap_or("")
                .to_string()
        }),
        ", ",
    )
}

fn join_non_empty(items: impl Iterator<Item = String>, separator: &str) -> String {
    let mut out = String::new();
    for item in items {
        if item.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str(separator);
        }
        out.push_str(&item);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn flattens_title_and_rich_text_arrays() {
        let title = json!({
            "id": "title",
            "type": "title",
            "title": [
                { "type": "text", "text": { "content": "Fix " }, "plain_text": "Fix ", "href": null },
                { "type": "text", "text": { "content": "tray menu" }, "plain_text": "tray menu", "href": null }
            ]
        });
        assert_eq!(flatten_property(&title), "Fix tray menu");

        let rich = json!({
            "type": "rich_text",
            "rich_text": [
                { "type": "text", "text": { "content": "Owner: " } },
                { "type": "mention", "mention": { "type": "user", "user": { "object": "user", "id": "u1", "name": "Ana" } } },
                { "type": "equation", "equation": { "expression": "x^2" } }
            ]
        });
        assert_eq!(flatten_property(&rich), "Owner: Anax^2");

        let date_mention = json!({
            "type": "rich_text",
            "rich_text": [
                { "type": "mention", "mention": { "type": "date", "date": { "start": "2026-12-29", "end": null, "time_zone": null } } }
            ]
        });
        assert_eq!(flatten_property(&date_mention), "2026-12-29");
    }

    #[test]
    fn flattens_select_status_and_multi_select() {
        let select = json!({
            "id": "p1", "type": "select",
            "select": { "id": "opt1", "name": "High", "color": "red", "description": null }
        });
        assert_eq!(flatten_property(&select), "High");
        assert_eq!(flatten_property(&json!({ "type": "select", "select": null })), "");

        let status = json!({
            "id": "p2", "type": "status",
            "status": { "id": "st1", "name": "In Progress", "color": "blue", "description": null }
        });
        assert_eq!(flatten_property(&status), "In Progress");
        assert_eq!(flatten_property(&json!({ "type": "status", "status": null })), "");

        let multi = json!({
            "id": "p3", "type": "multi_select",
            "multi_select": [
                { "id": "a", "name": "backend", "color": "blue" },
                { "id": "b", "name": "urgent", "color": "red" }
            ]
        });
        assert_eq!(flatten_property(&multi), "backend, urgent");
        assert_eq!(flatten_property(&json!({ "type": "multi_select", "multi_select": [] })), "");
        assert_eq!(
            flatten_property_or_dash(&json!({ "type": "multi_select", "multi_select": [] })),
            "—"
        );
    }

    #[test]
    fn flattens_dates_single_range_datetime_and_timezone() {
        let single = json!({
            "type": "date",
            "date": { "start": "2026-12-29", "end": null, "time_zone": null }
        });
        assert_eq!(flatten_property(&single), "2026-12-29");

        let range = json!({
            "type": "date",
            "date": { "start": "2026-12-29", "end": "2026-12-31", "time_zone": null }
        });
        assert_eq!(flatten_property(&range), "2026-12-29 → 2026-12-31");

        let datetime = json!({
            "type": "date",
            "date": { "start": "2026-12-29T14:30:00.000Z", "end": null, "time_zone": "Europe/Berlin" }
        });
        assert_eq!(flatten_property(&datetime), "2026-12-29 14:30 UTC (Europe/Berlin)");

        let offset = json!({
            "type": "date",
            "date": { "start": "2026-12-29T14:30:45.123+01:00", "end": "2026-12-29T16:00:00+01:00", "time_zone": null }
        });
        assert_eq!(
            flatten_property(&offset),
            "2026-12-29 14:30:45 UTC+01:00 → 2026-12-29 16:00 UTC+01:00"
        );

        let same_range = json!({
            "type": "date",
            "date": { "start": "2026-12-29", "end": "2026-12-29", "time_zone": null }
        });
        assert_eq!(flatten_property(&same_range), "2026-12-29");

        let empty = json!({ "type": "date", "date": null });
        assert_eq!(flatten_property(&empty), "");
        assert_eq!(
            flatten_property(&json!({ "type": "date", "date": { "start": "", "end": null, "time_zone": null } })),
            ""
        );
    }

    #[test]
    fn flattens_numbers_and_checkboxes() {
        assert_eq!(
            flatten_property(&json!({ "type": "number", "number": 42 })),
            "42"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "number", "number": -3.5 })),
            "-3.5"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "number", "number": 7.0 })),
            "7"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "number", "number": null })),
            ""
        );

        assert_eq!(
            flatten_property(&json!({ "type": "checkbox", "checkbox": true })),
            "Yes"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "checkbox", "checkbox": false })),
            "No"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "checkbox", "checkbox": null })),
            ""
        );
    }

    #[test]
    fn flattens_formula_variants() {
        assert_eq!(
            flatten_property(&json!({ "type": "formula", "formula": { "type": "number", "number": 12.5 } })),
            "12.5"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "formula", "formula": { "type": "string", "string": "Done" } })),
            "Done"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "formula", "formula": { "type": "boolean", "boolean": true } })),
            "Yes"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "formula", "formula": { "type": "date", "date": { "start": "2026-12-29", "end": null, "time_zone": null } } })),
            "2026-12-29"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "formula", "formula": { "type": "number", "number": null } })),
            ""
        );
        assert_eq!(
            flatten_property(&json!({ "type": "formula", "formula": { "type": "string", "string": null } })),
            ""
        );
        assert_eq!(
            flatten_property(&json!({ "type": "formula", "formula": { "type": "date", "date": null } })),
            ""
        );
    }

    #[test]
    fn flattens_rollup_variants() {
        assert_eq!(
            flatten_property(&json!({ "type": "rollup", "rollup": { "type": "number", "number": 5, "function": "count" } })),
            "5"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "rollup", "rollup": { "type": "number", "number": null, "function": "sum" } })),
            ""
        );
        assert_eq!(
            flatten_property(&json!({ "type": "rollup", "rollup": { "type": "date", "date": { "start": "2026-12-29", "end": null, "time_zone": null }, "function": "latest_date" } })),
            "2026-12-29"
        );
        assert_eq!(
            flatten_property(&json!({
                "type": "rollup",
                "rollup": {
                    "type": "array",
                    "function": "show_original",
                    "array": [
                        { "type": "title", "title": [ { "type": "text", "plain_text": "Alpha", "text": { "content": "Alpha" } } ] },
                        { "type": "rich_text", "rich_text": [ { "type": "text", "plain_text": "Beta", "text": { "content": "Beta" } } ] },
                        { "type": "number", "number": 3 }
                    ]
                }
            })),
            "Alpha, Beta, 3"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "rollup", "rollup": { "type": "array", "array": [] } })),
            ""
        );
        assert_eq!(
            flatten_property(&json!({ "type": "rollup", "rollup": { "type": "unsupported", "function": "count" } })),
            ""
        );
        assert_eq!(
            flatten_property(&json!({ "type": "rollup", "rollup": { "type": "incomplete" } })),
            ""
        );
        assert_eq!(
            flatten_property(&json!({ "type": "rollup", "rollup": null })),
            ""
        );
    }

    #[test]
    fn flattens_relations_with_ids_and_name_map() {
        let relation = json!({
            "id": "rel",
            "type": "relation",
            "relation": [
                { "id": "16f3e1c2-9b6a-4f5e-8f1a-7c2d3e4f5a6b", "type": "dual_property" },
                { "id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee" }
            ],
            "has_more": false
        });
        assert_eq!(
            flatten_property(&relation),
            "16f3e1c2-9b6a-4f5e-8f1a-7c2d3e4f5a6b, aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
        );
        assert_eq!(extract_relation_ids(&relation).len(), 2);

        let mut names = HashMap::new();
        names.insert("16f3e1c2-9b6a-4f5e-8f1a-7c2d3e4f5a6b".to_string(), "Project Alpha".to_string());
        names.insert("aaaaaaaabbbbccccddddeeeeeeeeeeee".to_string(), "Project Beta".to_string());
        assert_eq!(
            flatten_property_with_relations(&relation, &names),
            "Project Alpha, Project Beta"
        );

        assert_eq!(
            flatten_property(&json!({ "type": "relation", "relation": [], "has_more": false })),
            ""
        );
        assert_eq!(
            flatten_property(&json!({ "type": "relation", "relation": null })),
            ""
        );
    }

    #[test]
    fn handles_extra_types_and_safe_fallback_without_panics() {
        assert_eq!(
            flatten_property(&json!({ "type": "url", "url": "https://example.com/a" })),
            "https://example.com/a"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "email", "email": "ana@example.com" })),
            "ana@example.com"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "phone_number", "phone_number": "+1 555 0100" })),
            "+1 555 0100"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "created_time", "created_time": "2026-12-29T10:00:00.000Z" })),
            "2026-12-29 10:00 UTC"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "unique_id", "unique_id": { "prefix": "OSD", "number": 64 } })),
            "OSD-64"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "people", "people": [ { "object": "user", "id": "u1", "name": "Ana" }, { "object": "user", "id": "u2", "name": null } ] })),
            "Ana, u2"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "files", "files": [ { "name": "spec.pdf", "type": "file" }, { "name": "logo.png", "type": "external" } ] })),
            "spec.pdf, logo.png"
        );
        assert_eq!(
            flatten_property(&json!({ "type": "created_by", "created_by": { "object": "user", "id": "u1", "name": "Ana" } })),
            "Ana"
        );

        // Unknown types: safe fallback (string payload or empty), never a panic.
        assert_eq!(
            flatten_property(&json!({ "type": "mystery", "mystery": { "nested": true } })),
            ""
        );
        assert_eq!(
            flatten_property(&json!({ "type": "mystery", "mystery": "plain" })),
            "plain"
        );
        assert_eq!(flatten_property(&json!({ "type": "mystery" })), "");
        assert_eq!(flatten_property(&json!(null)), "");
        assert_eq!(flatten_property(&json!(42)), "");
        assert_eq!(flatten_property(&json!({})), "");
        assert_eq!(
            flatten_property(&json!({ "id": "x", "type": "title", "title": null })),
            ""
        );
        assert_eq!(
            flatten_property(&json!({ "id": "x", "type": "title", "title": "not-an-array" })),
            ""
        );
    }

    #[test]
    fn empty_values_use_empty_string_and_dash_helper() {
        let empty = json!({ "id": "x", "type": "rich_text", "rich_text": [] });
        assert_eq!(flatten_property(&empty), "");
        assert_eq!(flatten_property_or_dash(&empty), "—");
        let filled = json!({ "type": "number", "number": 0 });
        assert_eq!(flatten_property_or_dash(&filled), "0");
        assert_eq!(flatten_properties(&serde_json::Map::new()), Vec::<(String, String)>::new());
    }
}
