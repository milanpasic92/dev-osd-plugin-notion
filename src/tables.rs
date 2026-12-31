//! Plugin configuration parsing, row rendering, sort/filter query planning, section building,
//! change markers and refresh scheduling math.

use crate::discovery::{DataSourceMeta, PropertyMeta};
use crate::model::Page;
use devosd::{Context, Highlight, Item, PluginOutput, Section, Summary, Tone, View};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Secret key of the Notion integration token (manifest bootstrap setting + Credential Manager).
pub const TOKEN_SECRET_KEY: &str = "notion_token";
/// Stored plugin settings key holding the custom settings page configuration (JSON value or JSON
/// string). Settings page writes this key via bridge `settings.set`.
pub const CONFIG_KEY: &str = "notion_config";
/// Default per-base row limit.
pub const DEFAULT_LIMIT: u64 = 5;
/// Minimum per-base row limit (clamped).
pub const MIN_LIMIT: u64 = 1;
/// Maximum per-base row limit (clamped).
pub const MAX_LIMIT: u64 = 50;
/// Default per-base refresh interval in seconds.
pub const DEFAULT_REFRESH_SECONDS: u64 = 60;
/// Minimum per-base refresh interval in seconds (clamped).
pub const MIN_REFRESH_SECONDS: u64 = 10;
/// Maximum per-base refresh interval in seconds (clamped).
pub const MAX_REFRESH_SECONDS: u64 = 300;
/// Minimum plugin `nextRefreshSeconds` emitted by the scheduler.
pub const MIN_NEXT_REFRESH_SECONDS: u64 = 10;
/// Maximum plugin `nextRefreshSeconds` (host clamp is also 3600).
pub const MAX_NEXT_REFRESH_SECONDS: u64 = 3600;
/// Maximum number of selected bases rendered/configured at once.
pub const MAX_SELECTED_BASES: usize = 7;
/// Maximum number of sorts sent per base query (Notion query `sorts` array).
pub const MAX_SORTS_PER_BASE: usize = 4;
/// Maximum number of AND filters sent per base query.
pub const MAX_FILTERS_PER_BASE: usize = 16;
/// Maximum rendered row text length in Unicode scalar values (including the ellipsis).
pub const ROW_MAX_CHARS: usize = 120;
/// Target serialized output budget (60 KiB, leaving 4 KiB headroom below the 64 KiB host cap).
pub const OUTPUT_BUDGET_BYTES: usize = 60 * 1024;
/// Hard host output JSON cap (only used by tests/documentation; the plugin targets
/// [`OUTPUT_BUDGET_BYTES`]).
pub const HOST_OUTPUT_LIMIT_BYTES: usize = 65_536;
/// Maximum section title length (also enforced by the SDK/host).
pub const MAX_SECTION_TITLE_CHARS: usize = 64;
/// Number of successful renders a change marker (added/changed/removed) stays visible.
pub const CHANGE_HOLD_CYCLES: u32 = 2;
/// Hard host cap on rendered items per section.
pub const MAX_SECTION_ROWS: usize = 64;
/// Host cap on per-section error message length.
pub const MAX_SECTION_ERROR_CHARS: usize = 240;
/// Prefix of a transient removed-row marker item.
pub const REMOVED_ROW_PREFIX: &str = "\u{2212} ";
/// Maximum length of sanitized stable section IDs / config strings.
const MAX_KEY_LEN: usize = 64;

/// Parsed plugin configuration from the `notion_config` setting.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PluginConfig {
    /// Selected bases in display order (capped at [`MAX_SELECTED_BASES`]).
    pub bases: Vec<BaseConfig>,
    /// Number of selected bases ignored above the cap.
    pub ignored_bases: usize,
}

/// One base's parsed settings (independent of data source metadata).
#[derive(Debug, Clone, PartialEq)]
pub struct BaseConfig {
    /// Data source ID.
    pub id: String,
    /// Cached display title from the settings page (`""` when absent).
    pub title: String,
    /// Configured title property name (`""` = fallback to first title-typed property).
    pub title_property: String,
    /// Ordered enabled non-title property names (ignored when `columns_configured` is false).
    pub columns: Vec<String>,
    /// Whether `columns` was explicitly configured (an empty explicit list = title only).
    pub columns_configured: bool,
    /// Ordered sorts (max [`MAX_SORTS_PER_BASE`]).
    pub sorts: Vec<SortSpec>,
    /// AND-combined filters (max [`MAX_FILTERS_PER_BASE`]).
    pub filters: Vec<FilterSpec>,
    /// Clamped row limit (1..=50).
    pub limit: u64,
    /// Clamped refresh interval in seconds (10..=300).
    pub refresh_seconds: u64,
    /// Raw section title setting (`""` = database/discovered title).
    pub section_title_setting: String,
}

/// One parsed sort (`{ property, direction }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortSpec {
    /// Exact property name.
    pub property: String,
    /// Sort direction.
    pub direction: SortDirection,
}

/// One parsed filter (`{ property, value }`) mapped by the property's schema type at query time.
#[derive(Debug, Clone, PartialEq)]
pub struct FilterSpec {
    /// Exact property name.
    pub property: String,
    /// Filter value (string for text/select/status/date/multi_select/relation/people, bool for
    /// checkbox, number for number/unique_id, or numeric/boolean strings accepted by the mapper).
    pub value: Value,
}

/// Sort direction mapping to Notion (`ascending` / `descending`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDirection {
    /// `ascending`.
    Ascending,
    /// `descending`.
    Descending,
}

impl SortDirection {
    /// Notion wire value.
    pub fn as_notion(self) -> &'static str {
        match self {
            SortDirection::Ascending => "ascending",
            SortDirection::Descending => "descending",
        }
    }
}

/// Query body + repeated `filter_properties` query parameter values.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryPlan {
    /// `POST /v1/data_sources/{id}/query` request body.
    pub body: Value,
    /// Property names to pass as repeated `filter_properties` query parameters.
    pub filter_properties: Vec<String>,
}

/// Kind of an active row change marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerKind {
    /// Page id is not part of the previous snapshot (green).
    Added,
    /// Page id exists in both snapshots but its rendered row text changed (yellow).
    Changed,
    /// Page id was in the previous snapshot but disappeared (red transient row).
    Removed,
}

/// One active per-row change marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowMarker {
    /// Marker kind.
    pub kind: MarkerKind,
    /// Remaining successful fetches that still show this marker (decremented only on a
    /// successful base query for the same baseline; frozen on errors/backoff/non-due cycles).
    pub remaining: u32,
    /// Last rendered text of a removed row (`kind == Removed`; `""` for other kinds).
    pub removed_text: String,
}

/// Active change markers of one base (keyed by Notion page id).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BaseMarkers {
    /// Page id -> active marker.
    pub entries: BTreeMap<String, RowMarker>,
}

impl BaseMarkers {
    /// Whether any marker is active (visible) in this state.
    #[allow(dead_code)]
    pub fn has_active(&self) -> bool {
        self.entries.values().any(|marker| marker.remaining > 0)
    }
}

/// Snapshot of the last successful rendered rows of one base (change-marker baseline).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RowSnapshot {
    /// Display/config fingerprint the baseline was captured with (any config change resets it).
    pub config_fingerprint: u64,
    /// Page id -> rendered row text at the last successful fetch.
    pub rows: BTreeMap<String, String>,
}

/// Cached per-base refresh/query state (in plugin memory for the worker lifetime).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BaseSchedule {
    /// Whether this base has been attempted at least once.
    pub fetched_once: bool,
    /// Virtual elapsed seconds since the last due attempt (accumulated from `nextRefreshSeconds`).
    pub elapsed_seconds: u64,
    /// Last error message (renders a section error until a successful query).
    pub last_error: Option<String>,
    /// Last successful pages (rendered while the base is not due/backing off/erroring).
    pub last_pages: Option<Vec<Page>>,
    /// Fingerprint of query-affecting per-base settings at the last attempt.
    pub config_fingerprint: u64,
    /// Whether `config_fingerprint` is populated.
    pub has_config_fingerprint: bool,
    /// Effective refresh interval at the last fetch (bounds virtual clock advance).
    pub refresh_seconds: u64,
    /// Last successful rendered rows used as the change-marker baseline.
    pub snapshot: Option<RowSnapshot>,
    /// Active added/changed/removed row markers.
    pub markers: BaseMarkers,
}

/// Clamps a numeric setting value (round to nearest integer) into `min..=max`; missing /
/// non-numeric / non-finite values fall back to `default`.
pub fn clamp_number_setting(value: Option<f64>, default: u64, min: u64, max: u64) -> u64 {
    let Some(value) = value.filter(|value| value.is_finite()) else {
        return default;
    };
    let rounded = value.round();
    if rounded < min as f64 {
        min
    } else if rounded > max as f64 {
        max
    } else {
        rounded as u64
    }
}

fn numeric_field(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

/// Parses the plugin configuration from input `settings.notion_config` (object or JSON string).
/// Old v0.1.0 keys (`selected_bases`, `base_*_*`, `_template`, ...) are ignored cleanly; a
/// malformed `notion_config` returns a clear error message so the host/user can fix it in Open
/// settings.
pub fn parse_plugin_config(ctx: &Context) -> Result<PluginConfig, String> {
    let Some(raw) = ctx.get(CONFIG_KEY) else {
        return Ok(PluginConfig::default());
    };
    if raw.is_null() {
        return Ok(PluginConfig::default());
    }
    let value: Value = match raw {
        Value::String(text) => {
            if text.trim().is_empty() {
                return Ok(PluginConfig::default());
            }
            serde_json::from_str(text)
                .map_err(|error| format!("{CONFIG_KEY} is not valid JSON: {error}"))?
        }
        Value::Object(_) => raw.clone(),
        _ => return Err(format!("{CONFIG_KEY} must be a JSON object or JSON string")),
    };
    parse_config_value(&value)
}

fn parse_config_value(value: &Value) -> Result<PluginConfig, String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{CONFIG_KEY} must be a JSON object"))?;
    let Some(raw_bases) = object.get("bases") else {
        // Cleanly ignore legacy v0.1.0 dynamic settings keys (`selected_bases`, `base_*`).
        return Ok(PluginConfig::default());
    };
    if raw_bases.is_null() {
        return Ok(PluginConfig::default());
    }
    let raw_bases = raw_bases
        .as_array()
        .ok_or_else(|| format!("{CONFIG_KEY}.bases must be an array"))?;

    let mut bases = Vec::new();
    let mut seen = BTreeSet::new();
    let mut ignored_bases = 0usize;
    for item in raw_bases {
        let Some(base) = parse_base_value(item) else {
            continue;
        };
        if !seen.insert(base.id.clone()) {
            continue;
        }
        if bases.len() >= MAX_SELECTED_BASES {
            ignored_bases += 1;
            continue;
        }
        bases.push(base);
    }
    Ok(PluginConfig {
        bases,
        ignored_bases,
    })
}

