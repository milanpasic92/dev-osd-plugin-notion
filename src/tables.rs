//! Per-base (data source) table settings, dynamic settings schema generation, row rendering,
//! sort/filter DSL parsing and query planning, section building and refresh scheduling math.

use crate::discovery::{DataSourceMeta, DiscoveredBase, PropertyMeta};
use crate::model::Page;
use devosd::{
    Context, Highlight, Item, PluginOutput, Section, SelectOption, SettingField, SettingType,
    Summary, Tone, View, MAX_SETTINGS_FIELDS,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Secret key of the Notion integration token (manifest + dynamic schema + settings input key).
pub const TOKEN_SECRET_KEY: &str = "notion_token";
/// Key of the dynamic multiselect of selected data sources.
pub const SELECTED_BASES_KEY: &str = "selected_bases";
/// Default row template (placeholders: `{title}`, `{status}`, `{date}`).
pub const DEFAULT_TEMPLATE: &str = "{title}  {status}  {date}";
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
///
/// The 64-field dynamic schema cap fits token + `selected_bases` + 8 fields per base for at most
/// 7 bases (2 + 7 * 8 = 58 fields).
pub const MAX_SELECTED_BASES: usize = 7;
/// Maximum rendered row text length in Unicode scalar values (including the ellipsis).
pub const ROW_MAX_CHARS: usize = 120;
/// Maximum template setting length in Unicode scalar values.
pub const MAX_TEMPLATE_CHARS: usize = 500;
/// Maximum raw JSON filter text size in bytes.
pub const MAX_FILTER_JSON_BYTES: usize = 8192;
/// Maximum dynamic schema field description length (host validation limit).
pub const MAX_DESCRIPTION_CHARS: usize = 500;
/// Target serialized output budget (60 KiB, leaving 4 KiB headroom below the 64 KiB host cap).
pub const OUTPUT_BUDGET_BYTES: usize = 60 * 1024;
/// Hard host output JSON cap (only used by tests/documentation; the plugin targets
/// [`OUTPUT_BUDGET_BYTES`]).
pub const HOST_OUTPUT_LIMIT_BYTES: usize = 65_536;
/// Maximum `_columns` description length (property list is truncated to fit).
pub const COLUMNS_DESCRIPTION_CHARS: usize = 200;
/// Maximum dynamic schema field label length.
pub const MAX_LABEL_CHARS: usize = 120;
/// Maximum option value/label length.
pub const MAX_OPTION_CHARS: usize = 120;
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
/// Per-base setting suffixes (after `base_<sanitized id>_`).
pub const SUFFIX_TITLE: &str = "title";
pub const SUFFIX_COLUMNS: &str = "columns";
pub const SUFFIX_TEMPLATE: &str = "template";
pub const SUFFIX_SORT: &str = "sort";
pub const SUFFIX_FILTER: &str = "filter";
pub const SUFFIX_LIMIT: &str = "limit";
pub const SUFFIX_REFRESH: &str = "refresh";
pub const SUFFIX_SECTION: &str = "section";

const BASE_KEY_PREFIX: &str = "base_";
const MAX_KEY_LEN: usize = 64;
const MAX_KEY_ID_BYTES: usize = MAX_KEY_LEN - BASE_KEY_PREFIX.len() - 1 - 8; // 50

/// Token field description (same wording as the manifest bootstrap setting).
pub const TOKEN_DESCRIPTION: &str = "Stored in Windows Credential Manager (never in config.json or logs). Databases and pages must be shared with the integration (Notion page menu -> Connections -> Connect to).";

/// One selected data source with its stable, schema-valid settings key prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedBase {
    /// Data source ID from the `selected_bases` setting.
    pub id: String,
    /// Sanitized lowercase ID fragment used in `base_<prefix>_<suffix>` keys.
    pub key_prefix: String,
}

/// One base's parsed settings (before/independent of data source metadata).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseConfig {
    /// Data source ID.
    pub id: String,
    /// Settings key prefix (sanitized lowercase data source ID).
    pub key_prefix: String,
    /// Configured title property name (`""` = fallback to first title-typed property).
    pub title_property: String,
    /// Ordered property names for column rendering when the template is empty.
    pub columns: Vec<String>,
    /// Row template (`""` explicitly cleared -> columns/default template).
    pub template: String,
    /// Sort setting (`Property asc|desc` or empty).
    pub sort: String,
    /// Filter setting (`Property=value` or raw JSON object or empty).
    pub filter: String,
    /// Clamped row limit (1..=50).
    pub limit: u64,
    /// Clamped refresh interval in seconds (10..=300).
    pub refresh_seconds: u64,
    /// Raw section title setting (`""` = database/discovered title).
    pub section_title_setting: String,
}

/// Parsed sort setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortSpec {
    /// Exact property name from the data source schema.
    pub property: String,
    /// Sort direction.
    pub direction: SortDirection,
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

/// Returns the stable setting key for one per-base field.
pub fn base_field_key(key_prefix: &str, suffix: &str) -> String {
    format!("{BASE_KEY_PREFIX}{key_prefix}_{suffix}")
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

/// Trims, drops empties, deduplicates preserving order and caps the selected base IDs, then
/// assigns unique schema-valid key prefixes. Returns `(selected, ignored_count)`.
pub fn select_bases(raw: &[String], max_bases: usize) -> (Vec<SelectedBase>, usize) {
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    for item in raw {
        let id = item.trim();
        if id.is_empty() {
            continue;
        }
        if seen.insert(id.to_string()) {
            ids.push(id.to_string());
        }
    }
    let ignored = ids.len().saturating_sub(max_bases);
    ids.truncate(max_bases);

    // Collision suffixes are deterministic functions of the data source ID (never selection
    // order): if several IDs sanitize to the same base prefix, every member of that group gets
    // a stable hash suffix.
    let mut base_counts: HashMap<String, usize> = HashMap::new();
    for id in &ids {
        let base = normalized_key_base(id);
        *base_counts.entry(base).or_insert(0) += 1;
    }

    let mut used = BTreeSet::new();
    let mut selected = Vec::with_capacity(ids.len());
    for id in ids {
        let base = normalized_key_base(&id);
        let collides = base_counts.get(&base).copied().unwrap_or(0) > 1;
        let mut candidate = if collides {
            prefixed_with_id_hash(&base, &id, 0)
        } else {
            base.clone()
        };
        let mut salt = 1u64;
        while used.contains(&candidate) {
            candidate = prefixed_with_id_hash(&base, &id, salt);
            salt = salt.wrapping_add(1);
        }
        used.insert(candidate.clone());
        selected.push(SelectedBase {
            id,
            key_prefix: candidate,
        });
    }
    (selected, ignored)
}

fn normalized_key_base(id: &str) -> String {
    let base = sanitize_key_part(id);
    if base.is_empty() {
        "data-source".to_string()
    } else {
        base
    }
}

fn prefixed_with_id_hash(base: &str, id: &str, salt: u64) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in id.trim().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= salt;
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    let suffix = format!("-{hash:016x}");
    let available = MAX_KEY_ID_BYTES.saturating_sub(suffix.len());
    let mut candidate = truncate_chars(base, available);
    if candidate.is_empty() {
        candidate = "data-source".to_string();
    }
    candidate.push_str(&suffix);
    candidate
}

fn sanitize_key_part(id: &str) -> String {
    let lowered = id.trim().to_ascii_lowercase();
    let mut out = String::new();
    for ch in lowered.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('-');
        }
        if out.len() >= MAX_KEY_ID_BYTES {
            break;
        }
    }
    out
}