fn parse_base_value(value: &Value) -> Option<BaseConfig> {
    let object = value.as_object()?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?
        .to_string();
    let title = object
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let title_property = object
        .get("title_property")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    let (columns, columns_configured) = match object.get("columns") {
        Some(Value::Array(items)) => {
            let mut columns = Vec::new();
            let mut seen = BTreeSet::new();
            for item in items {
                let Some(name) = item.as_str().map(str::trim).filter(|name| !name.is_empty()) else {
                    continue;
                };
                if seen.insert(name.to_string()) {
                    columns.push(name.to_string());
                }
            }
            (columns, true)
        }
        _ => (Vec::new(), false),
    };

    let mut sorts = Vec::new();
    let mut seen_sorts = BTreeSet::new();
    if let Some(items) = object.get("sorts").and_then(Value::as_array) {
        for item in items {
            let Some(sort) = item.as_object() else {
                continue;
            };
            let Some(property) = sort
                .get("property")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            let direction = match sort
                .get("direction")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "asc" | "ascending" => SortDirection::Ascending,
                "desc" | "descending" => SortDirection::Descending,
                _ => continue,
            };
            if sorts.len() >= MAX_SORTS_PER_BASE || !seen_sorts.insert(property.to_string()) {
                continue;
            }
            sorts.push(SortSpec {
                property: property.to_string(),
                direction,
            });
        }
    }

    let mut filters = Vec::new();
    if let Some(items) = object.get("filters").and_then(Value::as_array) {
        for item in items {
            let Some(filter) = item.as_object() else {
                continue;
            };
            let Some(property) = filter
                .get("property")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            let Some(raw_value) = filter.get("value") else {
                continue;
            };
            let value = match raw_value {
                Value::Null => continue,
                Value::String(text) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    Value::String(trimmed.to_string())
                }
                Value::Bool(flag) => Value::Bool(*flag),
                Value::Number(number) => Value::Number(number.clone()),
                _ => continue,
            };
            if filters.len() >= MAX_FILTERS_PER_BASE {
                break;
            }
            filters.push(FilterSpec {
                property: property.to_string(),
                value,
            });
        }
    }

    let limit = clamp_number_setting(
        numeric_field(object.get("limit")),
        DEFAULT_LIMIT,
        MIN_LIMIT,
        MAX_LIMIT,
    );
    let refresh_seconds = clamp_number_setting(
        numeric_field(object.get("refresh_seconds")),
        DEFAULT_REFRESH_SECONDS,
        MIN_REFRESH_SECONDS,
        MAX_REFRESH_SECONDS,
    );
    let section_title_setting = object
        .get("section_title")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    Some(BaseConfig {
        id,
        title,
        title_property,
        columns,
        columns_configured,
        sorts,
        filters,
        limit,
        refresh_seconds,
        section_title_setting,
    })
}

fn hash_update(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    *hash ^= 0xff;
    *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
}

/// FNV-1a fingerprint of the query-affecting settings of a base (title property, columns,
/// sorts, filters, limit). Changing these forces an immediate refresh of that base; section
/// title and refresh interval changes render from cache / adjust the schedule.
pub fn config_fingerprint(config: &BaseConfig) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    hash_update(&mut hash, config.id.as_bytes());
    hash_update(&mut hash, config.title_property.as_bytes());
    hash_update(&mut hash, &[u8::from(config.columns_configured)]);
    for column in &config.columns {
        hash_update(&mut hash, column.as_bytes());
    }
    for sort in &config.sorts {
        hash_update(&mut hash, sort.property.as_bytes());
        hash_update(&mut hash, sort.direction.as_notion().as_bytes());
    }
    for filter in &config.filters {
        hash_update(&mut hash, filter.property.as_bytes());
        hash_update(&mut hash, filter.value.to_string().as_bytes());
    }
    hash_update(&mut hash, &config.limit.to_le_bytes());
    hash
}

/// Collapses all whitespace runs (newlines, tabs, multiple spaces) into single spaces and trims.
pub fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Truncates to at most `max` Unicode scalar values at a char boundary.
pub fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Truncates to at most `max` Unicode scalar values, ending with `…` when shortened.
pub fn truncate_with_ellipsis(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// Default base title: discovered title, then metadata title, then `Notion <short id>`, all
/// collapsed and truncated to 64 chars.
pub fn base_display_title(id: &str, discovered_title: &str, meta: Option<&DataSourceMeta>) -> String {
    for candidate in [
        discovered_title.trim(),
        meta.map(|meta| meta.title.trim()).unwrap_or(""),
    ] {
        if !candidate.is_empty() {
            let collapsed = collapse_whitespace(candidate);
            if !collapsed.is_empty() {
                return truncate_chars(&collapsed, MAX_SECTION_TITLE_CHARS);
            }
        }
    }
    fallback_title(id)
}

fn fallback_title(id: &str) -> String {
    let short: String = id
        .trim()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .take(12)
        .collect();
    if short.is_empty() {
        "Notion".to_string()
    } else {
        format!("Notion {short}")
    }
}

/// Resolves the section title: explicit setting, else discovered title, else metadata title,
/// else the title cached in config, else `Notion <short id>`; collapsed and truncated to 64
/// chars.
pub fn resolved_section_title(
    config: &BaseConfig,
    discovered_title: &str,
    meta: Option<&DataSourceMeta>,
) -> String {
    let explicit = config.section_title_setting.trim();
    if !explicit.is_empty() {
        let collapsed = collapse_whitespace(explicit);
        if !collapsed.is_empty() {
            return truncate_chars(&collapsed, MAX_SECTION_TITLE_CHARS);
        }
    }
    let discovered = base_display_title(&config.id, discovered_title, meta);
    let has_discovered = !discovered_title.trim().is_empty()
        || meta.is_some_and(|meta| !meta.title.trim().is_empty());
    if has_discovered {
        return discovered;
    }
    let cached = config.title.trim();
    if !cached.is_empty() {
        let collapsed = collapse_whitespace(cached);
        if !collapsed.is_empty() {
            return truncate_chars(&collapsed, MAX_SECTION_TITLE_CHARS);
        }
    }
    discovered
}

/// Stable section id `base-<sanitized id>` (1..=64 chars `[A-Za-z0-9._-]`).
pub fn section_id_for_base(id: &str) -> String {
    let mut out = String::from("base-");
    for ch in id.trim().to_ascii_lowercase().chars() {
        if out.len() >= MAX_KEY_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    if out == "base-" {
        "base".to_string()
    } else {
        out
    }
}

fn add_unique(out: &mut Vec<String>, name: &str) {
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    if !out.iter().any(|existing| existing == name) {
        out.push(name.to_string());
    }
}

fn resolve_title_property_name(meta: &DataSourceMeta, config: &BaseConfig) -> Option<String> {
    let configured = config.title_property.trim();
    if !configured.is_empty() && meta.property(configured).is_some() {
        return Some(configured.to_string());
    }
    meta.first_title_property().map(str::to_string)
}

fn title_value(page: &Page, meta: &DataSourceMeta, config: &BaseConfig) -> String {
    if let Some(name) = resolve_title_property_name(meta, config) {
        if page.properties.contains_key(&name) {
            return page.property(&name);
        }
    }
    page.title()
}

fn resolve_column_property(column: &str, meta: &DataSourceMeta) -> Option<String> {
    let column = column.trim();
    if column.is_empty() {
        return None;
    }
    if meta.property(column).is_some() {
        return Some(column.to_string());
    }
    meta.property_ignore_case(column)
        .map(|property| property.name.clone())
}

/// Resolved enabled non-title column property names in display order. When `columns` was not
/// configured explicitly, all non-title properties are included in property schema order.
fn resolved_columns(meta: &DataSourceMeta, config: &BaseConfig) -> Vec<String> {
    let title_name = resolve_title_property_name(meta, config);
    let mut columns = Vec::new();
    if config.columns_configured {
        for column in &config.columns {
            let Some(name) = resolve_column_property(column, meta) else {
                continue;
            };
            if title_name
                .as_deref()
                .is_some_and(|title| title.eq_ignore_ascii_case(&name))
            {
                continue;
            }
            add_unique(&mut columns, &name);
        }
    } else {
        for property in &meta.properties {
            if property.kind == "title"
                || title_name
                    .as_deref()
                    .is_some_and(|title| title.eq_ignore_ascii_case(&property.name))
            {
                continue;
            }
            add_unique(&mut columns, &property.name);
        }
    }
    columns
}

/// Ordered property names to request with repeated `filter_properties` query parameters
/// (2026-12-01 returns only title without it): title, enabled columns, sort and filter
/// properties.
pub fn requested_properties(config: &BaseConfig, meta: &DataSourceMeta) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(title_name) = resolve_title_property_name(meta, config) {
        add_unique(&mut out, &title_name);
    }
    for column in resolved_columns(meta, config) {
        add_unique(&mut out, &column);
    }
    for sort in &config.sorts {
        if meta.property(&sort.property).is_some() {
            add_unique(&mut out, &sort.property);
        }
    }
    for filter in &config.filters {
        if meta.property(&filter.property).is_some() {
            add_unique(&mut out, &filter.property);
        }
    }
    out
}

fn string_filter_value<'a>(filter: &'a FilterSpec, value: &'a Value) -> Result<&'a str, String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            format!(
                "Filter value for property '{}' must be a non-empty string.",
                filter.property
            )
        })
}