/// Reads and clamps one base's settings from the plugin input (applying schema defaults when
/// keys are missing).
pub fn parse_base_config(ctx: &Context, base: &SelectedBase) -> BaseConfig {
    let key = |suffix: &str| base_field_key(&base.key_prefix, suffix);

    let title_property = ctx
        .get(&key(SUFFIX_TITLE))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let mut columns = Vec::new();
    let mut seen_columns = BTreeSet::new();
    for column in ctx.string_list(&key(SUFFIX_COLUMNS)) {
        let trimmed = column.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen_columns.insert(trimmed.to_string()) {
            columns.push(trimmed.to_string());
        }
    }

    let template = ctx
        .get(&key(SUFFIX_TEMPLATE))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_TEMPLATE)
        .trim()
        .to_string();
    let template = truncate_chars(&template, MAX_TEMPLATE_CHARS);

    let sort = ctx
        .get(&key(SUFFIX_SORT))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let filter = ctx
        .get(&key(SUFFIX_FILTER))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let limit = clamp_number_setting(
        ctx.get(&key(SUFFIX_LIMIT)).and_then(Value::as_f64),
        DEFAULT_LIMIT,
        MIN_LIMIT,
        MAX_LIMIT,
    );
    let refresh_seconds = clamp_number_setting(
        ctx.get(&key(SUFFIX_REFRESH)).and_then(Value::as_f64),
        DEFAULT_REFRESH_SECONDS,
        MIN_REFRESH_SECONDS,
        MAX_REFRESH_SECONDS,
    );
    let section_title_setting = ctx
        .get(&key(SUFFIX_SECTION))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    BaseConfig {
        id: base.id.clone(),
        key_prefix: base.key_prefix.clone(),
        title_property,
        columns,
        template,
        sort,
        filter,
        limit,
        refresh_seconds,
        section_title_setting,
    }
}