/// Maps one `{ property, value }` filter to the Notion 2026-12-01 filter JSON for the
/// property's schema type.
pub fn map_filter(filter: &FilterSpec, meta: &DataSourceMeta) -> Result<Value, String> {
    let property = filter.property.trim();
    if property.is_empty() {
        return Err("Filter property is empty.".to_string());
    }
    let Some(meta_property) = meta.property(property) else {
        return Err(format!(
            "Filter property '{property}' was not found in the data source schema."
        ));
    };
    let value = &filter.value;
    let mapped = match meta_property.kind.as_str() {
        "title" => json!({ "property": property, "title": { "contains": string_filter_value(filter, value)? } }),
        "rich_text" => json!({ "property": property, "rich_text": { "contains": string_filter_value(filter, value)? } }),
        "select" => json!({ "property": property, "select": { "equals": string_filter_value(filter, value)? } }),
        "status" => json!({ "property": property, "status": { "equals": string_filter_value(filter, value)? } }),
        "date" => json!({ "property": property, "date": { "equals": string_filter_value(filter, value)? } }),
        "multi_select" => json!({ "property": property, "multi_select": { "contains": string_filter_value(filter, value)? } }),
        "people" => json!({ "property": property, "people": { "contains": string_filter_value(filter, value)? } }),
        "relation" => json!({ "property": property, "relation": { "contains": string_filter_value(filter, value)? } }),
        "number" => {
            let number = match value {
                Value::Number(number) => number.as_f64(),
                Value::String(text) => text.trim().parse::<f64>().ok(),
                _ => None,
            }
            .filter(|number| number.is_finite())
            .ok_or_else(|| {
                format!(
                    "Filter value for number property '{property}' must be a number."
                )
            })?;
            json!({ "property": property, "number": { "equals": number } })
        }
        "checkbox" => {
            let checked = match value {
                Value::Bool(flag) => Some(*flag),
                Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
                    "true" | "yes" | "1" => Some(true),
                    "false" | "no" | "0" => Some(false),
                    _ => None,
                },
                Value::Number(number) => match number.as_i64() {
                    Some(1) => Some(true),
                    Some(0) => Some(false),
                    _ => None,
                },
                _ => None,
            }
            .ok_or_else(|| {
                format!(
                    "Filter value for checkbox property '{property}' must be true/false."
                )
            })?;
            json!({ "property": property, "checkbox": { "equals": checked } })
        }
        "unique_id" => {
            let number = match value {
                Value::Number(number) => number.as_f64(),
                Value::String(text) => text.trim().parse::<f64>().ok(),
                _ => None,
            }
            .filter(|number| number.is_finite() && number.fract() == 0.0)
            .ok_or_else(|| {
                format!(
                    "Filter value for unique_id property '{property}' must be an integer."
                )
            })?;
            json!({ "property": property, "unique_id": { "equals": number as i64 } })
        }
        other => {
            let kind = if other.is_empty() { "unknown" } else { other };
            return Err(format!(
                "Filter on property '{property}' (type '{kind}') is not supported; remove it in Plugins -> Notion -> Open settings."
            ));
        }
    };
    Ok(mapped)
}

/// Builds the Notion query body (`page_size`, `sorts` array, `filter` with `and` for multiple
/// filters) and the `filter_properties` list needed for rendering/sorting/filtering.
pub fn build_query_plan(
    config: &BaseConfig,
    meta: &DataSourceMeta,
) -> Result<QueryPlan, String> {
    let mut sorts = Vec::new();
    for sort in &config.sorts {
        if meta.property(&sort.property).is_none() {
            return Err(format!(
                "Sort property '{}' was not found in the data source schema.",
                sort.property
            ));
        }
        sorts.push(json!({
            "property": sort.property,
            "direction": sort.direction.as_notion(),
        }));
    }
    let mut filters = Vec::new();
    for filter in &config.filters {
        filters.push(map_filter(filter, meta)?);
    }
    let filter = match filters.len() {
        0 => None,
        1 => filters.into_iter().next(),
        _ => Some(json!({ "and": filters })),
    };

    let mut body = serde_json::Map::new();
    body.insert("page_size".to_string(), json!(config.limit));
    if !sorts.is_empty() {
        body.insert("sorts".to_string(), Value::Array(sorts));
    }
    if let Some(filter) = filter {
        body.insert("filter".to_string(), filter);
    }
    let filter_properties = requested_properties(config, meta);
    Ok(QueryPlan {
        body: Value::Object(body),
        filter_properties,
    })
}

/// Renders one page row: the title value followed by enabled columns in saved/schema order,
/// separated by two spaces; values are whitespace-collapsed, empty values skipped, and the row
/// is truncated to 120 chars with `…` (fallback `—` when completely empty).
pub fn render_row(page: &Page, meta: &DataSourceMeta, config: &BaseConfig) -> String {
    let mut parts = Vec::new();
    let title = collapse_whitespace(&title_value(page, meta, config));
    if !title.is_empty() {
        parts.push(title);
    }
    for name in resolved_columns(meta, config) {
        if page.properties.contains_key(&name) {
            let value = collapse_whitespace(&page.property(&name));
            if !value.is_empty() {
                parts.push(value);
            }
        }
    }
    let raw = parts.join("  ");
    if raw.is_empty() {
        return "—".to_string();
    }
    truncate_with_ellipsis(&raw, ROW_MAX_CHARS)
}

fn row_summary(count: usize) -> String {
    if count == 1 {
        "1 row".to_string()
    } else {
        format!("{count} rows")
    }
}

/// Rendered rows `(page id, rendered text)` in Notion order, limited to `config.limit`.
pub fn rendered_rows(
    config: &BaseConfig,
    meta: &DataSourceMeta,
    pages: &[Page],
) -> Vec<(String, String)> {
    let limit = config.limit as usize;
    pages
        .iter()
        .take(limit)
        .map(|page| (page.id.clone(), render_row(page, meta, config)))
        .collect()
}

/// Full display/config fingerprint used to reset change-marker baselines whenever any per-base
/// setting changes (title property, columns, template, sort, filter, limit, refresh, section
/// title). Distinct from [`config_fingerprint`] (query-affecting settings only, used for
/// scheduling): changing `_section`/`_refresh` does not force a query, but does reset markers so
/// stale markers never survive a config change.
pub fn marker_config_fingerprint(config: &BaseConfig) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    hash_update(&mut hash, config.id.as_bytes());
    hash_update(&mut hash, config.title.as_bytes());
    hash_update(&mut hash, config.title_property.as_bytes());
    hash_update(&mut hash, &[u8::from(config.columns_configured)]);
    for column in &config.columns {
        hash_update(&mut hash, column.as_bytes());
    }
    for sort in &config.sorts {
        hash_update(&mut hash, sort.property.as_bytes());
        hash_update(&mut hash, sort.direction.as_notion().as_bytes());
    }
    for filter in &config.filters {
        hash_update(&mut hash, filter.property.as_bytes());
        hash_update(&mut hash, filter.value.to_string().as_bytes());
    }
    hash_update(&mut hash, &config.limit.to_le_bytes());
    hash_update(&mut hash, &config.refresh_seconds.to_le_bytes());
    hash_update(&mut hash, config.section_title_setting.as_bytes());
    hash
}

/// Clears cached snapshot/markers when the base's display/config fingerprint changed. Called on
/// every render path so stale markers never survive a config change; the next successful query
/// then establishes a fresh baseline (no markers for that refresh).
pub fn reset_markers_if_config_changed(schedule: &mut BaseSchedule, config: &BaseConfig) {
    let fingerprint = marker_config_fingerprint(config);
    if schedule
        .snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.config_fingerprint != fingerprint)
    {
        schedule.snapshot = None;
        schedule.markers = BaseMarkers::default();
    }
}

/// Applies the change-marker baseline/diff after a successful base query.
///
/// - First successful fetch or config-fingerprint change: establishes the baseline and clears
///   all markers (no markers on a baseline refresh).
/// - Otherwise diffs page ids/rendered row text against the previous snapshot:
///   added ids -> `Added` (green), changed rendered text -> `Changed` (yellow), missing ids ->
///   `Removed` (red transient row with the old rendered text). New/changed/removed markers get
///   `remaining = CHANGE_HOLD_CYCLES`; unrelated active markers decrement by one successful
///   fetch and expire at zero.
pub fn apply_successful_rows(
    schedule: &mut BaseSchedule,
    config: &BaseConfig,
    rows: &[(String, String)],
) {
    let fingerprint = marker_config_fingerprint(config);
    let new_rows: BTreeMap<String, String> = rows.iter().cloned().collect();
    let is_baseline = !schedule
        .snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.config_fingerprint == fingerprint);
    if is_baseline {
        schedule.markers = BaseMarkers::default();
        schedule.snapshot = Some(RowSnapshot {
            config_fingerprint: fingerprint,
            rows: new_rows,
        });
        return;
    }

    let previous_rows = schedule
        .snapshot
        .as_ref()
        .map(|snapshot| snapshot.rows.clone())
        .unwrap_or_default();
    let mut added = BTreeSet::new();
    let mut changed = BTreeSet::new();
    for (id, text) in &new_rows {
        match previous_rows.get(id) {
            None => {
                added.insert(id.clone());
            }
            Some(old) if old != text => {
                changed.insert(id.clone());
            }
            Some(_) => {}
        }
    }
    let mut removed = BTreeMap::new();
    for (id, old_text) in &previous_rows {
        if !new_rows.contains_key(id) {
            removed.insert(id.clone(), old_text.clone());
        }
    }

    let mut next = BTreeMap::new();
    for (id, marker) in &schedule.markers.entries {
        if marker.remaining == 0 {
            continue;
        }
        if added.contains(id) || changed.contains(id) || removed.contains_key(id) {
            // Re-detected below with a fresh hold counter.
            continue;
        }
        let remaining = marker.remaining.saturating_sub(1);
        if remaining > 0 {
            let mut kept = marker.clone();
            kept.remaining = remaining;
            next.insert(id.clone(), kept);
        }
    }
    for id in added {
        next.insert(
            id,
            RowMarker {
                kind: MarkerKind::Added,
                remaining: CHANGE_HOLD_CYCLES,
                removed_text: String::new(),
            },
        );
    }
    for id in changed {
        next.insert(
            id,
            RowMarker {
                kind: MarkerKind::Changed,
                remaining: CHANGE_HOLD_CYCLES,
                removed_text: String::new(),
            },
        );
    }
    for (id, old_text) in removed {
        next.insert(
            id,
            RowMarker {
                kind: MarkerKind::Removed,
                remaining: CHANGE_HOLD_CYCLES,
                removed_text: truncate_chars(&old_text, ROW_MAX_CHARS),
            },
        );
    }
    schedule.markers = BaseMarkers { entries: next };
    schedule.snapshot = Some(RowSnapshot {
        config_fingerprint: fingerprint,
        rows: new_rows,
    });
}

#[derive(Debug, Clone, Copy, Default)]
struct MarkerCounts {
    added: usize,
    changed: usize,
    removed: usize,
}

impl MarkerCounts {
    fn total(self) -> usize {
        self.added + self.changed + self.removed
    }
}

fn marker_summary(row_count: usize, counts: MarkerCounts) -> String {
    let base = row_summary(row_count);
    let text = if counts.total() > 0 {
        format!(
            "{base} · +{} ~{} \u{2212}{}",
            counts.added, counts.changed, counts.removed
        )
    } else {
        base
    };
    truncate_chars(&text, ROW_MAX_CHARS)
}

fn rendered_items_with_markers(
    config: &BaseConfig,
    meta: &DataSourceMeta,
    pages: &[Page],
    markers: &BaseMarkers,
) -> (Vec<Item>, usize, u32, MarkerCounts) {
    let rows = rendered_rows(config, meta, pages);
    let row_count = rows.len();
    let mut counts = MarkerCounts::default();
    let mut items = Vec::with_capacity(rows.len());
    for (id, text) in rows {
        let mut item = Item::new(text).id(id.clone());
        if let Some(marker) = markers.entries.get(&id) {
            if marker.remaining > 0 {
                match marker.kind {
                    MarkerKind::Added => {
                        item = item.changed(true).highlight(Highlight::Ok);
                        counts.added += 1;
                    }
                    MarkerKind::Changed => {
                        item = item.changed(true).highlight(Highlight::Warn);
                        counts.changed += 1;
                    }
                    MarkerKind::Removed => {}
                }
            }
        }
        items.push(item);
    }

    let active_removed: Vec<(&String, &RowMarker)> = markers
        .entries
        .iter()
        .filter(|(_, marker)| marker.kind == MarkerKind::Removed && marker.remaining > 0)
        .collect();
    let max_rows = (config.limit as usize + active_removed.len()).clamp(1, MAX_SECTION_ROWS);
    for (id, marker) in active_removed {
        if items.len() >= max_rows {
            break;
        }
        let text = format!("{REMOVED_ROW_PREFIX}{}", marker.removed_text);
        let text = truncate_with_ellipsis(&collapse_whitespace(&text), ROW_MAX_CHARS);
        items.push(
            Item::new(text)
                .id(id.clone())
                .changed(true)
                .highlight(Highlight::Crit),
        );
        counts.removed += 1;
    }
    (items, row_count, max_rows as u32, counts)
}

/// Builds a successful section for a base (one section per selected base).
#[allow(dead_code)]
pub fn success_section(
    config: &BaseConfig,
    meta: &DataSourceMeta,
    pages: &[Page],
    discovered_title: &str,
) -> Section {
    success_section_with_markers(
        config,
        meta,
        pages,
        discovered_title,
        &BaseMarkers::default(),
    )
}

/// Builds a successful section for a base, applying active change markers, transient removed
/// rows, the `maxRows` increase for removed rows and the change-count summary suffix.
pub fn success_section_with_markers(
    config: &BaseConfig,
    meta: &DataSourceMeta,
    pages: &[Page],
    discovered_title: &str,
    markers: &BaseMarkers,
) -> Section {
    let title = resolved_section_title(config, discovered_title, Some(meta));
    let (items, row_count, max_rows, counts) =
        rendered_items_with_markers(config, meta, pages, markers);
    let summary = marker_summary(row_count, counts);
    Section::new(title)
        .with_id(section_id_for_base(&config.id))
        .with_max_rows(max_rows)
        .with_collapsed(true)
        .with_summary_item(Summary::with_tone(summary, Tone::Neutral))
        .with_items(items)
}

/// Builds a section that keeps cached rows with a critical summary notice (stale/rate-limited).
pub fn cached_notice_section_with_markers(
    config: &BaseConfig,
    meta: &DataSourceMeta,
    pages: &[Page],
    discovered_title: &str,
    markers: &BaseMarkers,
    notice: impl Into<String>,
) -> Section {
    let title = resolved_section_title(config, discovered_title, Some(meta));
    let (items, _row_count, max_rows, _counts) =
        rendered_items_with_markers(config, meta, pages, markers);
    let summary = truncate_chars(&notice.into(), ROW_MAX_CHARS);
    Section::new(title)
        .with_id(section_id_for_base(&config.id))
        .with_max_rows(max_rows)
        .with_collapsed(true)
        .with_summary_item(Summary::with_tone(summary, Tone::Crit))
        .with_items(items)
}

/// Builds a section that keeps the last successful cached rows but shows a critical summary
/// notice for a failed update (used when a due refresh fails while cached rows exist).
#[allow(dead_code)]
pub fn stale_error_section(
    config: &BaseConfig,
    meta: &DataSourceMeta,
    pages: &[Page],
    discovered_title: &str,
    message: &str,
) -> Section {
    stale_error_section_with_markers(
        config,
        meta,
        pages,
        discovered_title,
        message,
        &BaseMarkers::default(),
    )
}

/// Same as [`stale_error_section`], applying active change markers to the cached rows.
pub fn stale_error_section_with_markers(
    config: &BaseConfig,
    meta: &DataSourceMeta,
    pages: &[Page],
    discovered_title: &str,
    message: &str,
    markers: &BaseMarkers,
) -> Section {
    cached_notice_section_with_markers(
        config,
        meta,
        pages,
        discovered_title,
        markers,
        format!("Update failed: {message}"),
    )
}

/// Section shown for a due base deferred by the per-cycle request budget when no cached rows
/// are available yet (not an error: the backlog finishes on the short 10 s refresh cadence).
pub fn pending_section(
    config: &BaseConfig,
    discovered_title: &str,
    meta: Option<&DataSourceMeta>,
) -> Section {
    let title = resolved_section_title(config, discovered_title, meta);
    Section::new(title)
        .with_id(section_id_for_base(&config.id))
        .with_max_rows(config.limit as u32)
        .with_collapsed(true)
        .with_summary_item(Summary::with_tone(
            "Queued — request budget reached; refreshing shortly",
            Tone::Neutral,
        ))
}

/// Builds a per-base error section (other bases still render).
pub fn error_section(
    config: &BaseConfig,
    discovered_title: &str,
    meta: Option<&DataSourceMeta>,
    message: impl Into<String>,
) -> Section {
    let title = resolved_section_title(config, discovered_title, meta);
    let message = truncate_chars(&message.into(), MAX_SECTION_ERROR_CHARS);
    Section::from_error(title, message)
        .with_id(section_id_for_base(&config.id))
        .with_max_rows(config.limit as u32)
        .with_collapsed(true)
}

/// Whether a base is due for a query/metadata attempt: never attempted, query-affecting config
/// changed, or virtual elapsed time reached its refresh interval.
pub fn is_base_due(schedule: Option<&BaseSchedule>, config: &BaseConfig) -> bool {
    let fingerprint = config_fingerprint(config);
    match schedule {
        Some(schedule)
            if schedule.fetched_once
                && schedule.has_config_fingerprint
                && schedule.config_fingerprint == fingerprint =>
        {
            schedule.elapsed_seconds >= config.refresh_seconds
        }
        _ => true,
    }
}

/// Advances a base's virtual elapsed clock by `seconds` (saturating).
pub fn advance_elapsed(schedule: &mut BaseSchedule, seconds: u64) {
    schedule.elapsed_seconds = schedule.elapsed_seconds.saturating_add(seconds);
}

/// Advances the virtual clock by at most the base's refresh interval, bounding distortion when
/// the host triggers immediate refreshes (settings change / Refresh now).
pub fn advance_elapsed_clamped(schedule: &mut BaseSchedule, seconds: u64) {
    let step = seconds.min(schedule.refresh_seconds);
    if step > 0 {
        advance_elapsed(schedule, step);
    }
}

/// Computes the next plugin refresh delay: `max(10, min remaining due time)` clamped to
/// `5..=3600`, or 60 when no bases are selected.
pub fn next_refresh_seconds<'a>(
    configs: impl IntoIterator<Item = &'a BaseConfig>,
    schedules: &HashMap<String, BaseSchedule>,
) -> u64 {
    let mut min_remaining: Option<u64> = None;
    for config in configs {
        let remaining = match schedules.get(&config.id) {
            Some(schedule) if schedule.fetched_once => {
                config.refresh_seconds.saturating_sub(schedule.elapsed_seconds)
            }
            _ => 0,
        };
        min_remaining = Some(match min_remaining {
            Some(current) => current.min(remaining),
            None => remaining,
        });
    }
    let Some(min_remaining) = min_remaining else {
        return DEFAULT_REFRESH_SECONDS;
    };
    min_remaining
        .max(MIN_NEXT_REFRESH_SECONDS)
        .clamp(5, MAX_NEXT_REFRESH_SECONDS)
}

/// Serialized byte length of a plugin output (wire JSON). Used to enforce the host output cap.
pub fn serialized_output_len(output: &PluginOutput) -> usize {
    serde_json::to_string(output)
        .map(|text| text.len())
        .unwrap_or(usize::MAX)
}

fn clear_items(output: &mut PluginOutput) {
    if let Some(sections) = output.sections.as_mut() {
        for section in sections.iter_mut() {
            section.items.clear();
        }
    }
    if let Some(view) = output.view.as_mut() {
        view.items.clear();
    }
}

fn serialized_overhead_len(output: &PluginOutput) -> usize {
    let mut skeleton = output.clone();
    clear_items(&mut skeleton);
    serialized_output_len(&skeleton)
}

fn is_removed_marker_item(item: &Item) -> bool {
    item.changed
        && item.highlight == Highlight::Crit
        && item.text.starts_with(REMOVED_ROW_PREFIX)
}

/// Recomputes a Neutral section summary after budget trimming from the remaining items so the
/// ` · +a ~c −r` change counts stay accurate (removed transient rows are not counted in the
/// `{n} rows` total; added/changed/removed counts reflect remaining marked items).
fn refresh_trimmed_section_summary(section: &mut Section) {
    let row_count = section
        .items
        .iter()
        .filter(|item| !is_removed_marker_item(item))
        .count();
    let mut counts = MarkerCounts::default();
    for item in &section.items {
        if !item.changed {
            continue;
        }
        match item.highlight {
            Highlight::Ok => counts.added += 1,
            Highlight::Warn => counts.changed += 1,
            Highlight::Crit if is_removed_marker_item(item) => counts.removed += 1,
            _ => {}
        }
    }
    let summary = marker_summary(row_count, counts);
    section.summary = Some(Summary::with_tone(summary, Tone::Neutral));
}