/// FNV-1a fingerprint of the query-affecting settings of a base (title property, columns,
/// template, sort, filter, limit). Changing these forces an immediate refresh of that base;
/// section title and refresh interval changes render from cache / adjust the schedule.
pub fn config_fingerprint(config: &BaseConfig) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    fn update(hash: &mut u64, bytes: &[u8]) {
        for byte in bytes {
            *hash ^= u64::from(*byte);
            *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        *hash ^= 0xff;
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    update(&mut hash, config.id.as_bytes());
    update(&mut hash, config.title_property.as_bytes());
    for column in &config.columns {
        update(&mut hash, column.as_bytes());
    }
    update(&mut hash, config.template.as_bytes());
    update(&mut hash, config.sort.as_bytes());
    update(&mut hash, config.filter.as_bytes());
    update(&mut hash, &config.limit.to_le_bytes());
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
/// else `Notion <short id>`; collapsed and truncated to 64 chars.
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
    base_display_title(&config.id, discovered_title, meta)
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

/// Builds the dynamic settings schema: token, `selected_bases` (when options exist), and per-base
/// fields for the selected bases that have metadata. Fallback fields omit the `_title` select
/// when metadata is unavailable so select/multiselect options are never empty.
pub fn build_settings_schema(
    entries: &[DiscoveredBase],
    selected: &[SelectedBase],
    metadata: &HashMap<String, DataSourceMeta>,
) -> Vec<SettingField> {
    let mut schema = vec![token_field()];

    if !entries.is_empty() {
        let mut options = Vec::new();
        let mut seen_values = BTreeSet::new();
        for entry in entries {
            let value = entry.id.trim();
            if value.is_empty() || value.chars().count() > MAX_OPTION_CHARS {
                continue;
            }
            if !seen_values.insert(value.to_string()) {
                continue;
            }
            let label = truncate_chars(&option_label(entry), MAX_OPTION_CHARS);
            if label.is_empty() {
                continue;
            }
            options.push(SelectOption::new(value, label));
        }
        if !options.is_empty() {
            schema.push(
                SettingField::new(
                    SELECTED_BASES_KEY,
                    "Notion databases",
                    SettingType::Multiselect,
                )
                    .with_default(json!([]))
                    .with_options(options)
                    .with_description(truncate_chars(
                        "Databases (data sources) to show as OSD sections. Up to 7 selected bases are shown in the order selected; extra selections are ignored.",
                        MAX_DESCRIPTION_CHARS,
                    )),
            );
        }
    }

    for base in selected {
        let meta = metadata.get(&base.id);
        let discovered_title = entries
            .iter()
            .find(|entry| entry.id == base.id)
            .map(|entry| entry.title.as_str())
            .unwrap_or("");
        let display_title = base_display_title(&base.id, discovered_title, meta);
        let label_base = truncate_chars(&collapse_whitespace(&display_title), 70);
        let key = |suffix: &str| base_field_key(&base.key_prefix, suffix);

        if let Some(meta) = meta {
            let options = title_select_options(meta);
            if let Some(first) = options.first().map(|option| option.value.clone()) {
                schema.push(
                    SettingField::new(
                        key(SUFFIX_TITLE),
                        truncate_chars(&format!("{label_base}: Title property"), MAX_LABEL_CHARS),
                        SettingType::Select,
                    )
                    .with_options(options)
                    .with_default(first)
                    .with_description(truncate_chars(
                        "Property used for the {title} placeholder and title column. Defaults to the first title-typed property.",
                        MAX_DESCRIPTION_CHARS,
                    )),
                );
            }
        }

        let columns_description = match meta {
            Some(meta) => format!(
                "Columns when row template is empty (empty = default template). Properties: {}",
                available_properties(meta)
            ),
            None => "Columns when row template is empty (empty = default template). Available properties unavailable: metadata could not be loaded.".to_string(),
        };
        schema.push(
            SettingField::new(
                key(SUFFIX_COLUMNS),
                truncate_chars(&format!("{label_base}: Columns"), MAX_LABEL_CHARS),
                SettingType::List,
            )
            .with_default(json!([]))
            .with_description(truncate_chars(
                &columns_description,
                COLUMNS_DESCRIPTION_CHARS,
            )),
        );
        schema.push(
            SettingField::new(
                key(SUFFIX_TEMPLATE),
                truncate_chars(&format!("{label_base}: Row template"), MAX_LABEL_CHARS),
                SettingType::String,
            )
            .with_default(DEFAULT_TEMPLATE)
            .with_placeholder(DEFAULT_TEMPLATE)
            .with_description(truncate_chars(
                "Row template. {title} uses the configured title property, {Property Name} uses an exact property name, and {status}/{date} are standard slots. Unknown/empty placeholders are omitted; whitespace is collapsed and rows are truncated to 120 chars with an ellipsis. If empty and columns are set, columns are shown; if both are empty the default template is used.",
                MAX_DESCRIPTION_CHARS,
            )),
        );
        schema.push(
            SettingField::new(
                key(SUFFIX_SORT),
                truncate_chars(&format!("{label_base}: Sort"), MAX_LABEL_CHARS),
                SettingType::String,
            )
            .with_default("")
            .with_placeholder("Due date desc")
            .with_description(truncate_chars(
                "Sort as 'Property asc' or 'Property desc' (property name may contain spaces; the last word is the direction). Property must exist in the database. Empty = no sort.",
                MAX_DESCRIPTION_CHARS,
            )),
        );
        schema.push(
            SettingField::new(
                key(SUFFIX_FILTER),
                truncate_chars(&format!("{label_base}: Filter"), MAX_LABEL_CHARS),
                SettingType::String,
            )
            .with_default("")
            .with_placeholder("Status=Done")
            .with_description(truncate_chars(
                "Simple filter 'Property=value' (title/rich_text: contains; select/status/date: equals; multi_select: contains; number: equals; checkbox: true/false; people/relation: contains; unique_id: equals) or a raw Notion JSON filter object starting with '{' (max 8192 bytes). Empty = all rows.",
                MAX_DESCRIPTION_CHARS,
            )),
        );
        schema.push(
            SettingField::new(
                key(SUFFIX_LIMIT),
                truncate_chars(&format!("{label_base}: Row limit"), MAX_LABEL_CHARS),
                SettingType::Number,
            )
            .with_default(json!(DEFAULT_LIMIT))
            .with_description(truncate_chars(
                "Maximum rows shown in this section (integer clamped to 1-50).",
                MAX_DESCRIPTION_CHARS,
            )),
        );
        schema.push(
            SettingField::new(
                key(SUFFIX_REFRESH),
                truncate_chars(&format!("{label_base}: Refresh (seconds)"), MAX_LABEL_CHARS),
                SettingType::Number,
            )
            .with_default(json!(DEFAULT_REFRESH_SECONDS))
            .with_description(truncate_chars(
                "Per-base query refresh interval in seconds (integer clamped to 10-300; default 60).",
                MAX_DESCRIPTION_CHARS,
            )),
        );
        schema.push(
            SettingField::new(
                key(SUFFIX_SECTION),
                truncate_chars(&format!("{label_base}: Section title"), MAX_LABEL_CHARS),
                SettingType::String,
            )
            .with_default(display_title)
            .with_placeholder(truncate_chars(&label_base, MAX_OPTION_CHARS))
            .with_description(truncate_chars(
                "Title rendered as the OSD section header (max 64 chars; truncated). Empty = database title.",
                MAX_DESCRIPTION_CHARS,
            )),
        );
    }

    if schema.len() > MAX_SETTINGS_FIELDS {
        schema.truncate(MAX_SETTINGS_FIELDS);
    }
    schema.retain(|field| field.validate().is_ok());
    schema
}

/// The dynamic (and bootstrap-equivalent) secret token field.
pub fn token_field() -> SettingField {
    SettingField::new(TOKEN_SECRET_KEY, "Notion Integration Token", SettingType::Secret)
        .required()
        .with_placeholder("ntn_...")
        .with_description(TOKEN_DESCRIPTION)
}

fn option_label(entry: &DiscoveredBase) -> String {
    let title = collapse_whitespace(&entry.title);
    if !title.is_empty() {
        return title;
    }
    let short: String = entry.id.trim().chars().take(8).collect();
    if short.is_empty() {
        "Untitled data source".to_string()
    } else {
        format!("Untitled ({short})")
    }
}

fn title_select_options(meta: &DataSourceMeta) -> Vec<SelectOption> {
    let mut seen = BTreeSet::new();
    let mut options = Vec::new();
    for property in &meta.properties {
        if property.kind != "title" {
            continue;
        }
        let name = property.name.trim();
        let len = name.chars().count();
        if len == 0 || len > MAX_OPTION_CHARS || !seen.insert(name.to_string()) {
            continue;
        }
        options.push(SelectOption::new(name, name));
    }
    options
}

fn available_properties(meta: &DataSourceMeta) -> String {
    meta.properties
        .iter()
        .map(|property| {
            let kind = if property.kind.is_empty() {
                "unknown"
            } else {
                property.kind.as_str()
            };
            format!("{} ({kind})", property.name)
        })
        .collect::<Vec<_>>()
        .join(", ")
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

/// Resolves a placeholder name to a property in `meta` for requested-properties purposes.
fn resolve_placeholder_property(placeholder: &str, meta: &DataSourceMeta) -> Option<String> {
    if placeholder.is_empty() || placeholder == "title" {
        return None;
    }
    if meta.property(placeholder).is_some() {
        return Some(placeholder.to_string());
    }
    standard_slot_property(placeholder, meta).map(|property| property.name.clone())
}

fn standard_slot_property<'a>(
    placeholder: &str,
    meta: &'a DataSourceMeta,
) -> Option<&'a PropertyMeta> {
    if placeholder.eq_ignore_ascii_case("status") {
        if let Some(property) = meta.property_ignore_case("status") {
            return Some(property);
        }
        return meta.first_property_of_kind("status");
    }
    if placeholder.eq_ignore_ascii_case("date") {
        if let Some(property) = meta.property_ignore_case("date") {
            return Some(property);
        }
        return meta.first_property_of_kind("date");
    }
    None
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

enum TemplateSegment<'a> {
    Text(&'a str),
    Placeholder(String),
}

/// Shared template scanner used by placeholder discovery and row rendering.
fn template_segments(template: &str) -> Vec<TemplateSegment<'_>> {
    let mut segments = Vec::new();
    let mut cursor = 0usize;
    while cursor < template.len() {
        let Some(relative_open) = template[cursor..].find('{') else {
            segments.push(TemplateSegment::Text(&template[cursor..]));
            break;
        };
        let open = cursor + relative_open;
        if open > cursor {
            segments.push(TemplateSegment::Text(&template[cursor..open]));
        }
        let Some(relative_close) = template[open + 1..].find('}') else {
            segments.push(TemplateSegment::Text(&template[open..]));
            break;
        };
        let close = open + 1 + relative_close;
        segments.push(TemplateSegment::Placeholder(
            template[open + 1..close].trim().to_string(),
        ));
        cursor = close + 1;
    }
    segments
}

fn placeholders_in(template: &str) -> Vec<String> {
    template_segments(template)
        .into_iter()
        .filter_map(|segment| match segment {
            TemplateSegment::Placeholder(name) => Some(name),
            TemplateSegment::Text(_) => None,
        })
        .collect()
}

/// Ordered property names to request with repeated `filter_properties` query parameters
/// (2026-12-01 returns only title without it).
pub fn requested_properties(config: &BaseConfig, meta: &DataSourceMeta) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(title_name) = resolve_title_property_name(meta, config) {
        add_unique(&mut out, &title_name);
    }

    let template = config.template.trim();
    if !template.is_empty() {
        for placeholder in placeholders_in(template) {
            if let Some(name) = resolve_placeholder_property(&placeholder, meta) {
                add_unique(&mut out, &name);
            }
        }
    } else if !config.columns.is_empty() {
        for column in &config.columns {
            if let Some(name) = resolve_column_property(column, meta) {
                add_unique(&mut out, &name);
            }
        }
    } else {
        for placeholder in placeholders_in(DEFAULT_TEMPLATE) {
            if let Some(name) = resolve_placeholder_property(&placeholder, meta) {
                add_unique(&mut out, &name);
            }
        }
    }
    out
}

/// Parses `Property asc|desc` (last whitespace-separated word is the direction; property names
/// may contain spaces and are matched case-sensitively against metadata).
pub fn parse_sort(input: &str, meta: &DataSourceMeta) -> Result<Option<SortSpec>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut parts = trimmed.rsplitn(2, char::is_whitespace);
    let direction_word = parts.next().unwrap_or("");
    let Some(property_part) = parts.next() else {
        return Err("Sort must be 'Property asc' or 'Property desc'.".to_string());
    };
    let property = property_part.trim();
    if property.is_empty() {
        return Err("Sort must be 'Property asc' or 'Property desc'.".to_string());
    }
    let direction = match direction_word.to_ascii_lowercase().as_str() {
        "asc" | "ascending" => SortDirection::Ascending,
        "desc" | "descending" => SortDirection::Descending,
        other => {
            return Err(format!(
                "Sort direction '{other}' must be 'asc' or 'desc'."
            ))
        }
    };
    if meta.property(property).is_none() {
        return Err(format!(
            "Sort property '{property}' was not found in the data source schema."
        ));
    }
    Ok(Some(SortSpec {
        property: property.to_string(),
        direction,
    }))
}

/// Parses the filter setting: raw JSON object starting with `{` (max 8192 bytes), or simple
/// `Property=value` equality mapped according to the property type.
pub fn parse_filter(input: &str, meta: &DataSourceMeta) -> Result<Option<Value>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.starts_with('{') {
        if trimmed.len() > MAX_FILTER_JSON_BYTES {
            return Err(format!(
                "Filter JSON is too large (max {MAX_FILTER_JSON_BYTES} bytes)."
            ));
        }
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|error| format!("Invalid filter JSON: {error}"))?;
        if !value.is_object() {
            return Err("Filter JSON must be a JSON object.".to_string());
        }
        return Ok(Some(value));
    }

    let Some((property_part, raw_value)) = trimmed.split_once('=') else {
        return Err("Filter must be 'Property=value' or a raw JSON filter object starting with '{'.".to_string());
    };
    let property = property_part.trim();
    let value = raw_value.trim();
    if property.is_empty() {
        return Err("Filter property is empty.".to_string());
    }
    if value.is_empty() {
        return Err("Filter value is empty.".to_string());
    }
    let Some(meta_property) = meta.property(property) else {
        return Err(format!(
            "Filter property '{property}' was not found in the data source schema."
        ));
    };

    let filter = match meta_property.kind.as_str() {
        "title" => json!({ "property": property, "title": { "contains": value } }),
        "rich_text" => json!({ "property": property, "rich_text": { "contains": value } }),
        "select" => json!({ "property": property, "select": { "equals": value } }),
        "status" => json!({ "property": property, "status": { "equals": value } }),
        "date" => json!({ "property": property, "date": { "equals": value } }),
        "multi_select" => json!({ "property": property, "multi_select": { "contains": value } }),
        "people" => json!({
            "property": property,
            "people": { "contains": value }
        }),
        "relation" => json!({
            "property": property,
            "relation": { "contains": value }
        }),
        "number" => {
            let number: f64 = value
                .parse()
                .ok()
                .filter(|number: &f64| number.is_finite())
                .ok_or_else(|| format!("Filter value '{value}' for number property '{property}' must be a number."))?;
            json!({ "property": property, "number": { "equals": number } })
        }
        "unique_id" => {
            let number: f64 = value
                .parse()
                .ok()
                .filter(|number: &f64| number.is_finite() && number.fract() == 0.0)
                .ok_or_else(|| format!("Filter value '{value}' for unique_id property '{property}' must be an integer."))?;
            let integer = number as i64;
            json!({ "property": property, "unique_id": { "equals": integer } })
        }
        "checkbox" => {
            let checked = match value.to_ascii_lowercase().as_str() {
                "true" | "yes" | "1" => true,
                "false" | "no" | "0" => false,
                _ => {
                    return Err(format!(
                        "Filter value '{value}' for checkbox property '{property}' must be true/false."
                    ))
                }
            };
            json!({ "property": property, "checkbox": { "equals": checked } })
        }
        other => {
            let kind = if other.is_empty() { "unknown" } else { other };
            return Err(format!(
                "Simple filter on property '{property}' (type '{kind}') is not supported; use a raw JSON filter object instead."
            ));
        }
    };
    Ok(Some(filter))
}