fn remove_one_item(output: &mut PluginOutput) -> bool {
    if let Some(sections) = output.sections.as_mut() {
        for section in sections.iter_mut().rev() {
            if section.items.pop().is_some() {
                if section
                    .summary
                    .as_ref()
                    .is_some_and(|summary| summary.tone == Tone::Neutral)
                {
                    refresh_trimmed_section_summary(section);
                }
                return true;
            }
        }
    }
    if let Some(view) = output.view.as_mut() {
        if view.items.pop().is_some() {
            return true;
        }
    }
    false
}

fn budget_fallback_output(next_refresh_seconds: Option<u64>) -> PluginOutput {
    PluginOutput::new(View::from_error(
        "Notion output exceeded the safe size budget; reduce selected databases or row limits.",
    ))
    .with_next_refresh_seconds(next_refresh_seconds.unwrap_or(DEFAULT_REFRESH_SECONDS))
}

/// Deterministically trims an output so its serialized JSON stays within
/// [`OUTPUT_BUDGET_BYTES`] (60 KiB, leaving headroom below the 64 KiB host cap): rows are
/// removed from the last sections first (preserving earlier bases and earlier rows, keeping
/// section structure and marker counts accurate); if even the section headers cannot fit, a
/// short error view is returned.
pub fn fit_output_budget(mut output: PluginOutput) -> PluginOutput {
    let budget = OUTPUT_BUDGET_BYTES;
    debug_assert!(OUTPUT_BUDGET_BYTES <= HOST_OUTPUT_LIMIT_BYTES);
    if serialized_output_len(&output) <= budget {
        return output;
    }
    if serialized_overhead_len(&output) > budget {
        return budget_fallback_output(output.next_refresh_seconds);
    }
    while serialized_output_len(&output) > budget {
        if !remove_one_item(&mut output) {
            return budget_fallback_output(output.next_refresh_seconds);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use devosd::PluginOutput;
    use serde_json::json;

    fn context(settings: Value) -> Context {
        let input = format!("{{\"settings\":{settings}}}");
        Context::from_input_json(&input).expect("valid input json")
    }

    fn prop(name: &str, kind: &str) -> PropertyMeta {
        PropertyMeta {
            name: name.to_string(),
            kind: kind.to_string(),
            options: Vec::new(),
        }
    }

    fn meta_with(mut properties: Vec<PropertyMeta>) -> DataSourceMeta {
        properties.sort_by(|a, b| a.name.cmp(&b.name));
        DataSourceMeta {
            id: "ds-1".to_string(),
            title: "Tasks".to_string(),
            properties,
        }
    }

    fn meta() -> DataSourceMeta {
        let mut props = vec![
            prop("Name", "title"),
            prop("Status", "status"),
            prop("Date", "date"),
            prop("Priority", "select"),
            prop("Notes", "rich_text"),
            prop("Points", "number"),
            prop("Done", "checkbox"),
            prop("Tags", "multi_select"),
            prop("Assignee", "people"),
            prop("Project", "relation"),
            prop("ID", "unique_id"),
            prop("Formula", "formula"),
        ];
        props[1].options = vec!["Todo".into(), "In Progress".into(), "Done".into()];
        props[3].options = vec!["High".into(), "Low".into()];
        meta_with(props)
    }

    fn config(id: &str) -> BaseConfig {
        BaseConfig {
            id: id.to_string(),
            title: String::new(),
            title_property: String::new(),
            columns: vec!["Status".to_string(), "Date".to_string()],
            columns_configured: true,
            sorts: Vec::new(),
            filters: Vec::new(),
            limit: DEFAULT_LIMIT,
            refresh_seconds: DEFAULT_REFRESH_SECONDS,
            section_title_setting: String::new(),
        }
    }

    fn parse_cfg(notion_config: Value) -> Result<PluginConfig, String> {
        parse_plugin_config(&context(json!({ "notion_config": notion_config })))
    }

    fn page_from_value(value: Value) -> Page {
        Page::from_value(&value).expect("valid page")
    }

    fn base_page() -> Page {
        page_from_value(json!({
            "object": "page",
            "id": "page-1",
            "properties": {
                "Name": { "type": "title", "title": [ { "plain_text": "Fix tray" } ] },
                "Status": { "type": "status", "status": { "name": "In Progress" } },
                "Date": { "type": "date", "date": { "start": "2026-12-30", "end": null, "time_zone": null } },
                "Priority": { "type": "select", "select": { "name": "High" } },
                "Notes": { "type": "rich_text", "rich_text": [ { "plain_text": "line one\nline two" } ] }
            }
        }))
    }

    #[test]
    fn parses_config_object_and_json_string_with_defaults_clamps_and_caps() {
        let value = json!({
            "version": 1,
            "bases": [
                {
                    "id": " ds-1 ",
                    "title": "Tasks",
                    "title_property": "Name",
                    "columns": ["Status", "Status", "", "Date"],
                    "sorts": [
                        { "property": "Status", "direction": "asc" },
                        { "property": "Date", "direction": "DESC" },
                        { "property": "Status", "direction": "desc" },
                        { "property": "Priority", "direction": "ascending" },
                        { "property": "Notes", "direction": "descending" },
                        { "property": "Extra", "direction": "descending" }
                    ],
                    "filters": [
                        { "property": "Status", "value": " Done " },
                        { "property": "Done", "value": true },
                        { "property": "Points", "value": 3.5 },
                        { "property": "Empty", "value": "  " },
                        { "property": "NullValue", "value": null }
                    ],
                    "section_title": "  My Tasks  ",
                    "limit": 100,
                    "refresh_seconds": 5
                },
                { "id": "ds-2" },
                { "id": "ds-1" },
                { "id": "" },
                { "not": "a base" }
            ]
        });
        let parsed = parse_cfg(value).unwrap();
        assert_eq!(parsed.bases.len(), 2);
        assert_eq!(parsed.ignored_bases, 0);
        let first = &parsed.bases[0];
        assert_eq!(first.id, "ds-1");
        assert_eq!(first.title, "Tasks");
        assert_eq!(first.title_property, "Name");
        assert!(first.columns_configured);
        assert_eq!(first.columns, vec!["Status", "Date"]);
        assert_eq!(first.sorts.len(), 4, "sorts capped at 4 and deduped by property");
        assert_eq!(
            first.sorts.iter().map(|s| (s.property.as_str(), s.direction)).collect::<Vec<_>>(),
            vec![
                ("Status", SortDirection::Ascending),
                ("Date", SortDirection::Descending),
                ("Priority", SortDirection::Ascending),
                ("Notes", SortDirection::Descending),
            ]
        );
        assert_eq!(first.filters.len(), 3);
        assert_eq!(first.filters[0].value, json!("Done"));
        assert_eq!(first.filters[1].value, json!(true));
        assert_eq!(first.filters[2].value, json!(3.5));
        assert_eq!(first.section_title_setting, "My Tasks");
        assert_eq!(first.limit, MAX_LIMIT);
        assert_eq!(first.refresh_seconds, MIN_REFRESH_SECONDS);
        let second = &parsed.bases[1];
        assert!(!second.columns_configured);
        assert!(second.columns.is_empty());
        assert_eq!(second.limit, DEFAULT_LIMIT);
        assert_eq!(second.refresh_seconds, DEFAULT_REFRESH_SECONDS);

        // JSON string value is accepted too; limit below minimum clamps up, refresh above max
        // clamps down; explicit empty columns means title only.
        let string_config = serde_json::to_string(&json!({
            "bases": [ { "id": "ds-9", "columns": [], "limit": 0, "refresh_seconds": 999 } ]
        }))
        .unwrap();
        let parsed = parse_plugin_config(&context(json!({ "notion_config": string_config }))).unwrap();
        assert_eq!(parsed.bases.len(), 1);
        assert!(parsed.bases[0].columns_configured);
        assert!(parsed.bases[0].columns.is_empty());
        assert_eq!(parsed.bases[0].limit, MIN_LIMIT);
        assert_eq!(parsed.bases[0].refresh_seconds, MAX_REFRESH_SECONDS);

        // More than MAX_SELECTED_BASES are ignored and counted.
        let many: Vec<Value> = (0..MAX_SELECTED_BASES + 2)
            .map(|index| json!({ "id": format!("ds-{index}") }))
            .collect();
        let parsed = parse_cfg(json!({ "bases": many })).unwrap();
        assert_eq!(parsed.bases.len(), MAX_SELECTED_BASES);
        assert_eq!(parsed.ignored_bases, 2);
    }

    #[test]
    fn old_v01_settings_keys_are_ignored_cleanly_and_invalid_config_errors() {
        // Legacy v0.1.0 keys (selected_bases, base_*_*, _template) are ignored, no error/panic.
        let ctx = context(json!({
            "selected_bases": ["ds-1"],
            "base_ds-1_template": "{title}  {Status}",
            "base_ds-1_sort": "Date desc"
        }));
        let parsed = parse_plugin_config(&ctx).unwrap();
        assert!(parsed.bases.is_empty());

        // `_template` inside a base object is ignored too.
        let parsed = parse_cfg(json!({
            "bases": [ { "id": "ds-1", "template": "{title}", "_template": "{title}" } ]
        }))
        .unwrap();
        assert_eq!(parsed.bases.len(), 1);
        assert!(!parsed.bases[0].columns_configured);

        // Invalid shapes/JSON produce clear errors, never panic.
        assert!(parse_cfg(json!("not valid json")).is_err());
        assert!(parse_cfg(json!(42)).is_err());
        assert!(parse_cfg(json!({ "bases": "nope" })).is_err());
        assert!(parse_cfg(json!({ "bases": [] })).unwrap().bases.is_empty());
        assert!(parse_cfg(json!({ "bases": null })).unwrap().bases.is_empty());
        let missing = parse_plugin_config(&context(json!({}))).unwrap();
        assert!(missing.bases.is_empty());
    }

    #[test]
    fn filter_maps_each_property_type_and_rejects_invalid_or_unsupported() {
        let meta = meta();
        let cases: Vec<(Value, Value)> = vec![
            (
                json!({ "property": "Name", "value": " roadmap " }),
                json!({ "property": "Name", "title": { "contains": "roadmap" } }),
            ),
            (
                json!({ "property": "Notes", "value": "line" }),
                json!({ "property": "Notes", "rich_text": { "contains": "line" } }),
            ),
            (
                json!({ "property": "Priority", "value": "High" }),
                json!({ "property": "Priority", "select": { "equals": "High" } }),
            ),
            (
                json!({ "property": "Status", "value": "Done" }),
                json!({ "property": "Status", "status": { "equals": "Done" } }),
            ),
            (
                json!({ "property": "Tags", "value": "urgent" }),
                json!({ "property": "Tags", "multi_select": { "contains": "urgent" } }),
            ),
            (
                json!({ "property": "Date", "value": "2026-12-30" }),
                json!({ "property": "Date", "date": { "equals": "2026-12-30" } }),
            ),
            (
                json!({ "property": "Points", "value": 3.5 }),
                json!({ "property": "Points", "number": { "equals": 3.5 } }),
            ),
            (
                json!({ "property": "Points", "value": "2" }),
                json!({ "property": "Points", "number": { "equals": 2.0 } }),
            ),
            (
                json!({ "property": "Done", "value": true }),
                json!({ "property": "Done", "checkbox": { "equals": true } }),
            ),
            (
                json!({ "property": "Done", "value": "false" }),
                json!({ "property": "Done", "checkbox": { "equals": false } }),
            ),
            (
                json!({ "property": "Assignee", "value": "user-1" }),
                json!({ "property": "Assignee", "people": { "contains": "user-1" } }),
            ),
            (
                json!({ "property": "Project", "value": "page-9" }),
                json!({ "property": "Project", "relation": { "contains": "page-9" } }),
            ),
            (
                json!({ "property": "ID", "value": 7 }),
                json!({ "property": "ID", "unique_id": { "equals": 7 } }),
            ),
        ];
        for (input, expected) in cases {
            let filter = FilterSpec {
                property: input["property"].as_str().unwrap().to_string(),
                value: input["value"].clone(),
            };
            assert_eq!(map_filter(&filter, &meta).unwrap(), expected, "{input}");
        }

        let bad = [
            json!({ "property": "Formula", "value": "x" }),
            json!({ "property": "Missing", "value": "x" }),
            json!({ "property": "Name", "value": "   " }),
            json!({ "property": "Points", "value": "abc" }),
            json!({ "property": "Done", "value": "maybe" }),
            json!({ "property": "ID", "value": 1.5 }),
        ];
        for input in bad {
            let filter = FilterSpec {
                property: input["property"].as_str().unwrap().to_string(),
                value: input["value"].clone(),
            };
            assert!(map_filter(&filter, &meta).is_err(), "{input} should be rejected");
        }
    }

    #[test]
    fn query_plan_builds_multiple_sorts_and_filters_with_and_and_filter_properties() {
        let meta = meta();
        let mut cfg = config("ds-1");
        cfg.columns = vec!["Notes".to_string()];
        cfg.sorts = vec![
            SortSpec {
                property: "Status".to_string(),
                direction: SortDirection::Ascending,
            },
            SortSpec {
                property: "Date".to_string(),
                direction: SortDirection::Descending,
            },
        ];
        cfg.filters = vec![
            FilterSpec {
                property: "Status".to_string(),
                value: json!("Done"),
            },
            FilterSpec {
                property: "Done".to_string(),
                value: json!(true),
            },
        ];
        let plan = build_query_plan(&cfg, &meta).unwrap();
        assert_eq!(
            plan.body,
            json!({
                "page_size": 5,
                "sorts": [
                    { "property": "Status", "direction": "ascending" },
                    { "property": "Date", "direction": "descending" }
                ],
                "filter": {
                    "and": [
                        { "property": "Status", "status": { "equals": "Done" } },
                        { "property": "Done", "checkbox": { "equals": true } }
                    ]
                }
            })
        );
        assert_eq!(
            plan.filter_properties,
            vec!["Name", "Notes", "Status", "Date", "Done"]
        );

        // Single filter is sent as a plain property filter; no sorts/filters omits both fields.
        let mut single = cfg.clone();
        single.sorts.clear();
        single.filters.truncate(1);
        let plan = build_query_plan(&single, &meta).unwrap();
        assert_eq!(
            plan.body,
            json!({
                "page_size": 5,
                "filter": { "property": "Status", "status": { "equals": "Done" } }
            })
        );

        let mut unknown_sort = cfg.clone();
        unknown_sort.sorts.push(SortSpec {
            property: "Nope".to_string(),
            direction: SortDirection::Ascending,
        });
        let error = build_query_plan(&unknown_sort, &meta).unwrap_err();
        assert!(error.contains("Sort property 'Nope'"));

        let mut unsupported = config("ds-1");
        unsupported.filters.push(FilterSpec {
            property: "Formula".to_string(),
            value: json!("x"),
        });
        let error = build_query_plan(&unsupported, &meta).unwrap_err();
        assert!(error.contains("not supported"));

        let default_plan = build_query_plan(&config("ds-1"), &meta).unwrap();
        assert_eq!(
            default_plan.body,
            json!({ "page_size": DEFAULT_LIMIT })
        );
        assert_eq!(
            default_plan.filter_properties,
            vec!["Name", "Status", "Date"]
        );
    }

    #[test]
    fn renders_title_plus_enabled_columns_order_truncation_and_fallbacks() {
        let meta = meta();
        let page = base_page();

        // Explicit columns: title first, saved order (Status, Date), separated by two spaces.
        let cfg = config("ds-1");
        assert_eq!(
            render_row(&page, &meta, &cfg),
            "Fix tray  In Progress  2026-12-30"
        );

        // Title property is skipped from columns, unknown/missing columns ignored; values
        // collapse internal whitespace including newlines.
        let mut custom = config("ds-1");
        custom.columns = vec![
            "Notes".to_string(),
            "Name".to_string(),
            "Priority".to_string(),
            "Missing".to_string(),
        ];
        assert_eq!(
            render_row(&page, &meta, &custom),
            "Fix tray  line one line two  High"
        );

        // Explicit empty columns = title only.
        let mut title_only = config("ds-1");
        title_only.columns.clear();
        assert_eq!(render_row(&page, &meta, &title_only), "Fix tray");

        // Missing columns configuration defaults to all non-title properties in schema order.
        let mut all = config("ds-1");
        all.columns_configured = false;
        all.columns.clear();
        assert_eq!(
            render_row(&page, &meta, &all),
            "Fix tray  2026-12-30  line one line two  High  In Progress"
        );

        // Truncation to 120 scalar values with ellipsis; empty page falls back to em dash.
        let long_title = "x".repeat(200);
        let long_page = page_from_value(json!({
            "object": "page",
            "id": "p-long",
            "properties": {
                "Name": { "type": "title", "title": [ { "plain_text": long_title } ] }
            }
        }));
        let row = render_row(&long_page, &meta, &title_only);
        assert_eq!(row.chars().count(), ROW_MAX_CHARS);
        assert!(row.ends_with('…'));

        let empty_page = page_from_value(json!({
            "object": "page",
            "id": "p-empty",
            "properties": {}
        }));
        assert_eq!(render_row(&empty_page, &meta, &title_only), "—");
    }

    #[test]
    fn sections_are_collapsed_by_default_and_serialize_collapsed_true() {
        let meta = meta();
        let cfg = config("ds-1");
        let pages = vec![base_page()];
        let success = success_section(&cfg, &meta, &pages, "Tasks");
        let pending = pending_section(&cfg, "Tasks", Some(&meta));
        let error = error_section(&cfg, "Tasks", Some(&meta), "boom");
        assert!(success.collapsed);
        assert!(pending.collapsed);
        assert!(error.collapsed);

        let output = PluginOutput::from_sections([success, pending, error]);
        let value: Value = serde_json::from_str(&output.to_json(12)).unwrap();
        let sections = value["sections"].as_array().unwrap();
        for section in sections {
            assert_eq!(section["collapsed"], true);
        }
        assert_eq!(sections[2]["error"], "boom");
    }

    #[test]
    fn scheduling_due_refresh_and_next_interval_math() {
        let mut cfg = config("ds-1");
        cfg.refresh_seconds = 60;
        assert!(is_base_due(None, &cfg));
        let mut schedule = BaseSchedule::default();
        assert!(is_base_due(Some(&schedule), &cfg));
        schedule.fetched_once = true;
        schedule.has_config_fingerprint = true;
        schedule.config_fingerprint = config_fingerprint(&cfg);
        schedule.elapsed_seconds = 0;
        assert!(!is_base_due(Some(&schedule), &cfg));
        schedule.elapsed_seconds = 59;
        assert!(!is_base_due(Some(&schedule), &cfg));
        schedule.elapsed_seconds = 60;
        assert!(is_base_due(Some(&schedule), &cfg));

        schedule.elapsed_seconds = 0;
        let mut changed = cfg.clone();
        changed.columns = vec!["Notes".to_string()];
        assert!(is_base_due(Some(&schedule), &changed));
        let mut title_changed = cfg.clone();
        title_changed.section_title_setting = "Custom".to_string();
        title_changed.refresh_seconds = 300;
        assert!(!is_base_due(Some(&schedule), &title_changed));

        advance_elapsed(&mut schedule, 5);
        assert_eq!(schedule.elapsed_seconds, 5);
        schedule.elapsed_seconds = u64::MAX - 1;
        advance_elapsed(&mut schedule, 10);
        assert_eq!(schedule.elapsed_seconds, u64::MAX);

        let mut schedules = HashMap::new();
        let mut s1 = BaseSchedule {
            fetched_once: true,
            elapsed_seconds: 0,
            ..BaseSchedule::default()
        };
        schedules.insert("ds-1".to_string(), s1.clone());
        assert_eq!(
            next_refresh_seconds(std::iter::once(&cfg), &schedules),
            60
        );
        s1.elapsed_seconds = 30;
        schedules.insert("ds-1".to_string(), s1.clone());
        assert_eq!(
            next_refresh_seconds(std::iter::once(&cfg), &schedules),
            30
        );
        s1.elapsed_seconds = 55;
        schedules.insert("ds-1".to_string(), s1.clone());
        assert_eq!(
            next_refresh_seconds(std::iter::once(&cfg), &schedules),
            10,
            "remaining 5 clamps up to minimum 10"
        );
        s1.elapsed_seconds = 100;
        schedules.insert("ds-1".to_string(), s1.clone());
        assert_eq!(
            next_refresh_seconds(std::iter::once(&cfg), &schedules),
            10
        );
        s1.fetched_once = false;
        schedules.insert("ds-1".to_string(), s1);
        assert_eq!(
            next_refresh_seconds(std::iter::once(&cfg), &schedules),
            10
        );

        // Two bases with different refresh intervals: earliest remaining wins.
        let mut slow = config("ds-2");
        slow.refresh_seconds = 300;
        let mut s_ds1 = BaseSchedule {
            fetched_once: true,
            elapsed_seconds: 0,
            ..BaseSchedule::default()
        };
        let s_ds2 = BaseSchedule {
            fetched_once: true,
            elapsed_seconds: 0,
            ..BaseSchedule::default()
        };
        let mut schedules = HashMap::new();
        schedules.insert("ds-1".to_string(), s_ds1.clone());
        schedules.insert("ds-2".to_string(), s_ds2.clone());
        assert_eq!(
            next_refresh_seconds([&cfg, &slow], &schedules),
            60
        );
        s_ds1.elapsed_seconds = 30;
        schedules.insert("ds-1".to_string(), s_ds1);
        assert_eq!(next_refresh_seconds([&cfg, &slow], &schedules), 30);
        let mut s_ds2 = s_ds2;
        s_ds2.elapsed_seconds = 295;
        schedules.insert("ds-2".to_string(), s_ds2);
        s_ds1 = schedules.get("ds-1").unwrap().clone();
        s_ds1.elapsed_seconds = 0;
        schedules.insert("ds-1".to_string(), s_ds1);
        assert_eq!(next_refresh_seconds([&cfg, &slow], &schedules), 10);

        let empty: Vec<&BaseConfig> = Vec::new();
        assert_eq!(next_refresh_seconds(empty, &schedules), 60);
    }

    #[test]
    fn virtual_clock_advance_is_clamped_to_base_refresh_interval() {
        let mut schedule = BaseSchedule {
            refresh_seconds: 60,
            ..BaseSchedule::default()
        };
        advance_elapsed_clamped(&mut schedule, 300);
        assert_eq!(schedule.elapsed_seconds, 60);
        advance_elapsed_clamped(&mut schedule, 10);
        assert_eq!(schedule.elapsed_seconds, 70);

        let mut long = BaseSchedule {
            refresh_seconds: 300,
            ..BaseSchedule::default()
        };
        advance_elapsed_clamped(&mut long, 60);
        assert_eq!(long.elapsed_seconds, 60);
        advance_elapsed_clamped(&mut long, 60);
        assert_eq!(long.elapsed_seconds, 120);

        let mut unset = BaseSchedule::default();
        advance_elapsed_clamped(&mut unset, 60);
        assert_eq!(unset.elapsed_seconds, 0);
    }

    #[test]
    fn stale_error_section_keeps_cached_rows_and_uses_crit_summary() {
        let meta = meta();
        let mut cfg = config("ds-1");
        cfg.limit = 2;
        cfg.section_title_setting = "My Tasks".to_string();
        let pages = vec![base_page()];
        let section = stale_error_section(
            &cfg,
            &meta,
            &pages,
            "Tasks",
            "Could not query Notion data source: HTTP 404 object_not_found",
        );
        assert!(section.error.is_none());
        assert_eq!(section.id.as_deref(), Some("base-ds-1"));
        assert_eq!(section.title, "My Tasks");
        assert_eq!(section.max_rows, Some(2));
        assert_eq!(section.items.len(), 1);
        assert_eq!(section.items[0].id.as_deref(), Some("page-1"));
        assert_eq!(section.items[0].text, "Fix tray  In Progress  2026-12-30");
        let summary = section.summary.as_ref().unwrap();
        assert_eq!(summary.tone, Tone::Crit);
        assert!(summary.text.starts_with("Update failed:"));
        assert!(summary.text.contains("HTTP 404"));
        assert!(summary.text.chars().count() <= ROW_MAX_CHARS);

        let output = PluginOutput::from_sections([section]);
        let value: Value = serde_json::from_str(&output.to_json(12)).unwrap();
        assert!(value.get("view").is_none());
        assert_eq!(value["sections"][0]["summary"]["tone"], "crit");
        assert_eq!(value["sections"][0]["items"].as_array().unwrap().len(), 1);
        assert!(value["sections"][0].get("error").is_none());
    }

    fn named_page(id: &str, title: &str) -> Page {
        page_from_value(json!({
            "object": "page",
            "id": id,
            "properties": {
                "Name": { "type": "title", "title": [ { "plain_text": title } ] }
            }
        }))
    }

    #[test]
    fn change_markers_baseline_add_change_remove_hold_and_expiry() {
        let meta = meta();
        let cfg = config("ds-1");
        let mut schedule = BaseSchedule::default();
        let pages1 = vec![named_page("p1", "Alpha"), named_page("p2", "Beta")];
        let rows1 = rendered_rows(&cfg, &meta, &pages1);
        apply_successful_rows(&mut schedule, &cfg, &rows1);
        assert!(schedule.snapshot.is_some());
        assert!(schedule.markers.entries.is_empty());
        assert!(!schedule.markers.has_active());
        let baseline = success_section_with_markers(
            &cfg,
            &meta,
            &pages1,
            "Tasks",
            &schedule.markers,
        );
        assert_eq!(baseline.items.len(), 2);
        assert!(baseline.items.iter().all(|item| !item.changed));
        assert!(baseline
            .items
            .iter()
            .all(|item| item.highlight == devosd::Highlight::None));
        assert_eq!(
            baseline.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("2 rows")
        );

        // p1 changed, p2 removed, p3 added.
        let pages2 = vec![named_page("p1", "Alpha2"), named_page("p3", "Gamma")];
        let rows2 = rendered_rows(&cfg, &meta, &pages2);
        apply_successful_rows(&mut schedule, &cfg, &rows2);
        assert_eq!(
            schedule.markers.entries.get("p1").map(|marker| (marker.kind, marker.remaining)),
            Some((MarkerKind::Changed, CHANGE_HOLD_CYCLES))
        );
        assert_eq!(
            schedule.markers.entries.get("p3").map(|marker| (marker.kind, marker.remaining)),
            Some((MarkerKind::Added, CHANGE_HOLD_CYCLES))
        );
        assert_eq!(
            schedule.markers.entries.get("p2").map(|marker| (marker.kind, marker.remaining)),
            Some((MarkerKind::Removed, CHANGE_HOLD_CYCLES))
        );
        assert_eq!(schedule.markers.entries["p2"].removed_text, "Beta");

        let section = success_section_with_markers(&cfg, &meta, &pages2, "Tasks", &schedule.markers);
        assert_eq!(section.max_rows, Some(6), "limit 5 + 1 active removed row");
        assert_eq!(section.items.len(), 3);
        assert_eq!(section.items[0].id.as_deref(), Some("p1"));
        assert_eq!(section.items[0].text, "Alpha2");
        assert!(section.items[0].changed);
        assert_eq!(section.items[0].highlight, devosd::Highlight::Warn);
        assert_eq!(section.items[1].id.as_deref(), Some("p3"));
        assert!(section.items[1].changed);
        assert_eq!(section.items[1].highlight, devosd::Highlight::Ok);
        assert_eq!(section.items[2].id.as_deref(), Some("p2"));
        assert_eq!(section.items[2].text, "\u{2212} Beta");
        assert!(section.items[2].changed);
        assert_eq!(section.items[2].highlight, devosd::Highlight::Crit);
        let summary = section.summary.as_ref().unwrap();
        assert_eq!(summary.text, "2 rows · +1 ~1 \u{2212}1");
        assert_eq!(summary.tone, Tone::Neutral);

        // Second successful render without changes: markers still visible (hold 2 -> 1).
        apply_successful_rows(&mut schedule, &cfg, &rows2);
        assert!(schedule
            .markers
            .entries
            .values()
            .all(|marker| marker.remaining == 1));
        let held = success_section_with_markers(&cfg, &meta, &pages2, "Tasks", &schedule.markers);
        assert!(held.items.iter().any(|item| item.id.as_deref() == Some("p2")));
        assert_eq!(held.summary.as_ref().unwrap().text, "2 rows · +1 ~1 \u{2212}1");

        // Third successful render: markers expire.
        apply_successful_rows(&mut schedule, &cfg, &rows2);
        assert!(schedule.markers.entries.is_empty());
        let expired = success_section_with_markers(&cfg, &meta, &pages2, "Tasks", &schedule.markers);
        assert_eq!(expired.max_rows, Some(5));
        assert_eq!(expired.items.len(), 2);
        assert!(expired.items.iter().all(|item| !item.changed));
        assert_eq!(
            expired.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("2 rows")
        );

        // A previously removed page reappearing is marked as added normally.
        let pages3 = vec![
            named_page("p1", "Alpha2"),
            named_page("p2", "Beta"),
            named_page("p3", "Gamma"),
        ];
        let rows3 = rendered_rows(&cfg, &meta, &pages3);
        apply_successful_rows(&mut schedule, &cfg, &rows3);
        assert_eq!(
            schedule.markers.entries.get("p2").map(|marker| (marker.kind, marker.remaining)),
            Some((MarkerKind::Added, CHANGE_HOLD_CYCLES))
        );
        let reappeared =
            success_section_with_markers(&cfg, &meta, &pages3, "Tasks", &schedule.markers);
        assert_eq!(reappeared.items.len(), 3);
        assert_eq!(reappeared.items[1].id.as_deref(), Some("p2"));
        assert!(reappeared.items[1].changed);
        assert_eq!(reappeared.items[1].highlight, devosd::Highlight::Ok);
        assert_eq!(
            reappeared.summary.as_ref().unwrap().text,
            "3 rows · +1 ~0 \u{2212}0"
        );
    }

    #[test]
    fn marker_baseline_resets_on_config_fingerprint_change() {
        let meta = meta();
        let cfg = config("ds-1");
        let mut schedule = BaseSchedule::default();
        let pages1 = vec![named_page("p1", "Alpha"), named_page("p2", "Beta")];
        let rows1 = rendered_rows(&cfg, &meta, &pages1);
        apply_successful_rows(&mut schedule, &cfg, &rows1);

        let pages2 = vec![named_page("p1", "Alpha2"), named_page("p2", "Beta")];
        let rows2 = rendered_rows(&cfg, &meta, &pages2);
        apply_successful_rows(&mut schedule, &cfg, &rows2);
        assert!(schedule.markers.has_active());

        // Section title and refresh changes do not affect query scheduling but do change the
        // marker baseline fingerprint.
        let fingerprint = marker_config_fingerprint(&cfg);
        let mut section_changed = cfg.clone();
        section_changed.section_title_setting = "Renamed".to_string();
        assert_eq!(config_fingerprint(&section_changed), config_fingerprint(&cfg));
        assert_ne!(marker_config_fingerprint(&section_changed), fingerprint);
        let mut refresh_changed = cfg.clone();
        refresh_changed.refresh_seconds = 300;
        assert_ne!(marker_config_fingerprint(&refresh_changed), fingerprint);

        // reset on cached render clears snapshot/markers without a fetch.
        let mut reset_schedule = schedule.clone();
        reset_markers_if_config_changed(&mut reset_schedule, &section_changed);
        assert!(reset_schedule.snapshot.is_none());
        assert!(reset_schedule.markers.entries.is_empty());

        // Next successful fetch with the changed config establishes a fresh baseline with no
        // markers, even though rendered text differs from the old baseline.
        let pages3 = vec![named_page("p1", "Alpha2!"), named_page("p2", "Beta!")];
        let rows3 = rendered_rows(&section_changed, &meta, &pages3);
        apply_successful_rows(&mut schedule, &section_changed, &rows3);
        assert!(schedule.markers.entries.is_empty());
        assert_eq!(
            schedule
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.config_fingerprint),
            Some(marker_config_fingerprint(&section_changed))
        );
        let section = success_section_with_markers(
            &section_changed,
            &meta,
            &pages3,
            "Tasks",
            &schedule.markers,
        );
        assert!(section.items.iter().all(|item| !item.changed));
        assert_eq!(
            section.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("2 rows")
        );

        // Columns/sorts/filters/limit (query-affecting) changes reset too.
        let mut columns_changed = cfg.clone();
        columns_changed.columns = vec!["Notes".to_string()];
        assert_ne!(marker_config_fingerprint(&columns_changed), fingerprint);
        let mut sorts_changed = cfg.clone();
        sorts_changed.sorts.push(SortSpec {
            property: "Date".to_string(),
            direction: SortDirection::Descending,
        });
        assert_ne!(marker_config_fingerprint(&sorts_changed), fingerprint);
        let mut filters_changed = cfg.clone();
        filters_changed.filters.push(FilterSpec {
            property: "Status".to_string(),
            value: json!("Done"),
        });
        assert_ne!(marker_config_fingerprint(&filters_changed), fingerprint);
    }

    #[test]
    fn removed_marker_rows_are_prefixed_truncated_and_respect_max_rows_clamp() {
        let meta = meta();
        let mut cfg = config("ds-1");
        cfg.limit = 50;
        let pages: Vec<Page> = (0..50)
            .map(|index| named_page(&format!("row-{index:02}"), &format!("Row {index:02}")))
            .collect();
        let mut markers = BaseMarkers::default();
        // 20 removed rows with long old text: 50 real rows + 14 fit in the 64 hard cap.
        for index in 0..20 {
            markers.entries.insert(
                format!("gone-{index:02}"),
                RowMarker {
                    kind: MarkerKind::Removed,
                    remaining: 2,
                    removed_text: "x".repeat(ROW_MAX_CHARS),
                },
            );
        }
        let section =
            success_section_with_markers(&cfg, &meta, &pages, "Tasks", &markers);
        assert_eq!(section.max_rows, Some(64));
        assert_eq!(section.items.len(), 64);
        let removed: Vec<_> = section
            .items
            .iter()
            .filter(|item| item.id.as_deref().is_some_and(|id| id.starts_with("gone-")))
            .collect();
        assert_eq!(removed.len(), 14, "items capped at 64 after 50 real rows");
        for item in &removed {
            assert!(item.text.starts_with("\u{2212} "));
            assert_eq!(item.text.chars().count(), ROW_MAX_CHARS);
            assert!(item.text.ends_with('…'));
            assert!(item.changed);
            assert_eq!(item.highlight, devosd::Highlight::Crit);
        }
        let summary = section.summary.as_ref().unwrap().text.clone();
        assert!(summary.starts_with("50 rows · +0 ~0 \u{2212}"));
        assert!(summary.chars().count() <= ROW_MAX_CHARS);
    }

    #[test]
    fn budget_trim_preserves_marker_counts_and_removed_row_accounting() {
        let meta = meta();
        let cfg = config("ds-1");
        let pages = vec![
            named_page("p1", "Alpha"),
            named_page("p2", "Beta"),
            named_page("p3", "Gamma"),
        ];
        let mut markers = BaseMarkers::default();
        markers.entries.insert(
            "p1".to_string(),
            RowMarker {
                kind: MarkerKind::Changed,
                remaining: 2,
                removed_text: String::new(),
            },
        );
        markers.entries.insert(
            "p2".to_string(),
            RowMarker {
                kind: MarkerKind::Added,
                remaining: 2,
                removed_text: String::new(),
            },
        );
        markers.entries.insert(
            "p4".to_string(),
            RowMarker {
                kind: MarkerKind::Removed,
                remaining: 2,
                removed_text: "Old".to_string(),
            },
        );
        let section = success_section_with_markers(&cfg, &meta, &pages, "Tasks", &markers);
        assert_eq!(
            section.summary.as_ref().unwrap().text,
            "3 rows · +1 ~1 \u{2212}1"
        );
        let mut output = PluginOutput::from_sections([section]);

        // Pop the transient removed row: real row count stays 3, removed count 1 -> 0.
        assert!(remove_one_item(&mut output));
        let section = &output.sections.as_ref().unwrap()[0];
        assert_eq!(section.items.len(), 3);
        assert_eq!(
            section.summary.as_ref().unwrap().text,
            "3 rows · +1 ~1 \u{2212}0",
            "removed row is not counted as a regular row and marker suffix is preserved"
        );

        // Pop plain real row p3: rows 3 -> 2, markers unchanged.
        assert!(remove_one_item(&mut output));
        let section = &output.sections.as_ref().unwrap()[0];
        assert_eq!(section.items.len(), 2);
        assert_eq!(
            section.summary.as_ref().unwrap().text,
            "2 rows · +1 ~1 \u{2212}0"
        );

        // Pop added row p2: rows 2 -> 1 and added count 1 -> 0.
        assert!(remove_one_item(&mut output));
        let section = &output.sections.as_ref().unwrap()[0];
        assert_eq!(section.items.len(), 1);
        assert_eq!(
            section.summary.as_ref().unwrap().text,
            "1 row · +0 ~1 \u{2212}0"
        );

        // Pop changed row p1: no markers remain -> plain row summary.
        assert!(remove_one_item(&mut output));
        let section = &output.sections.as_ref().unwrap()[0];
        assert_eq!(section.items.len(), 0);
        assert_eq!(section.summary.as_ref().unwrap().text, "0 rows");
    }

    #[test]
    fn cached_notice_section_keeps_markers_and_crit_summary() {
        let meta = meta();
        let cfg = config("ds-1");
        let pages = vec![named_page("p1", "Alpha")];
        let mut markers = BaseMarkers::default();
        markers.entries.insert(
            "p1".to_string(),
            RowMarker {
                kind: MarkerKind::Added,
                remaining: 2,
                removed_text: String::new(),
            },
        );
        let section = cached_notice_section_with_markers(
            &cfg,
            &meta,
            &pages,
            "Tasks",
            &markers,
            "Rate limited — cached rows (retry in 20s)",
        );
        assert!(section.error.is_none());
        assert_eq!(section.items.len(), 1);
        assert!(section.items[0].changed);
        assert_eq!(section.items[0].highlight, devosd::Highlight::Ok);
        let summary = section.summary.as_ref().unwrap();
        assert_eq!(summary.tone, Tone::Crit);
        assert_eq!(summary.text, "Rate limited — cached rows (retry in 20s)");
        assert!(summary.text.chars().count() <= ROW_MAX_CHARS);
    }

    #[test]
    fn sections_keep_stable_ids_rows_limit_and_error_state() {
        let meta = meta();
        let mut cfg = config("ds-1");
        cfg.limit = 2;
        cfg.section_title_setting = "My Tasks".to_string();
        let pages = vec![
            base_page(),
            page_from_value(json!({
                "object": "page",
                "id": "page-2",
                "properties": {
                    "Name": { "type": "title", "title": [ { "plain_text": "Second row" } ] }
                }
            })),
            page_from_value(json!({
                "object": "page",
                "id": "page-3",
                "properties": {
                    "Name": { "type": "title", "title": [ { "plain_text": "Third row" } ] }
                }
            })),
        ];
        let success = success_section(&cfg, &meta, &pages, "Tasks");
        assert_eq!(success.id.as_deref(), Some("base-ds-1"));
        assert_eq!(success.title, "My Tasks");
        assert_eq!(success.max_rows, Some(2));
        assert_eq!(success.items.len(), 2);
        assert_eq!(success.items[0].id.as_deref(), Some("page-1"));
        assert_eq!(success.items[0].text, "Fix tray  In Progress  2026-12-30");
        assert_eq!(success.items[1].id.as_deref(), Some("page-2"));
        assert_eq!(
            success.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("2 rows")
        );
        assert!(success.error.is_none());

        let error = error_section(&cfg, "Tasks", Some(&meta), "Could not query Notion data source: boom");
        assert_eq!(error.id.as_deref(), Some("base-ds-1"));
        assert_eq!(error.title, "My Tasks");
        assert_eq!(error.max_rows, Some(2));
        assert_eq!(
            error.error.as_deref(),
            Some("Could not query Notion data source: boom")
        );
        assert!(error.items.is_empty());

        let output = PluginOutput::from_sections([success, error]);
        let value: Value = serde_json::from_str(&output.to_json(12)).unwrap();
        assert!(value.get("view").is_none());
        let sections = value["sections"].as_array().unwrap();
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0]["id"], "base-ds-1");
        assert_eq!(sections[1]["error"], "Could not query Notion data source: boom");
        assert!(sections[1].get("items").is_none());

        cfg.section_title_setting.clear();
        let titled = success_section(&cfg, &meta, &pages, "Discovered Tasks");
        assert_eq!(titled.title, "Discovered Tasks");
        let long_title = "T".repeat(100);
        let truncated = success_section(&cfg, &meta, &pages, &long_title);
        assert_eq!(truncated.title.chars().count(), 64);
    }
}