/// Builds the Notion query body (`page_size`, optional `sorts`, optional `filter`) and the
/// `filter_properties` list needed for rendering.
pub fn build_query_plan(
    config: &BaseConfig,
    meta: &DataSourceMeta,
) -> Result<QueryPlan, String> {
    let sort = parse_sort(&config.sort, meta)?;
    let filter = parse_filter(&config.filter, meta)?;
    let mut body = serde_json::Map::new();
    body.insert("page_size".to_string(), json!(config.limit));
    if let Some(sort) = sort {
        body.insert(
            "sorts".to_string(),
            json!([{ "property": sort.property, "direction": sort.direction.as_notion() }]),
        );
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

fn placeholder_value(
    name: &str,
    page: &Page,
    meta: &DataSourceMeta,
    config: &BaseConfig,
) -> String {
    if name.is_empty() {
        return String::new();
    }
    if name == "title" {
        return title_value(page, meta, config);
    }
    if page.properties.contains_key(name) {
        return page.property(name);
    }
    if let Some(property) = standard_slot_property(name, meta) {
        if page.properties.contains_key(&property.name) {
            return page.property(&property.name);
        }
    }
    String::new()
}

fn render_template(
    template: &str,
    page: &Page,
    meta: &DataSourceMeta,
    config: &BaseConfig,
) -> String {
    let mut out = String::new();
    for segment in template_segments(template) {
        match segment {
            TemplateSegment::Text(text) => out.push_str(text),
            TemplateSegment::Placeholder(name) => {
                out.push_str(&placeholder_value(&name, page, meta, config));
            }
        }
    }
    out
}

fn render_columns(page: &Page, meta: &DataSourceMeta, config: &BaseConfig) -> String {
    let mut parts = vec![title_value(page, meta, config)];
    let title_name = resolve_title_property_name(meta, config);
    for column in &config.columns {
        let column = column.trim();
        if column.is_empty() {
            continue;
        }
        if column == "title" {
            continue;
        }
        if let Some(name) = resolve_column_property(column, meta) {
            if title_name
                .as_deref()
                .is_some_and(|title| title.eq_ignore_ascii_case(&name))
            {
                continue;
            }
            if page.properties.contains_key(&name) {
                parts.push(page.property(&name));
            }
        }
    }
    parts.join("  ")
}

/// Renders one page row (single line, collapsed whitespace, truncated to 120 chars with `…`).
pub fn render_row(page: &Page, meta: &DataSourceMeta, config: &BaseConfig) -> String {
    let template = config.template.trim();
    let raw = if !template.is_empty() {
        render_template(template, page, meta, config)
    } else if !config.columns.is_empty() {
        render_columns(page, meta, config)
    } else {
        render_template(DEFAULT_TEMPLATE, page, meta, config)
    };
    let collapsed = collapse_whitespace(&raw);
    let truncated = truncate_with_ellipsis(&collapsed, ROW_MAX_CHARS);
    if !truncated.is_empty() {
        return truncated;
    }
    let title = collapse_whitespace(&title_value(page, meta, config));
    let title_row = truncate_with_ellipsis(&title, ROW_MAX_CHARS);
    if !title_row.is_empty() {
        title_row
    } else {
        "—".to_string()
    }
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
    fn update(hash: &mut u64, bytes: &[u8]) {
        for byte in bytes {
            *hash ^= u64::from(*byte);
            *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        *hash ^= 0xff;
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    update(&mut hash, config.id.as_bytes());
    update(&mut hash, config.key_prefix.as_bytes());
    update(&mut hash, config.title_property.as_bytes());
    for column in &config.columns {
        update(&mut hash, column.as_bytes());
    }
    update(&mut hash, config.template.as_bytes());
    update(&mut hash, config.sort.as_bytes());
    update(&mut hash, config.filter.as_bytes());
    update(&mut hash, &config.limit.to_le_bytes());
    update(&mut hash, &config.refresh_seconds.to_le_bytes());
    update(&mut hash, config.section_title_setting.as_bytes());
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

fn trim_schema_descriptions(output: &mut PluginOutput, max_chars: usize) {
    if let Some(schema) = output.settings_schema.as_mut() {
        for field in schema.iter_mut() {
            if field.description.is_none() {
                continue;
            }
            if max_chars == 0 {
                field.description = None;
            } else if let Some(description) = field.description.as_deref() {
                if description.chars().count() > max_chars {
                    field.description = Some(truncate_chars(description, max_chars));
                }
            }
        }
    }
}

/// Drops one option from a schema select/multiselect field (preferring selected base IDs for
/// `selected_bases`), removing the field if its options become empty. Returns true on change.
fn drop_one_schema_option(output: &mut PluginOutput, preferred_option_values: &[String]) -> bool {
    let Some(schema) = output.settings_schema.as_mut() else {
        return false;
    };
    let mut order: Vec<usize> = schema
        .iter()
        .enumerate()
        .filter(|(_, field)| field.key == SELECTED_BASES_KEY)
        .map(|(index, _)| index)
        .collect();
    order.extend(
        schema
            .iter()
            .enumerate()
            .filter(|(_, field)| field.key != SELECTED_BASES_KEY)
            .map(|(index, _)| index),
    );
    for index in order {
        let mut removed = false;
        let mut remove_field = false;
        if let Some(field) = schema.get_mut(index) {
            if let Some(options) = field.options.as_mut() {
                if !options.is_empty() {
                    let position = options
                        .iter()
                        .rposition(|option| {
                            !preferred_option_values
                                .iter()
                                .any(|preferred| preferred == option.value.as_str())
                        })
                        .or_else(|| options.len().checked_sub(1));
                    if let Some(position) = position {
                        options.remove(position);
                        removed = true;
                        remove_field = options.is_empty();
                    }
                }
            }
        }
        if removed {
            if remove_field {
                schema.remove(index);
            }
            return true;
        }
    }
    false
}

fn budget_fallback_output(next_refresh_seconds: Option<u64>) -> PluginOutput {
    PluginOutput::new(View::from_error(
        "Notion output exceeded the safe size budget; reduce selected databases, row limits, or available properties.",
    ))
    .with_next_refresh_seconds(next_refresh_seconds.unwrap_or(DEFAULT_REFRESH_SECONDS))
    .with_settings_schema(vec![token_field()])
}

/// Deterministically trims an output so its serialized JSON stays within
/// [`OUTPUT_BUDGET_BYTES`] (60 KiB, leaving headroom below the 64 KiB host cap):
/// 1. schema descriptions are shortened (200 -> 120 -> 60 -> 24 -> removed) to fit the non-row
///    overhead;
/// 2. discovery options are dropped from the end (keeping currently selected base options
///    first) if the schema/overhead alone is still too large;
/// 3. rows are removed from the last sections first (preserving earlier bases and earlier rows);
/// 4. a last-resort error view with only the token field is returned if even the schema
///    overhead cannot fit.
pub fn fit_output_budget(
    mut output: PluginOutput,
    preferred_option_values: &[String],
) -> PluginOutput {
    let budget = OUTPUT_BUDGET_BYTES;
    debug_assert!(OUTPUT_BUDGET_BYTES <= HOST_OUTPUT_LIMIT_BYTES);
    if serialized_output_len(&output) <= budget {
        return output;
    }

    // Fit the non-row overhead (schema + section headers/summaries) first so cached rows are
    // only dropped when they genuinely exceed the remaining budget. Reserve a small window for
    // at least one row before settling the overhead.
    const ROW_RESERVE_BYTES: usize = 2048;
    let overhead_budget = budget.saturating_sub(ROW_RESERVE_BYTES);
    let mut description_caps = [200usize, 120, 60, 24, 0].into_iter();
    while serialized_overhead_len(&output) > overhead_budget {
        let Some(cap) = description_caps.next() else {
            if drop_one_schema_option(&mut output, preferred_option_values) {
                continue;
            }
            if serialized_overhead_len(&output) <= budget {
                break;
            }
            return budget_fallback_output(output.next_refresh_seconds);
        };
        trim_schema_descriptions(&mut output, cap);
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
    use devosd::{PluginOutput, View};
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

    fn entry(id: &str, title: &str) -> DiscoveredBase {
        DiscoveredBase {
            id: id.to_string(),
            title: title.to_string(),
            url: String::new(),
            object: "data_source".to_string(),
            meta: None,
        }
    }

    fn config(id: &str) -> BaseConfig {
        BaseConfig {
            id: id.to_string(),
            key_prefix: sanitize_key_part(id),
            title_property: String::new(),
            columns: Vec::new(),
            template: DEFAULT_TEMPLATE.to_string(),
            sort: String::new(),
            filter: String::new(),
            limit: DEFAULT_LIMIT,
            refresh_seconds: DEFAULT_REFRESH_SECONDS,
            section_title_setting: String::new(),
        }
    }

    fn is_valid_key(key: &str) -> bool {
        let mut chars = key.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        key.len() <= 64
            && (first.is_ascii_lowercase() || first.is_ascii_digit())
            && chars.all(|ch| {
                ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-'
            })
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
    fn select_bases_dedupes_caps_and_assigns_unique_valid_key_prefixes() {
        let raw: Vec<String> = [
            " ds-1 ", "ds-1", "", "abc", "ABC", "ds-2", "ds-3", "ds-4", "ds-5", "ds-6", "ds-7",
        ]
        .iter()
        .map(|value| value.to_string())
        .collect();
        let (selected, ignored) = select_bases(&raw, MAX_SELECTED_BASES);
        assert_eq!(selected.len(), MAX_SELECTED_BASES);
        assert_eq!(ignored, 2);
        assert_eq!(selected[0].id, "ds-1");
        assert_ne!(selected[1].key_prefix, selected[2].key_prefix);
        let mut seen = BTreeSet::new();
        for base in &selected {
            assert!(seen.insert(base.key_prefix.clone()));
            for suffix in [
                "title", "columns", "template", "sort", "filter", "limit", "refresh", "section",
            ] {
                let key = base_field_key(&base.key_prefix, suffix);
                assert!(is_valid_key(&key), "invalid key {key}");
                assert!(key.len() <= 64, "key too long: {key}");
            }
            let section_id = section_id_for_base(&base.id);
            assert!(section_id.len() <= 64);
            assert!(section_id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')));
        }
        let long = "X".repeat(100);
        let (selected, _) = select_bases(&[long], MAX_SELECTED_BASES);
        let key = base_field_key(&selected[0].key_prefix, "template");
        assert!(is_valid_key(&key));
        assert!(key.len() <= 64);
    }

    #[test]
    fn key_prefix_collision_suffix_is_stable_across_selection_order() {
        let first = select_bases(
            &["abc".to_string(), "ABC".to_string(), "ds-1".to_string()],
            MAX_SELECTED_BASES,
        )
        .0;
        let second = select_bases(
            &["ds-1".to_string(), "ABC".to_string(), "abc".to_string()],
            MAX_SELECTED_BASES,
        )
        .0;
        assert_eq!(first.len(), second.len());
        for id in ["abc", "ABC", "ds-1"] {
            let prefix_first = first
                .iter()
                .find(|base| base.id == id)
                .map(|base| base.key_prefix.as_str())
                .unwrap();
            let prefix_second = second
                .iter()
                .find(|base| base.id == id)
                .map(|base| base.key_prefix.as_str())
                .unwrap();
            assert_eq!(prefix_first, prefix_second, "prefix for {id} changed with order");
            assert!(prefix_first.starts_with("abc-") || id == "ds-1");
        }
        assert_eq!(
            first.iter().find(|base| base.id == "ds-1").unwrap().key_prefix,
            "ds-1"
        );
        assert_ne!(
            first.iter().find(|base| base.id == "abc").unwrap().key_prefix,
            first.iter().find(|base| base.id == "ABC").unwrap().key_prefix
        );
    }

    #[test]
    fn settings_schema_has_token_selection_and_ordered_per_base_fields() {
        let entries = vec![entry("ds-2", "Beta"), entry("ds-1", "Tasks")];
        let (selected, _) = select_bases(&["ds-1".to_string()], MAX_SELECTED_BASES);
        let mut metadata = HashMap::new();
        metadata.insert("ds-1".to_string(), meta());
        let schema = build_settings_schema(&entries, &selected, &metadata);
        assert_eq!(schema.len(), 2 + 8);
        for field in &schema {
            field.validate().expect("field validates");
            assert!(is_valid_key(&field.key), "invalid key {}", field.key);
        }

        let token = &schema[0];
        assert_eq!(token.key, TOKEN_SECRET_KEY);
        assert_eq!(token.ty, SettingType::Secret);
        assert!(token.required);
        assert!(token.default.is_none());
        assert_eq!(token.placeholder.as_deref(), Some("ntn_..."));
        assert!(token.description.as_ref().unwrap().len() <= 500);

        let selection = &schema[1];
        assert_eq!(selection.key, SELECTED_BASES_KEY);
        assert_eq!(selection.ty, SettingType::Multiselect);
        assert_eq!(selection.default, Some(json!([])));
        let options = selection.options.as_ref().unwrap();
        assert_eq!(options.len(), 2);
        assert_eq!(options[0].value, "ds-2");
        assert_eq!(options[0].label, "Beta");
        assert_eq!(options[1].value, "ds-1");
        assert_eq!(options[1].label, "Tasks");
        assert!(selection.description.as_ref().unwrap().len() <= 500);

        let prefix = &selected[0].key_prefix;
        let keys: Vec<String> = schema[2..].iter().map(|field| field.key.clone()).collect();
        assert_eq!(
            keys,
            vec![
                base_field_key(prefix, "title"),
                base_field_key(prefix, "columns"),
                base_field_key(prefix, "template"),
                base_field_key(prefix, "sort"),
                base_field_key(prefix, "filter"),
                base_field_key(prefix, "limit"),
                base_field_key(prefix, "refresh"),
                base_field_key(prefix, "section"),
            ]
        );
        let title = &schema[2];
        assert_eq!(title.ty, SettingType::Select);
        let title_options = title.options.as_ref().unwrap();
        assert_eq!(title_options.len(), 1);
        assert_eq!(title_options[0].value, "Name");
        assert_eq!(title.default, Some(json!("Name")));

        let columns = &schema[3];
        assert_eq!(columns.ty, SettingType::List);
        assert_eq!(columns.default, Some(json!([])));
        let columns_desc = columns.description.as_ref().unwrap();
        assert!(columns_desc.chars().count() <= COLUMNS_DESCRIPTION_CHARS);
        assert!(columns_desc.contains("Name (title)"));
        assert!(columns_desc.contains("Date (date)"));

        let template = &schema[4];
        assert_eq!(template.ty, SettingType::String);
        assert_eq!(template.default, Some(json!(DEFAULT_TEMPLATE)));
        assert_eq!(template.placeholder.as_deref(), Some(DEFAULT_TEMPLATE));

        assert_eq!(schema[5].default, Some(json!("")));
        assert_eq!(schema[6].default, Some(json!("")));
        assert_eq!(schema[7].ty, SettingType::Number);
        assert_eq!(schema[7].default, Some(json!(5)));
        assert_eq!(schema[8].ty, SettingType::Number);
        assert_eq!(schema[8].default, Some(json!(60)));
        assert_eq!(schema[9].ty, SettingType::String);
        assert_eq!(schema[9].default, Some(json!("Tasks")));

        let output = PluginOutput::new(View::new()).with_settings_schema(schema);
        let value: Value = serde_json::from_str(&output.to_json(12)).unwrap();
        assert!(value["view"].get("error").is_none());
        assert_eq!(value["settingsSchema"].as_array().unwrap().len(), 10);
    }

    #[test]
    fn settings_schema_fallbacks_never_emit_empty_select_options() {
        // Empty discovery: no selected_bases field, token only.
        let schema = build_settings_schema(&[], &[], &HashMap::new());
        assert_eq!(schema.len(), 1);
        assert_eq!(schema[0].key, TOKEN_SECRET_KEY);
        schema[0].validate().unwrap();

        // Discovery entries exist but per-base metadata is missing: omit the title select.
        let entries = vec![entry("ds-1", "Tasks")];
        let (selected, _) = select_bases(&["ds-1".to_string()], MAX_SELECTED_BASES);
        let schema = build_settings_schema(&entries, &selected, &HashMap::new());
        assert_eq!(schema.len(), 2 + 7);
        assert!(schema.iter().all(|field| field.validate().is_ok()));
        assert!(schema
            .iter()
            .all(|field| !field.key.ends_with("_title")));
        let columns = schema
            .iter()
            .find(|field| field.key.ends_with("_columns"))
            .unwrap();
        assert!(columns
            .description
            .as_ref()
            .unwrap()
            .contains("metadata could not be loaded"));
        let output = PluginOutput::new(View::new()).with_settings_schema(schema);
        let value: Value = serde_json::from_str(&output.to_json(12)).unwrap();
        assert!(value["view"].get("error").is_none());

        // Metadata without any title property also omits the select.
        let metadata_no_title = meta_with(vec![prop("Status", "status")]);
        let mut metadata = HashMap::new();
        metadata.insert("ds-1".to_string(), metadata_no_title);
        let schema = build_settings_schema(&entries, &selected, &metadata);
        assert_eq!(schema.len(), 2 + 7);
        assert!(schema.iter().all(|field| field.validate().is_ok()));
        assert!(!schema.iter().any(|field| field.key.ends_with("_title")));

        // Max 7 selected bases with full title metadata stays <= 64 fields and validates.
        let many_entries: Vec<DiscoveredBase> = (0..7)
            .map(|index| entry(&format!("ds-{index}"), &format!("Base {index}")))
            .collect();
        let ids: Vec<String> = (0..7).map(|index| format!("ds-{index}")).collect();
        let (selected, _) = select_bases(&ids, MAX_SELECTED_BASES);
        let mut metadata = HashMap::new();
        for id in &ids {
            metadata.insert(id.clone(), meta());
        }
        let schema = build_settings_schema(&many_entries, &selected, &metadata);
        assert_eq!(schema.len(), 58);
        assert!(schema.len() <= MAX_SETTINGS_FIELDS);
        for field in &schema {
            field.validate().unwrap();
        }
        let output = PluginOutput::new(View::new()).with_settings_schema(schema);
        let value: Value = serde_json::from_str(&output.to_json(12)).unwrap();
        assert!(value["view"].get("error").is_none());
    }

    #[test]
    fn base_config_parses_defaults_and_clamps() {
        let (selected, _) = select_bases(&["ds-1".to_string()], 1);
        let base = &selected[0];
        let defaults = parse_base_config(&context(json!({})), base);
        assert_eq!(defaults.id, "ds-1");
        assert_eq!(defaults.title_property, "");
        assert!(defaults.columns.is_empty());
        assert_eq!(defaults.template, DEFAULT_TEMPLATE);
        assert_eq!(defaults.sort, "");
        assert_eq!(defaults.filter, "");
        assert_eq!(defaults.limit, 5);
        assert_eq!(defaults.refresh_seconds, 60);
        assert_eq!(defaults.section_title_setting, "");

        let key = |suffix: &str| base_field_key(&base.key_prefix, suffix);
        let settings = json!({
            key("title"): " Name ",
            key("columns"): [" Status ", "", "Date", "Status"],
            key("template"): "  {title} {Status}  ",
            key("sort"): " Date desc ",
            key("filter"): " Status=Done ",
            key("limit"): 999,
            key("refresh"): 1,
            key("section"): "  My   Tasks  "
        });
        let parsed = parse_base_config(&context(settings), base);
        assert_eq!(parsed.title_property, "Name");
        assert_eq!(parsed.columns, vec!["Status", "Date"]);
        assert_eq!(parsed.template, "{title} {Status}");
        assert_eq!(parsed.sort, "Date desc");
        assert_eq!(parsed.filter, "Status=Done");
        assert_eq!(parsed.limit, 50);
        assert_eq!(parsed.refresh_seconds, 10);
        assert_eq!(parsed.section_title_setting, "My   Tasks");

        let low = parse_base_config(
            &context(json!({
                key("limit"): 0,
                key("refresh"): 999,
                key("template"): ""
            })),
            base,
        );
        assert_eq!(low.limit, 1);
        assert_eq!(low.refresh_seconds, 300);
        assert_eq!(low.template, "");
    }

    #[test]
    fn config_fingerprint_tracks_query_settings_only() {
        let base = config("ds-1");
        let original = config_fingerprint(&base);

        let mut section_only = base.clone();
        section_only.section_title_setting = "Custom".to_string();
        section_only.refresh_seconds = 300;
        assert_eq!(config_fingerprint(&section_only), original);

        let mut columns = base.clone();
        columns.columns = vec!["Notes".to_string()];
        assert_ne!(config_fingerprint(&columns), original);

        let mut template = base.clone();
        template.template = "{Name}".to_string();
        assert_ne!(config_fingerprint(&template), original);

        let mut limit = base.clone();
        limit.limit = 10;
        assert_ne!(config_fingerprint(&limit), original);

        let mut sort = base.clone();
        sort.sort = "Date desc".to_string();
        assert_ne!(config_fingerprint(&sort), original);

        let mut filter = base.clone();
        filter.filter = "Status=Done".to_string();
        assert_ne!(config_fingerprint(&filter), original);

        let mut title = base.clone();
        title.title_property = "Name".to_string();
        assert_ne!(config_fingerprint(&title), original);
    }

    #[test]
    fn sort_dsl_parses_and_validates_against_metadata() {
        let meta = meta();
        let empty = parse_sort("   ", &meta).unwrap();
        assert!(empty.is_none());

        let parsed = parse_sort("Due date desc", &meta_with(vec![prop("Due date", "date")]))
            .unwrap()
            .unwrap();
        assert_eq!(parsed.property, "Due date");
        assert_eq!(parsed.direction, SortDirection::Descending);
        assert_eq!(parsed.direction.as_notion(), "descending");

        let parsed = parse_sort("Status ASC", &meta).unwrap().unwrap();
        assert_eq!(parsed.property, "Status");
        assert_eq!(parsed.direction, SortDirection::Ascending);
        assert_eq!(parsed.direction.as_notion(), "ascending");

        let parsed = parse_sort("Status   ascending", &meta).unwrap().unwrap();
        assert_eq!(parsed.direction, SortDirection::Ascending);

        assert!(parse_sort("Status", &meta).is_err());
        assert!(parse_sort("Status sideways", &meta).is_err());
        assert!(parse_sort("Unknown asc", &meta).is_err());
        assert!(parse_sort("status desc", &meta).is_err(), "exact case required");
        assert!(parse_sort(" desc", &meta).is_err());
    }

    #[test]
    fn filter_dsl_maps_types_and_raw_json_filters() {
        let meta = meta();

        let filter = parse_filter("Name=foo", &meta).unwrap().unwrap();
        assert_eq!(
            filter,
            json!({ "property": "Name", "title": { "contains": "foo" } })
        );
        let filter = parse_filter("Notes=foo bar", &meta).unwrap().unwrap();
        assert_eq!(
            filter,
            json!({ "property": "Notes", "rich_text": { "contains": "foo bar" } })
        );
        let filter = parse_filter("Status=Done", &meta).unwrap().unwrap();
        assert_eq!(
            filter,
            json!({ "property": "Status", "status": { "equals": "Done" } })
        );
        let filter = parse_filter("Priority=High", &meta).unwrap().unwrap();
        assert_eq!(
            filter,
            json!({ "property": "Priority", "select": { "equals": "High" } })
        );
        let filter = parse_filter("Tags=urgent", &meta).unwrap().unwrap();
        assert_eq!(
            filter,
            json!({ "property": "Tags", "multi_select": { "contains": "urgent" } })
        );
        let filter = parse_filter("Date=2026-12-31", &meta).unwrap().unwrap();
        assert_eq!(
            filter,
            json!({ "property": "Date", "date": { "equals": "2026-12-31" } })
        );
        let filter = parse_filter("Points=3.5", &meta).unwrap().unwrap();
        assert_eq!(
            filter,
            json!({ "property": "Points", "number": { "equals": 3.5 } })
        );
        assert!(parse_filter("Points=abc", &meta).is_err());
        let filter = parse_filter("Done=true", &meta).unwrap().unwrap();
        assert_eq!(
            filter,
            json!({ "property": "Done", "checkbox": { "equals": true } })
        );
        let filter = parse_filter("Done=no", &meta).unwrap().unwrap();
        assert_eq!(
            filter,
            json!({ "property": "Done", "checkbox": { "equals": false } })
        );
        assert!(parse_filter("Done=maybe", &meta).is_err());
        let filter = parse_filter("Assignee=me", &meta).unwrap().unwrap();
        assert_eq!(
            filter,
            json!({ "property": "Assignee", "people": { "contains": "me" } })
        );
        let filter = parse_filter("Project=page-id", &meta).unwrap().unwrap();
        assert_eq!(
            filter,
            json!({ "property": "Project", "relation": { "contains": "page-id" } })
        );
        let filter = parse_filter("ID=42", &meta).unwrap().unwrap();
        assert_eq!(
            filter,
            json!({ "property": "ID", "unique_id": { "equals": 42 } })
        );
        assert!(parse_filter("ID=4.5", &meta).is_err());

        let unsupported = parse_filter("Formula=x", &meta).unwrap_err();
        assert!(unsupported.contains("not supported"));
        assert!(parse_filter("Missing=x", &meta).is_err());
        assert!(parse_filter("NoEquals", &meta).is_err());
        assert!(parse_filter("Status=", &meta).is_err());
        assert!(parse_filter("=Done", &meta).is_err());
        assert!(parse_filter("   ", &meta).unwrap().is_none());

        let raw = parse_filter(
            "  {\"and\":[{\"property\":\"Done\",\"checkbox\":{\"equals\":true}}]}  ",
            &meta,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            raw,
            json!({ "and": [ { "property": "Done", "checkbox": { "equals": true } } ] })
        );
        assert!(parse_filter("{not json", &meta).is_err());
        assert!(parse_filter("[1,2]", &meta).is_err());
        assert_eq!(
            parse_filter("{\"property\":\"Status\"}", &meta).unwrap(),
            Some(json!({ "property": "Status" }))
        );
        let huge = format!("{{\"x\":\"{}\"}}", "a".repeat(MAX_FILTER_JSON_BYTES));
        let error = parse_filter(&huge, &meta).unwrap_err();
        assert!(error.contains("too large"));
    }

    #[test]
    fn requested_properties_cover_title_template_columns_and_slots() {
        let meta = meta();
        let mut cfg = config("ds-1");
        assert_eq!(
            requested_properties(&cfg, &meta),
            vec!["Name", "Status", "Date"]
        );

        cfg.template = "{title} | {Priority} | {Unknown} | {Name}".to_string();
        assert_eq!(requested_properties(&cfg, &meta), vec!["Name", "Priority"]);

        cfg.template = String::new();
        cfg.columns = vec![
            "Notes".to_string(),
            "Status".to_string(),
            "Unknown".to_string(),
            "notes".to_string(),
        ];
        assert_eq!(
            requested_properties(&cfg, &meta),
            vec!["Name", "Notes", "Status"]
        );

        cfg.columns.clear();
        assert_eq!(
            requested_properties(&cfg, &meta),
            vec!["Name", "Status", "Date"]
        );

        // Standard {status} slot falls back to first status-typed property even when the
        // property is named differently; exact lowercase property name wins.
        let custom_meta = meta_with(vec![
            prop("Task", "title"),
            prop("State", "status"),
            prop("Due", "date"),
            prop("status", "rich_text"),
        ]);
        let mut custom_cfg = config("ds-1");
        assert_eq!(
            requested_properties(&custom_cfg, &custom_meta),
            vec!["Task", "status", "Due"]
        );
        let meta_no_lower_status = meta_with(vec![
            prop("Task", "title"),
            prop("State", "status"),
            prop("Due", "date"),
        ]);
        assert_eq!(
            requested_properties(&custom_cfg, &meta_no_lower_status),
            vec!["Task", "State", "Due"]
        );
        custom_cfg.template = "{title}".to_string();
        assert_eq!(
            requested_properties(&custom_cfg, &meta_no_lower_status),
            vec!["Task"]
        );
    }

    #[test]
    fn renders_default_template_columns_placeholders_and_truncation() {
        let meta = meta();
        let page = base_page();
        let mut cfg = config("ds-1");
        assert_eq!(render_row(&page, &meta, &cfg), "Fix tray In Progress 2026-12-30");

        cfg.template = "{title}  {Status}  {Notes}".to_string();
        assert_eq!(
            render_row(&page, &meta, &cfg),
            "Fix tray In Progress line one line two"
        );

        // Unknown/case-mismatched property placeholders are omitted; whitespace is collapsed.
        cfg.template = "  {Name}   {priority}  {Missing}  ".to_string();
        assert_eq!(render_row(&page, &meta, &cfg), "Fix tray");

        cfg.template = "A {priority} B".to_string();
        assert_eq!(render_row(&page, &meta, &cfg), "A B");

        // Empty template + columns: title first, listed columns in order, unknown skipped;
        // title dedupe compares resolved names case-insensitively.
        cfg.template = String::new();
        cfg.columns = vec![
            "Priority".to_string(),
            "Notes".to_string(),
            "name".to_string(),
            "Missing".to_string(),
        ];
        assert_eq!(
            render_row(&page, &meta, &cfg),
            "Fix tray High line one line two"
        );

        // Unterminated placeholder is rendered literally (shared template scanner).
        cfg.template = "x {unterminated".to_string();
        assert_eq!(render_row(&page, &meta, &cfg), "x {unterminated");

        // Both template and columns empty -> default template.
        cfg.template.clear();
        cfg.columns = Vec::new();
        assert_eq!(render_row(&page, &meta, &cfg), "Fix tray In Progress 2026-12-30");

        // Configured title property missing from metadata falls back to first title property.
        cfg.title_property = "MissingTitle".to_string();
        cfg.template = "{title}".to_string();
        assert_eq!(render_row(&page, &meta, &cfg), "Fix tray");

        // Long row truncates to 120 chars with an ellipsis at a char boundary.
        let long_page = page_from_value(json!({
            "object": "page",
            "id": "p-long",
            "properties": {
                "Name": { "type": "title", "title": [ { "plain_text": "x".repeat(150) } ] }
            }
        }));
        cfg.title_property = String::new();
        let rendered = render_row(&long_page, &meta, &cfg);
        assert_eq!(rendered.chars().count(), 120);
        assert!(rendered.ends_with('…'));

        // Unicode scalar truncation (no panic on multibyte chars).
        let unicode_page = page_from_value(json!({
            "object": "page",
            "id": "p-unicode",
            "properties": {
                "Name": { "type": "title", "title": [ { "plain_text": "é".repeat(130) } ] }
            }
        }));
        let rendered = render_row(&unicode_page, &meta, &cfg);
        assert_eq!(rendered.chars().count(), 120);
        assert!(rendered.ends_with('…'));

        // Unknown-only template falls back to the page title; no title -> "—".
        cfg.template = "{Missing}".to_string();
        assert_eq!(render_row(&page, &meta, &cfg), "Fix tray");
        let empty_page = page_from_value(json!({ "object": "page", "id": "p-empty", "properties": {} }));
        assert_eq!(render_row(&empty_page, &meta, &cfg), "—");
    }

    #[test]
    fn query_plan_builds_notion_body_sort_filter_and_filter_properties() {
        let meta = meta();
        let mut cfg = config("ds-1");
        let plan = build_query_plan(&cfg, &meta).unwrap();
        assert_eq!(plan.body, json!({ "page_size": 5 }));
        assert_eq!(plan.filter_properties, vec!["Name", "Status", "Date"]);

        cfg.limit = 10;
        cfg.sort = "Date desc".to_string();
        cfg.filter = "Status=Done".to_string();
        let plan = build_query_plan(&cfg, &meta).unwrap();
        assert_eq!(
            plan.body,
            json!({
                "page_size": 10,
                "sorts": [ { "property": "Date", "direction": "descending" } ],
                "filter": { "property": "Status", "status": { "equals": "Done" } }
            })
        );
        assert_eq!(plan.filter_properties, vec!["Name", "Status", "Date"]);

        cfg.filter = "{\"property\":\"Done\",\"checkbox\":{\"equals\":true}}".to_string();
        let plan = build_query_plan(&cfg, &meta).unwrap();
        assert_eq!(
            plan.body["filter"],
            json!({ "property": "Done", "checkbox": { "equals": true } })
        );

        cfg.filter = "Status=".to_string();
        assert!(build_query_plan(&cfg, &meta).is_err());
        cfg.filter = String::new();
        cfg.sort = "Missing asc".to_string();
        assert!(build_query_plan(&cfg, &meta).is_err());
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
        assert_eq!(section.items[0].text, "Fix tray In Progress 2026-12-30");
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

        // Template/columns/limit (query-affecting) changes reset too.
        let mut template_changed = cfg.clone();
        template_changed.template = "{title}!".to_string();
        assert_ne!(marker_config_fingerprint(&template_changed), fingerprint);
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
        assert_eq!(success.items[0].text, "Fix tray In Progress 2026-12-30");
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
