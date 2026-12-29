//! Notion — DevOsd WASM plugin (plugin model v2, host ABI 2.0.0).
//!
//! Packages implemented on this branch:
//! - OSD-64 + OSD-67: scaffold, manifest, token secret with Connect/Test validation
//!   (`GET /v1/users/me`), Notion API client and property flattening.
//! - OSD-65: database discovery via paginated `POST /v1/search` (data sources) cached in plugin
//!   memory and refreshed every 15 fetch cycles / on token change, plus a dynamic `selected_bases`
//!   multiselect in `settingsSchema`.
//! - OSD-66: dynamic per-base settings fields in `settingsSchema`, row templates / columns /
//!   title property / sort / filter / limit / refresh / section title, multi-section output
//!   (`sections`), per-base refresh scheduling using a virtual elapsed clock accumulated from
//!   `nextRefreshSeconds`, and in-memory caching of metadata and last successful pages.
//!
//! Pinned Notion API version: see [`api::NOTION_VERSION`] (`2026-12-01`). See README for the
//! 2025-09-03 data-source split implications and all settings keys/DSL examples.

mod api;
mod discovery;
mod flatten;
mod model;
mod tables;

#[cfg(test)]
mod test_support;

use api::{ApiError, HttpTransport, NOTION_VERSION, NotionClient};
use devosd::{
    Context, Item, LogLevel, PluginOutput, Result, Section, SettingField, Tone, View,
};
use model::UserMe;
use discovery::{
    DataSourceMeta, DiscoveredBase, MAX_DISCOVERY_PAGES, discover_bases, parse_data_source_meta,
    parse_query_pages,
};
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use tables::{
    BaseConfig, BaseSchedule, DEFAULT_REFRESH_SECONDS, MAX_SELECTED_BASES, SELECTED_BASES_KEY,
    TOKEN_SECRET_KEY, advance_elapsed_clamped, build_query_plan, build_settings_schema,
    config_fingerprint, error_section, fit_output_budget, is_base_due, next_refresh_seconds,
    parse_base_config, select_bases, stale_error_section, success_section, token_field,
};

pub use api::{
    ApiError as NotionApiError, HttpTransport as NotionHttpTransport, NotionClient as NotionApiClient,
    NOTION_BASE_URL, NOTION_VERSION as PINNED_NOTION_VERSION, USER_AGENT, map_http_error,
};
pub use discovery::{
    DataSourceMeta as NotionDataSourceMeta, DiscoveredBase as NotionDiscoveredBase, PropertyMeta,
    SearchPage, rich_text_plain,
};
pub use flatten::{
    EMPTY_DISPLAY, extract_relation_ids, flatten_properties, flatten_property,
    flatten_property_or_dash, flatten_property_with_relations, format_datetime,
};
pub use model::{Page, UserMe as NotionUser};
pub use tables::{
    BaseConfig as NotionBaseConfig, DEFAULT_TEMPLATE, DEFAULT_LIMIT, MAX_LIMIT, MAX_REFRESH_SECONDS,
    MAX_SELECTED_BASES as MAX_BASES, MIN_LIMIT, MIN_REFRESH_SECONDS, ROW_MAX_CHARS,
};

const REFRESH_SECONDS: u64 = DEFAULT_REFRESH_SECONDS;
/// Discovery cache refresh cadence in plugin fetch cycles (avoids `/v1/search` every 60 s).
const DISCOVERY_REFRESH_CYCLES: u32 = 15;

/// Cached outcome of the token validation call for the current worker lifetime.
#[derive(Debug, Clone)]
enum ConnectionState {
    Connected { user: UserMe },
    InvalidToken { status: u16, code: String },
}

#[derive(Debug, Clone)]
struct CachedConnection {
    token_fingerprint: u64,
    state: ConnectionState,
}

#[derive(Debug, Clone)]
struct DiscoveryCache {
    token_fingerprint: u64,
    entries: Vec<DiscoveredBase>,
    fetched_cycle: u32,
}

/// In-memory plugin state for the worker lifetime (static WASM memory; cleared on worker
/// restart and reset for token changes).
#[derive(Default)]
struct PluginState {
    token_fingerprint: Option<u64>,
    connection: Option<CachedConnection>,
    discovery: Option<DiscoveryCache>,
    metadata: HashMap<String, DataSourceMeta>,
    schedules: HashMap<String, BaseSchedule>,
    last_interval_seconds: u64,
    cycles: u32,
}

static PLUGIN_STATE: Mutex<Option<PluginState>> = Mutex::new(None);

fn with_plugin_state<R>(f: impl FnOnce(&mut PluginState) -> R) -> R {
    let mut guard = match PLUGIN_STATE.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let state = guard.get_or_insert_with(PluginState::default);
    f(state)
}

/// Non-cryptographic FNV-1a 64-bit fingerprint used only to detect token changes without
/// keeping the token in memory (not a security primitive; collision resistance is not needed
/// for this cache-key check because the token is re-read from the secret store each fetch).
fn token_fingerprint(token: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in token.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Whether discovery should call `/v1/search` again: no cache, token fingerprint change, or
/// `DISCOVERY_REFRESH_CYCLES` elapsed fetch cycles.
fn discovery_due(cache: Option<&DiscoveryCache>, fingerprint: u64, cycle: u32) -> bool {
    match cache {
        Some(cache) if cache.token_fingerprint == fingerprint => {
            cycle.saturating_sub(cache.fetched_cycle) >= DISCOVERY_REFRESH_CYCLES
        }
        _ => true,
    }
}

fn token_only_schema() -> Vec<SettingField> {
    vec![token_field()]
}

fn error_output(message: impl Into<String>, schema: Vec<SettingField>) -> PluginOutput {
    PluginOutput::new(View::from_error(message))
        .with_next_refresh_seconds(REFRESH_SECONDS)
        .with_settings_schema(schema)
}

fn invalid_token_output(status: u16, code: &str, schema: Vec<SettingField>) -> PluginOutput {
    let detail = if code.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}, {code}")
    };
    PluginOutput::new(View::from_error(format!(
        "Invalid Notion token ({detail}). Check the Notion Integration Token in plugin settings."
    )))
    .with_next_refresh_seconds(REFRESH_SECONDS)
    .with_settings_schema(schema)
}

fn connected_label(user: &UserMe) -> String {
    user.workspace_name
        .as_deref()
        .filter(|workspace| !workspace.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| user.display_name())
}

/// View returned when the token is valid but no bases are selected (or no data sources are
/// shared); the host renders it alongside the dynamic settings form.
fn connected_view(user: &UserMe, entries: &[DiscoveredBase]) -> View {
    let label = connected_label(user);
    let mut view = View::new().with_summary(format!("Notion connected — {label}"), Tone::Ok);
    if entries.is_empty() {
        view = view
            .with_item(
                Item::new("No Notion databases are shared with the integration yet.")
                    .id("notion-no-bases")
                    .label("DATABASES"),
            )
            .with_item(
                Item::new("Share a database with the connection in Notion (••• → Connections), then refresh.")
                    .id("notion-share-guide")
                    .label("NEXT"),
            );
    } else {
        let count = entries.len();
        view = view
            .with_item(
                Item::new(format!("{count} database(s) available to the integration."))
                    .id("notion-bases-available")
                    .label("DATABASES"),
            )
            .with_item(
                Item::new("Select databases in Plugins → Notion → Open settings to show Notion tables here.")
                    .id("notion-select-bases")
                    .label("NEXT"),
            );
    }
    view
}

fn load_metadata<T: HttpTransport>(
    client: &NotionClient<'_, T>,
    id: &str,
    state: &mut PluginState,
) -> std::result::Result<DataSourceMeta, String> {
    if let Some(meta) = state.metadata.get(id) {
        return Ok(meta.clone());
    }
    match client.retrieve_data_source(id) {
        Ok(value) => match parse_data_source_meta(id, &value) {
            Ok(meta) => {
                state.metadata.insert(id.to_string(), meta.clone());
                Ok(meta)
            }
            Err(error) => Err(format!("Could not load database properties: {error}")),
        },
        Err(error) => Err(format!("Could not load database properties: {error}")),
    }
}

fn discovered_title_for(entries: &[DiscoveredBase], id: &str) -> String {
    entries
        .iter()
        .find(|entry| entry.id == id)
        .map(|entry| entry.title.clone())
        .unwrap_or_default()
}

fn run_fetch_with<T: HttpTransport>(
    token: &str,
    ctx: &Context,
    transport: &T,
    state: &mut PluginState,
) -> PluginOutput {
    let preferred_options: Vec<String> = ctx
        .string_list(SELECTED_BASES_KEY)
        .into_iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect();
    let output = run_fetch_with_inner(token, ctx, transport, state);
    fit_output_budget(output, &preferred_options)
}

fn run_fetch_with_inner<T: HttpTransport>(
    token: &str,
    ctx: &Context,
    transport: &T,
    state: &mut PluginState,
) -> PluginOutput {
    let fingerprint = token_fingerprint(token);
    state.cycles = state.cycles.wrapping_add(1);

    if state.token_fingerprint != Some(fingerprint) {
        state.token_fingerprint = Some(fingerprint);
        state.connection = None;
        state.discovery = None;
        state.metadata.clear();
        state.schedules.clear();
        state.last_interval_seconds = 0;
    }

    // Advance the virtual clock by the interval we scheduled on the previous fetch, clamped per
    // base to its refresh interval to bound distortion from immediate host refreshes.
    let elapsed_step = state.last_interval_seconds;
    if elapsed_step > 0 {
        for schedule in state.schedules.values_mut() {
            advance_elapsed_clamped(schedule, elapsed_step);
        }
    }

    let client = NotionClient::new(token, transport);

    // Connect/Test validation, cached per worker lifetime and keyed by token fingerprint.
    let cached_connection = state
        .connection
        .clone()
        .filter(|cached| cached.token_fingerprint == fingerprint);
    let user = match cached_connection {
        Some(cached) => match cached.state {
            ConnectionState::Connected { user } => user,
            ConnectionState::InvalidToken { status, code } => {
                let output = invalid_token_output(status, &code, token_only_schema());
                state.last_interval_seconds = REFRESH_SECONDS;
                return output;
            }
        },
        None => match client.get_self() {
            Ok(user) => {
                ctx.log(
                    LogLevel::Info,
                    &format!(
                        "Notion connection validated (api={NOTION_VERSION}, type={}, workspace={})",
                        if user.user_type.is_empty() {
                            "unknown"
                        } else {
                            user.user_type.as_str()
                        },
                        user.workspace_name.as_deref().unwrap_or("unknown")
                    ),
                );
                state.connection = Some(CachedConnection {
                    token_fingerprint: fingerprint,
                    state: ConnectionState::Connected { user: user.clone() },
                });
                user
            }
            Err(ApiError::Auth {
                status,
                code,
                message,
            }) => {
                ctx.log(
                    LogLevel::Warn,
                    &format!("Notion rejected the token: HTTP {status} {code}: {message}"),
                );
                let code = if code.is_empty() {
                    "unauthorized".to_string()
                } else {
                    code
                };
                state.connection = Some(CachedConnection {
                    token_fingerprint: fingerprint,
                    state: ConnectionState::InvalidToken {
                        status,
                        code: code.clone(),
                    },
                });
                let output = invalid_token_output(status, &code, token_only_schema());
                state.last_interval_seconds = REFRESH_SECONDS;
                return output;
            }
            Err(other) => {
                ctx.log(
                    LogLevel::Warn,
                    &format!("Notion token validation failed: {other}"),
                );
                let output = error_output(
                    format!("Could not reach Notion: {other}"),
                    token_only_schema(),
                );
                state.last_interval_seconds = REFRESH_SECONDS;
                return output;
            }
        },
    };

    let raw_selected = ctx.string_list(SELECTED_BASES_KEY);
    let (selected, ignored) = select_bases(&raw_selected, MAX_SELECTED_BASES);
    if ignored > 0 {
        ctx.log(
            LogLevel::Warn,
            &format!(
                "Notion: {ignored} selected base(s) exceed the limit of {MAX_SELECTED_BASES}; extra selections are ignored"
            ),
        );
    }
    let selected_ids: BTreeSet<String> = selected.iter().map(|base| base.id.clone()).collect();

    // Discovery (cached 15 fetch cycles; refresh on token change / worker restart).
    if discovery_due(state.discovery.as_ref(), fingerprint, state.cycles) {
        match discover_bases(&client, MAX_DISCOVERY_PAGES) {
            Ok(mut outcome) => {
                ctx.log(
                    LogLevel::Info,
                    &format!(
                        "Notion discovery: {} data source(s) from {} search page(s){}",
                        outcome.entries.len(),
                        outcome.pages_fetched,
                        if outcome.truncated { " (page cap reached)" } else { "" }
                    ),
                );
                // Keep full property metadata only for currently selected bases; discovery
                // cache entries stay small (id/title/url/object).
                for entry in &mut outcome.entries {
                    if selected_ids.contains(&entry.id) {
                        if let Some(meta) = entry.meta.take() {
                            state.metadata.insert(entry.id.clone(), meta);
                        }
                    } else {
                        entry.meta = None;
                    }
                }
                state.discovery = Some(DiscoveryCache {
                    token_fingerprint: fingerprint,
                    entries: outcome.entries,
                    fetched_cycle: state.cycles,
                });
            }
            Err(error) => {
                ctx.log(
                    LogLevel::Warn,
                    &format!("Notion discovery failed: {error}"),
                );
                let has_cache = state
                    .discovery
                    .as_ref()
                    .is_some_and(|cache| cache.token_fingerprint == fingerprint);
                if has_cache {
                    if let Some(cache) = state.discovery.as_mut() {
                        cache.fetched_cycle = state.cycles;
                    }
                } else {
                    if error.status() == Some(401) {
                        let code = match &error {
                            ApiError::Auth { code, .. } if !code.is_empty() => code.clone(),
                            _ => "unauthorized".to_string(),
                        };
                        state.connection = Some(CachedConnection {
                            token_fingerprint: fingerprint,
                            state: ConnectionState::InvalidToken {
                                status: 401,
                                code: code.clone(),
                            },
                        });
                        let output = invalid_token_output(401, &code, token_only_schema());
                        state.last_interval_seconds = REFRESH_SECONDS;
                        return output;
                    }
                    let output = error_output(
                        format!("Could not list Notion databases: {error}"),
                        token_only_schema(),
                    );
                    state.last_interval_seconds = REFRESH_SECONDS;
                    return output;
                }
            }
        }
    }
    let entries = state
        .discovery
        .as_ref()
        .map(|cache| cache.entries.clone())
        .unwrap_or_default();

    // Drop cached query state and metadata for bases that are no longer selected.
    state.schedules.retain(|id, _| selected_ids.contains(id));
    state.metadata.retain(|id, _| selected_ids.contains(id));

    if selected.is_empty() {
        let schema = build_settings_schema(&entries, &[], &state.metadata);
        let view = connected_view(&user, &entries);
        state.last_interval_seconds = REFRESH_SECONDS;
        return PluginOutput::new(view)
            .with_next_refresh_seconds(REFRESH_SECONDS)
            .with_settings_schema(schema);
    }

    let mut configs: Vec<BaseConfig> = Vec::with_capacity(selected.len());
    let mut sections: Vec<Section> = Vec::with_capacity(selected.len());

    for base in &selected {
        let discovered_title = discovered_title_for(&entries, &base.id);
        let config = parse_base_config(ctx, base);
        let fingerprint_for_base = config_fingerprint(&config);
        let existing_schedule = state.schedules.get(&base.id).cloned();
        let due = is_base_due(existing_schedule.as_ref(), &config);
        configs.push(config.clone());

        if !due {
            // Invariant: `is_base_due(None)` is true, so a non-due base always has a schedule.
            let schedule =
                existing_schedule.expect("non-due base always has schedule state");
            let section = match state.metadata.get(&base.id).cloned() {
                Some(meta) => match (&schedule.last_error, &schedule.last_pages) {
                    (Some(message), Some(pages)) => stale_error_section(
                        &config,
                        &meta,
                        pages,
                        &discovered_title,
                        message,
                    ),
                    (Some(message), None) => {
                        error_section(&config, &discovered_title, Some(&meta), message.clone())
                    }
                    (None, Some(pages)) => {
                        success_section(&config, &meta, pages, &discovered_title)
                    }
                    (None, None) => {
                        debug_assert!(
                            false,
                            "non-due base must have cached rows or a cached error"
                        );
                        error_section(
                            &config,
                            &discovered_title,
                            Some(&meta),
                            "No cached Notion rows are available yet.",
                        )
                    }
                },
                None => {
                    let message = schedule
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "Notion database metadata is not available.".to_string());
                    error_section(&config, &discovered_title, None, message)
                }
            };
            let mut updated_schedule = schedule;
            updated_schedule.refresh_seconds = config.refresh_seconds;
            state.schedules.insert(base.id.clone(), updated_schedule);
            sections.push(section);
            continue;
        }

        let mut schedule = existing_schedule.unwrap_or_default();
        schedule.fetched_once = true;
        schedule.elapsed_seconds = 0;
        schedule.config_fingerprint = fingerprint_for_base;
        schedule.has_config_fingerprint = true;
        schedule.refresh_seconds = config.refresh_seconds;

        let meta_result = match state.metadata.get(&base.id).cloned() {
            Some(meta) => Ok(meta),
            None => load_metadata(&client, &base.id, state),
        };

        let section = match meta_result {
            Err(message) => {
                ctx.log(
                    LogLevel::Warn,
                    &format!("Notion base {}: {message}", base.id),
                );
                schedule.last_error = Some(message.clone());
                error_section(&config, &discovered_title, None, message)
            }
            Ok(meta) => match build_query_plan(&config, &meta) {
                Err(message) => {
                    ctx.log(
                        LogLevel::Warn,
                        &format!("Notion base {}: {message}", base.id),
                    );
                    schedule.last_error = Some(message.clone());
                    match &schedule.last_pages {
                        Some(pages) => stale_error_section(
                            &config,
                            &meta,
                            pages,
                            &discovered_title,
                            &message,
                        ),
                        None => error_section(
                            &config,
                            &discovered_title,
                            Some(&meta),
                            message,
                        ),
                    }
                }
                Ok(plan) => {
                    let params: Vec<(&str, &str)> = plan
                        .filter_properties
                        .iter()
                        .map(|name| ("filter_properties", name.as_str()))
                        .collect();
                    match client.query_data_source_with_params(&base.id, &plan.body, &params) {
                        Ok(value) => match parse_query_pages(&value) {
                            Ok(mut pages) => {
                                pages.truncate(config.limit as usize);
                                let section =
                                    success_section(&config, &meta, &pages, &discovered_title);
                                schedule.last_error = None;
                                schedule.last_pages = Some(pages);
                                section
                            }
                            Err(error) => {
                                let message =
                                    format!("Could not query Notion data source: {error}");
                                ctx.log(
                                    LogLevel::Warn,
                                    &format!("Notion base {}: {message}", base.id),
                                );
                                schedule.last_error = Some(message.clone());
                                match &schedule.last_pages {
                                    Some(pages) => stale_error_section(
                                        &config,
                                        &meta,
                                        pages,
                                        &discovered_title,
                                        &message,
                                    ),
                                    None => error_section(
                                        &config,
                                        &discovered_title,
                                        Some(&meta),
                                        message,
                                    ),
                                }
                            }
                        },
                        Err(error) => {
                            let message = format!("Could not query Notion data source: {error}");
                            ctx.log(
                                LogLevel::Warn,
                                &format!("Notion base {}: {message}", base.id),
                            );
                            schedule.last_error = Some(message.clone());
                            match &schedule.last_pages {
                                Some(pages) => stale_error_section(
                                    &config,
                                    &meta,
                                    pages,
                                    &discovered_title,
                                    &message,
                                ),
                                None => error_section(
                                    &config,
                                    &discovered_title,
                                    Some(&meta),
                                    message,
                                ),
                            }
                        }
                    }
                }
            },
        };

        state.schedules.insert(base.id.clone(), schedule);
        sections.push(section);
    }

    let schema = build_settings_schema(&entries, &selected, &state.metadata);
    let next_seconds = next_refresh_seconds(configs.iter(), &state.schedules);
    state.last_interval_seconds = next_seconds;

    PluginOutput::from_sections(sections)
        .with_next_refresh_seconds(next_seconds)
        .with_settings_schema(schema)
}

#[devosd::plugin(
    id = "notion",
    name = "Notion",
    description = "Notion integration for DevOsd: validates your Internal Integration Token, discovers Notion databases, and renders selected databases as OSD tables.",
    author = "milanpasic92",
    license = "MIT",
    homepage = "https://github.com/milanpasic92/dev-osd-plugin-notion",
    api_version = "^2.0.0",
    section(title = "Notion", max_rows = 12),
    http = ["api.notion.com"],
    settings = [
        secret(
            key = "notion_token",
            label = "Notion Integration Token",
            required = true,
            description = "Stored in Windows Credential Manager (never in config.json or logs). Databases and pages must be shared with the integration (Notion page menu -> Connections -> Connect to).",
            placeholder = "ntn_...",
        ),
    ],
)]
fn fetch(ctx: &Context) -> Result<PluginOutput> {
    let Some(token) = ctx
        .secret_get(TOKEN_SECRET_KEY)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    else {
        return Ok(error_output(
            "Notion token is not configured. Set the Notion Integration Token in plugin settings.",
            token_only_schema(),
        ));
    };

    Ok(with_plugin_state(|state| {
        run_fetch_with(&token, ctx, ctx, state)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::{HOST_OUTPUT_LIMIT_BYTES, OUTPUT_BUDGET_BYTES, base_field_key};
    use crate::test_support::{MockReply, ScriptedTransport, request_json};
    use serde_json::{Map, Value, json};

    fn context(settings: Value) -> Context {
        Context::from_input_json(&format!("{{\"settings\":{settings}}}")).expect("valid input")
    }

    fn bot_user() -> UserMe {
        UserMe {
            id: "16f3e1c2-9b6a-4f5e-8f1a-7c2d3e4f5a6b".to_string(),
            name: "DevOsd Integration".to_string(),
            user_type: "bot".to_string(),
            workspace_name: Some("Acme Workspace".to_string()),
            workspace_id: Some("ws-1".to_string()),
            owner_name: None,
        }
    }

    fn bot_user_json() -> Value {
        json!({
            "object": "user",
            "id": "16f3e1c2-9b6a-4f5e-8f1a-7c2d3e4f5a6b",
            "name": "DevOsd Integration",
            "type": "bot",
            "bot": {
                "owner": { "type": "workspace", "workspace": true },
                "workspace_id": "ws-1",
                "workspace_name": "Acme Workspace"
            }
        })
    }

    fn users_me_ok() -> MockReply {
        MockReply::Json(200, bot_user_json())
    }

    fn ds_entry(id: &str, title: &str, with_properties: bool) -> Value {
        let mut entry = json!({
            "object": "data_source",
            "id": id,
            "title": [ { "plain_text": title } ],
            "url": format!("https://www.notion.so/{id}")
        });
        if with_properties {
            entry["properties"] = json!({
                "Name": { "type": "title", "title": {} },
                "Status": { "type": "status", "status": { "options": [ { "name": "Todo" }, { "name": "Done" } ] } },
                "Date": { "type": "date", "date": {} }
            });
        }
        entry
    }

    fn search_ok(entries: Vec<Value>) -> MockReply {
        MockReply::Json(
            200,
            json!({
                "object": "list",
                "has_more": false,
                "next_cursor": null,
                "results": entries
            }),
        )
    }

    fn page_json(id: &str, title: &str, status: Option<&str>, date: Option<&str>) -> Value {
        let mut properties = Map::new();
        properties.insert(
            "Name".to_string(),
            json!({ "type": "title", "title": [ { "plain_text": title } ] }),
        );
        if let Some(status) = status {
            properties.insert(
                "Status".to_string(),
                json!({ "type": "status", "status": { "name": status } }),
            );
        }
        if let Some(date) = date {
            properties.insert(
                "Date".to_string(),
                json!({ "type": "date", "date": { "start": date, "end": null, "time_zone": null } }),
            );
        }
        json!({
            "object": "page",
            "id": id,
            "properties": Value::Object(properties)
        })
    }

    fn query_ok(pages: Vec<Value>) -> MockReply {
        MockReply::Json(
            200,
            json!({
                "object": "list",
                "results": pages
            }),
        )
    }

    fn output_json(output: &PluginOutput) -> Value {
        serde_json::from_str(&output.to_json(12)).expect("valid output json")
    }

    #[test]
    fn manifest_embeds_required_metadata_and_single_secret_setting() {
        let manifest: Value = serde_json::from_str(DEVOSD_MANIFEST_JSON).unwrap();
        assert_eq!(manifest["id"], "notion");
        assert_eq!(manifest["name"], "Notion");
        assert_eq!(manifest["version"], "0.1.0");
        assert_eq!(manifest["apiVersion"], "^2.0.0");
        assert_eq!(manifest["runtime"], "wasm");
        assert_eq!(manifest["entry"], "plugin.wasm");
        assert_eq!(manifest["author"], "milanpasic92");
        assert_eq!(manifest["license"], "MIT");
        assert_eq!(
            manifest["homepage"],
            "https://github.com/milanpasic92/dev-osd-plugin-notion"
        );
        assert_eq!(manifest["capabilities"]["http"], serde_json::json!(["api.notion.com"]));
        assert_eq!(
            manifest["capabilities"]["secrets"],
            serde_json::json!(["notion_token"])
        );
        assert_eq!(manifest["section"]["title"], "Notion");
        assert_eq!(manifest["section"]["maxRows"], 12);

        let settings = manifest["settings"].as_array().unwrap();
        assert_eq!(settings.len(), 1);
        let token = &settings[0];
        assert_eq!(token["key"], "notion_token");
        assert_eq!(token["label"], "Notion Integration Token");
        assert_eq!(token["type"], "secret");
        assert_eq!(token["required"], true);
        assert_eq!(token["placeholder"], "ntn_...");
        assert!(token.get("default").is_none());
        let description = token["description"].as_str().unwrap();
        assert!(description.contains("Credential Manager"));
        assert!(description.contains("shared with the integration"));
    }

    #[test]
    fn missing_token_returns_configuration_error_view_with_token_schema() {
        let output = fetch(&Context::default()).unwrap();
        let error = output.view.as_ref().unwrap().error.clone().expect("error view expected");
        assert!(error.contains("Notion token is not configured"));
        assert_eq!(output.next_refresh_seconds, Some(60));
        let schema = output
            .settings_schema
            .as_ref()
            .expect("token schema expected");
        assert_eq!(schema.len(), 1);
        assert_eq!(schema[0].key, "notion_token");
        assert_eq!(schema[0].ty, devosd::SettingType::Secret);
        schema[0].validate().unwrap();
        let value = output_json(&output);
        assert!(value["view"]["error"].as_str().unwrap().contains("not configured"));
        assert_eq!(value["settingsSchema"][0]["key"], "notion_token");
    }

    #[test]
    fn invalid_token_output_is_clear_error_not_crash() {
        let output = invalid_token_output(401, "unauthorized", token_only_schema());
        let error = output
            .view
            .as_ref()
            .unwrap()
            .error
            .clone()
            .unwrap();
        assert!(error.starts_with("Invalid Notion token"));
        assert!(error.contains("HTTP 401"));
        assert!(error.contains("unauthorized"));
        assert_eq!(output.settings_schema.as_ref().unwrap().len(), 1);
        let value = output_json(&output);
        assert_eq!(value["settingsSchema"][0]["type"], "secret");
        assert_eq!(value["settingsSchema"][0]["required"], true);

        let without_code = invalid_token_output(403, "", token_only_schema());
        let error = without_code.view.unwrap().error.unwrap();
        assert!(error.starts_with("Invalid Notion token"));
        assert!(error.contains("HTTP 403"));
    }

    #[test]
    fn connected_view_guides_selection_and_empty_discovery() {
        let user = bot_user();
        let with_entries = connected_view(&user, &[NotionDiscoveredBase {
            id: "ds-1".to_string(),
            title: "Tasks".to_string(),
            ..Default::default()
        }]);
        assert_eq!(with_entries.error, None);
        assert_eq!(
            with_entries.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("Notion connected — Acme Workspace")
        );
        assert_eq!(
            with_entries.summary.as_ref().map(|summary| summary.tone),
            Some(Tone::Ok)
        );
        let ids: Vec<&str> = with_entries
            .items
            .iter()
            .map(|item| item.id.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(ids, vec!["notion-bases-available", "notion-select-bases"]);
        assert!(with_entries.items[1]
            .text
            .contains("Select databases in Plugins → Notion → Open settings"));

        let empty = connected_view(&user, &[]);
        let ids: Vec<&str> = empty
            .items
            .iter()
            .map(|item| item.id.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(ids, vec!["notion-no-bases", "notion-share-guide"]);
        assert!(empty.items[0].text.contains("No Notion databases are shared"));

        let mut no_workspace = bot_user();
        no_workspace.workspace_name = None;
        let view = connected_view(&no_workspace, &[]);
        assert_eq!(
            view.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("Notion connected — DevOsd Integration")
        );
    }

    #[test]
    fn token_fingerprint_detects_changes_without_storing_token() {
        let a = token_fingerprint("ntn_secret_one");
        let b = token_fingerprint("ntn_secret_two");
        assert_ne!(a, b);
        assert_eq!(a, token_fingerprint("ntn_secret_one"));
        assert_ne!(a, 0);
    }

    #[test]
    fn connection_cache_roundtrip_and_fingerprint_matching() {
        let mut state = PluginState::default();
        state.connection = Some(CachedConnection {
            token_fingerprint: 42,
            state: ConnectionState::Connected { user: bot_user() },
        });
        let cached = state.connection.clone().expect("cache entry expected");
        assert_eq!(cached.token_fingerprint, 42);
        match cached.state {
            ConnectionState::Connected { user } => assert_eq!(user.id, bot_user().id),
            other => panic!("unexpected cache state: {other:?}"),
        }
        state.connection = Some(CachedConnection {
            token_fingerprint: 42,
            state: ConnectionState::InvalidToken {
                status: 401,
                code: "unauthorized".to_string(),
            },
        });
        let cached = state.connection.unwrap();
        assert!(matches!(
            cached.state,
            ConnectionState::InvalidToken { status: 401, .. }
        ));
    }

    #[test]
    fn discovery_due_cadence_and_fingerprint_checks() {
        assert!(discovery_due(None, 7, 1));
        let cache = DiscoveryCache {
            token_fingerprint: 7,
            entries: Vec::new(),
            fetched_cycle: 10,
        };
        assert!(!discovery_due(Some(&cache), 7, 10));
        assert!(!discovery_due(Some(&cache), 7, 24));
        assert!(discovery_due(Some(&cache), 7, 25));
        assert!(discovery_due(Some(&cache), 8, 11));
        assert!(discovery_due(None, 7, u32::MAX));
    }

    #[test]
    fn invalid_token_flow_caches_and_returns_token_schema() {
        let mut state = PluginState::default();
        let ctx = context(json!({}));
        let transport = ScriptedTransport::new(vec![MockReply::Json(
            401,
            json!({
                "object": "error",
                "status": 401,
                "code": "unauthorized",
                "message": "API token is invalid."
            }),
        )]);
        let output = run_fetch_with("bad-token", &ctx, &transport, &mut state);
        let error = output.view.as_ref().unwrap().error.as_deref().unwrap();
        assert!(error.starts_with("Invalid Notion token"));
        assert!(error.contains("unauthorized"));
        assert_eq!(output.next_refresh_seconds, Some(60));
        assert_eq!(output.settings_schema.as_ref().unwrap().len(), 1);
        assert_eq!(output.settings_schema.as_ref().unwrap()[0].key, "notion_token");
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].url, "https://api.notion.com/v1/users/me");
        assert_eq!(
            requests[0]
                .headers
                .iter()
                .find(|(name, _)| name == "Notion-Version")
                .map(|(_, value)| value.as_str()),
            Some(PINNED_NOTION_VERSION)
        );

        // Second fetch uses cached invalid-token state and makes no HTTP request.
        let no_network = ScriptedTransport::new(Vec::new());
        let output = run_fetch_with("bad-token", &ctx, &no_network, &mut state);
        assert!(output.view.as_ref().unwrap().error.as_deref().unwrap().contains("Invalid Notion token"));
        assert!(no_network.requests().is_empty());
    }

    #[test]
    fn connected_no_bases_returns_view_and_dynamic_selection_schema() {
        let mut state = PluginState::default();
        let ctx = context(json!({}));
        let transport = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", false)]),
        ]);
        let output = run_fetch_with("token", &ctx, &transport, &mut state);
        let view = output.view.as_ref().expect("view output expected");
        assert!(view.error.is_none());
        assert_eq!(
            view.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("Notion connected — Acme Workspace")
        );
        assert!(output.sections.is_none());
        assert_eq!(output.next_refresh_seconds, Some(60));

        let schema = output.settings_schema.as_ref().unwrap();
        assert_eq!(schema.len(), 2);
        assert_eq!(schema[0].key, "notion_token");
        assert_eq!(schema[1].key, "selected_bases");
        assert_eq!(schema[1].ty, devosd::SettingType::Multiselect);
        let options = schema[1].options.as_ref().unwrap();
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].value, "ds-1");
        assert_eq!(options[0].label, "Tasks");
        for field in schema {
            field.validate().unwrap();
        }

        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].url, "https://api.notion.com/v1/search");
        let body = request_json(&requests[1]);
        assert_eq!(
            body["filter"],
            json!({ "property": "object", "value": "data_source" })
        );
        assert_eq!(body["page_size"], 100);
        assert!(body.get("start_cursor").is_none());

        let value = output_json(&output);
        assert!(value["view"].get("error").is_none());
        assert_eq!(value["settingsSchema"].as_array().unwrap().len(), 2);
        assert_eq!(value["settingsSchema"][1]["options"][0]["value"], "ds-1");
    }

    #[test]
    fn connected_empty_discovery_omits_selected_bases_field() {
        let mut state = PluginState::default();
        let ctx = context(json!({}));
        let transport = ScriptedTransport::new(vec![users_me_ok(), search_ok(Vec::new())]);
        let output = run_fetch_with("token", &ctx, &transport, &mut state);
        let view = output.view.as_ref().expect("view expected");
        assert!(view.error.is_none());
        assert!(view.items[0].text.contains("No Notion databases are shared"));
        let schema = output.settings_schema.as_ref().unwrap();
        assert_eq!(schema.len(), 1);
        assert_eq!(schema[0].key, "notion_token");
        schema[0].validate().unwrap();
        let value = output_json(&output);
        assert_eq!(value["settingsSchema"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn renders_selected_bases_as_ordered_sections_with_dynamic_schema() {
        let mut state = PluginState::default();
        let ctx = context(json!({ "selected_bases": ["ds-1", "ds-2"] }));
        let transport = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![
                ds_entry("ds-2", "Projects", true),
                ds_entry("ds-1", "Tasks", true),
            ]),
            query_ok(vec![page_json("page-1", "Fix tray", Some("In Progress"), Some("2026-12-30"))]),
            query_ok(vec![page_json("page-2", "Ship it", None, Some("2027-01-01"))]),
        ]);
        let output = run_fetch_with("token", &ctx, &transport, &mut state);
        assert!(output.view.is_none());
        let sections = output.sections.as_ref().unwrap();
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].id.as_deref(), Some("base-ds-1"));
        assert_eq!(sections[0].title, "Tasks");
        assert_eq!(sections[0].max_rows, Some(5));
        assert!(sections[0].error.is_none());
        assert_eq!(sections[0].items.len(), 1);
        assert_eq!(sections[0].items[0].id.as_deref(), Some("page-1"));
        assert_eq!(
            sections[0].items[0].text,
            "Fix tray In Progress 2026-12-30"
        );
        assert_eq!(
            sections[0].summary.as_ref().map(|summary| summary.text.as_str()),
            Some("1 row")
        );
        assert_eq!(sections[1].id.as_deref(), Some("base-ds-2"));
        assert_eq!(sections[1].title, "Projects");
        assert_eq!(sections[1].items[0].id.as_deref(), Some("page-2"));
        assert_eq!(sections[1].items[0].text, "Ship it 2027-01-01");
        assert_eq!(output.next_refresh_seconds, Some(60));

        let schema = output.settings_schema.as_ref().unwrap();
        assert_eq!(schema.len(), 2 + 16);
        for field in schema {
            field.validate().unwrap();
        }
        let selection = &schema[1];
        let option_values: Vec<&str> = selection
            .options
            .as_ref()
            .unwrap()
            .iter()
            .map(|option| option.value.as_str())
            .collect();
        assert_eq!(option_values, vec!["ds-2", "ds-1"], "discovery options sorted");
        assert!(schema
            .iter()
            .any(|field| field.key == base_field_key("ds-1", "template")));
        assert!(schema
            .iter()
            .any(|field| field.key == base_field_key("ds-2", "section")));

        let requests = transport.requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[2].method, "POST");
        assert_eq!(requests[2].url.split('?').next(), Some("https://api.notion.com/v1/data_sources/ds-1/query"));
        assert!(requests[2].url.contains("filter_properties=Name"));
        assert!(requests[2].url.contains("filter_properties=Status"));
        assert!(requests[2].url.contains("filter_properties=Date"));
        assert_eq!(request_json(&requests[2])["page_size"], 5);
        assert!(requests[2].body.as_deref().unwrap().find("\"sorts\"").is_none());
        assert!(requests[2].body.as_deref().unwrap().find("\"filter\"").is_none());
        assert_eq!(requests[3].url.split('?').next(), Some("https://api.notion.com/v1/data_sources/ds-2/query"));

        let value = output_json(&output);
        assert!(value.get("view").is_none());
        assert!(value["sections"].as_array().is_some());
        assert_eq!(value["sections"][0]["id"], "base-ds-1");
        assert_eq!(value["sections"][1]["title"], "Projects");
        assert_eq!(value["settingsSchema"].as_array().unwrap().len(), 18);
        assert_eq!(value["nextRefreshSeconds"], 60);
    }

    #[test]
    fn one_base_error_does_not_break_other_sections() {
        let mut state = PluginState::default();
        let ctx = context(json!({ "selected_bases": ["ds-1", "ds-2"] }));
        let transport = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![
                ds_entry("ds-1", "Tasks", true),
                ds_entry("ds-2", "Projects", true),
            ]),
            query_ok(vec![page_json("page-1", "Fix tray", Some("Done"), None)]),
            MockReply::Json(
                404,
                json!({
                    "object": "error",
                    "status": 404,
                    "code": "object_not_found",
                    "message": "Could not find data_source with ID: ds-2."
                }),
            ),
        ]);
        let output = run_fetch_with("token", &ctx, &transport, &mut state);
        let sections = output.sections.as_ref().unwrap();
        assert_eq!(sections.len(), 2);
        assert!(sections[0].error.is_none());
        assert_eq!(sections[0].items.len(), 1);
        let error = sections[1].error.as_deref().unwrap();
        assert!(error.contains("HTTP 404"));
        assert!(error.contains("object_not_found"));
        assert!(sections[1].items.is_empty());
        assert_eq!(sections[1].id.as_deref(), Some("base-ds-2"));
        for field in output.settings_schema.as_ref().unwrap() {
            field.validate().unwrap();
        }
        let value = output_json(&output);
        assert!(value.get("view").is_none());
        assert!(value["sections"][1]["error"].is_string());
        assert_eq!(output.next_refresh_seconds, Some(60));
    }

    #[test]
    fn per_base_refresh_uses_virtual_clock_and_cached_pages() {
        let base_two_refresh = base_field_key("ds-2", "refresh");
        let settings = json!({
            "selected_bases": ["ds-1", "ds-2"],
            base_two_refresh: 300
        });
        let mut state = PluginState::default();
        let ctx = context(settings.clone());
        let first = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![
                ds_entry("ds-1", "Tasks", true),
                ds_entry("ds-2", "Projects", true),
            ]),
            query_ok(vec![page_json("p1", "Task A", None, None)]),
            query_ok(vec![page_json("p2", "Task B", None, None)]),
        ]);
        let output = run_fetch_with("token", &ctx, &first, &mut state);
        assert_eq!(output.next_refresh_seconds, Some(60));
        assert_eq!(first.requests().len(), 4);
        assert_eq!(state.schedules.get("ds-1").unwrap().refresh_seconds, 60);
        assert_eq!(state.schedules.get("ds-2").unwrap().refresh_seconds, 300);

        // After 60 virtual seconds only ds-1 (refresh 60) is due; ds-2 renders cached pages.
        let second = ScriptedTransport::new(vec![query_ok(vec![page_json(
            "p1",
            "Task A2",
            None,
            None,
        )])]);
        let output = run_fetch_with("token", &ctx, &second, &mut state);
        let requests = second.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].url.split('?').next(),
            Some("https://api.notion.com/v1/data_sources/ds-1/query")
        );
        let sections = output.sections.as_ref().unwrap();
        assert_eq!(sections[0].items[0].text, "Task A2");
        assert_eq!(sections[1].items[0].text, "Task B");
        assert_eq!(output.next_refresh_seconds, Some(60));
    }

    #[test]
    fn settings_change_forces_base_query_immediately() {
        let base_two_refresh = base_field_key("ds-2", "refresh");
        let base_two_template = base_field_key("ds-2", "template");
        let mut state = PluginState::default();
        let first_ctx = context(json!({
            "selected_bases": ["ds-1", "ds-2"],
            base_two_refresh.clone(): 300
        }));
        let first = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![
                ds_entry("ds-1", "Tasks", true),
                ds_entry("ds-2", "Projects", true),
            ]),
            query_ok(vec![page_json("p1", "A", None, None)]),
            query_ok(vec![page_json("p2", "Old B", None, None)]),
        ]);
        let _ = run_fetch_with("token", &first_ctx, &first, &mut state);

        let changed_ctx = context(json!({
            "selected_bases": ["ds-1", "ds-2"],
            base_two_refresh.clone(): 300,
            base_two_template: "{title}: {Status}"
        }));
        let second = ScriptedTransport::new(vec![
            query_ok(vec![page_json("p1", "A2", None, None)]),
            query_ok(vec![page_json("p2", "New B", Some("Done"), None)]),
        ]);
        let output = run_fetch_with("token", &changed_ctx, &second, &mut state);
        let requests = second.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].url.split('?').next(),
            Some("https://api.notion.com/v1/data_sources/ds-1/query")
        );
        assert_eq!(
            requests[1].url.split('?').next(),
            Some("https://api.notion.com/v1/data_sources/ds-2/query")
        );
        let sections = output.sections.as_ref().unwrap();
        assert_eq!(sections[0].items[0].text, "A2");
        assert_eq!(sections[1].items[0].text, "New B: Done");
    }

    #[test]
    fn query_body_sends_sort_filter_limit_and_filter_properties() {
        let settings = json!({
            "selected_bases": ["ds-1"],
            base_field_key("ds-1", "limit"): 7,
            base_field_key("ds-1", "sort"): "Date desc",
            base_field_key("ds-1", "filter"): "Status=Done"
        });
        let mut state = PluginState::default();
        let ctx = context(settings);
        let transport = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", true)]),
            query_ok(vec![]),
        ]);
        let output = run_fetch_with("token", &ctx, &transport, &mut state);
        let requests = transport.requests();
        assert_eq!(requests.len(), 3);
        let body = request_json(&requests[2]);
        assert_eq!(
            body,
            json!({
                "page_size": 7,
                "sorts": [ { "property": "Date", "direction": "descending" } ],
                "filter": { "property": "Status", "status": { "equals": "Done" } }
            })
        );
        assert!(requests[2].url.contains("filter_properties=Name"));
        assert!(requests[2].url.contains("filter_properties=Status"));
        assert!(requests[2].url.contains("filter_properties=Date"));
        let sections = output.sections.as_ref().unwrap();
        assert_eq!(sections[0].max_rows, Some(7));
        assert_eq!(sections[0].items.len(), 0);
        assert_eq!(
            sections[0].summary.as_ref().map(|summary| summary.text.as_str()),
            Some("0 rows")
        );
    }

    #[test]
    fn discovery_cache_avoids_search_each_cycle_and_refreshes_after_15_cycles() {
        let mut state = PluginState::default();
        let ctx = context(json!({}));
        let first = ScriptedTransport::new(vec![users_me_ok(), search_ok(Vec::new())]);
        let _ = run_fetch_with("token", &ctx, &first, &mut state);
        assert_eq!(first.requests().len(), 2);

        for _ in 0..14 {
            let transport = ScriptedTransport::new(Vec::new());
            let output = run_fetch_with("token", &ctx, &transport, &mut state);
            assert!(transport.requests().is_empty(), "cached cycle must not call search");
            assert!(output.view.is_some());
        }

        let refresh = ScriptedTransport::new(vec![search_ok(Vec::new())]);
        let _ = run_fetch_with("token", &ctx, &refresh, &mut state);
        let requests = refresh.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].url, "https://api.notion.com/v1/search");

        // Token change clears caches and revalidates + rediscovers immediately.
        let changed = ScriptedTransport::new(vec![users_me_ok(), search_ok(Vec::new())]);
        let output = run_fetch_with("token-two", &ctx, &changed, &mut state);
        assert_eq!(changed.requests().len(), 2);
        assert_eq!(
            changed.requests()[0].url,
            "https://api.notion.com/v1/users/me"
        );
        assert_eq!(output.settings_schema.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn search_permission_error_returns_clear_error_and_token_schema() {
        let mut state = PluginState::default();
        let ctx = context(json!({}));
        let transport = ScriptedTransport::new(vec![
            users_me_ok(),
            MockReply::Json(
                403,
                json!({
                    "object": "error",
                    "status": 403,
                    "code": "restricted_resource",
                    "message": "Insufficient permissions for search."
                }),
            ),
        ]);
        let output = run_fetch_with("token", &ctx, &transport, &mut state);
        let error = output.view.as_ref().unwrap().error.as_deref().unwrap();
        assert!(error.contains("Could not list Notion databases"));
        assert!(error.contains("HTTP 403"));
        assert!(error.contains("restricted_resource"));
        assert!(output.sections.is_none());
        let schema = output.settings_schema.as_ref().unwrap();
        assert_eq!(schema.len(), 1);
        assert_eq!(schema[0].key, "notion_token");
        schema[0].validate().unwrap();
        assert_eq!(output.next_refresh_seconds, Some(60));
        let value = output_json(&output);
        assert!(value["view"]["error"].as_str().unwrap().contains("HTTP 403"));
    }

    #[test]
    fn metadata_failure_falls_back_schema_and_renders_base_error_section() {
        let mut state = PluginState::default();
        let ctx = context(json!({ "selected_bases": ["ds-1"] }));
        let transport = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", false)]),
            MockReply::Json(
                404,
                json!({
                    "object": "error",
                    "status": 404,
                    "code": "object_not_found",
                    "message": "Could not find data_source with ID: ds-1."
                }),
            ),
        ]);
        let output = run_fetch_with("token", &ctx, &transport, &mut state);
        let requests = transport.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[2].url,
            "https://api.notion.com/v1/data_sources/ds-1"
        );
        let sections = output.sections.as_ref().unwrap();
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].title, "Tasks");
        let error = sections[0].error.as_deref().unwrap();
        assert!(error.contains("Could not load database properties"));
        assert!(error.contains("HTTP 404"));
        assert!(sections[0].items.is_empty());

        let schema = output.settings_schema.as_ref().unwrap();
        assert_eq!(schema.len(), 2 + 7);
        assert!(!schema.iter().any(|field| field.key.ends_with("_title")));
        for field in schema {
            field.validate().unwrap();
        }
        let value = output_json(&output);
        assert!(value.get("view").is_none());
        assert!(value["sections"][0]["error"].is_string());
        assert_eq!(value["settingsSchema"].as_array().unwrap().len(), 9);
    }

    #[test]
    fn base_config_error_renders_section_error_and_valid_schema() {
        let mut state = PluginState::default();
        let ctx = context(json!({
            "selected_bases": ["ds-1"],
            base_field_key("ds-1", "sort"): "Unknown asc"
        }));
        let transport = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", true)]),
        ]);
        let output = run_fetch_with("token", &ctx, &transport, &mut state);
        assert_eq!(transport.requests().len(), 2, "no query on config error");
        let sections = output.sections.as_ref().unwrap();
        let error = sections[0].error.as_deref().unwrap();
        assert!(error.contains("Sort property 'Unknown'"));
        let schema = output.settings_schema.as_ref().unwrap();
        assert_eq!(schema.len(), 10);
        for field in schema {
            field.validate().unwrap();
        }
        let value = output_json(&output);
        assert!(value.get("view").is_none());
        assert!(value["sections"][0]["error"].is_string());
    }

    #[test]
    fn query_failure_keeps_cached_rows_with_crit_summary() {
        let mut state = PluginState::default();
        let ctx = context(json!({ "selected_bases": ["ds-1"] }));
        let first = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", true)]),
            query_ok(vec![page_json("p1", "Cached row", Some("Done"), None)]),
        ]);
        let output = run_fetch_with("token", &ctx, &first, &mut state);
        let sections = output.sections.as_ref().unwrap();
        assert_eq!(sections[0].items[0].text, "Cached row Done");

        let second = ScriptedTransport::new(vec![MockReply::Json(
            500,
            json!({
                "object": "error",
                "status": 500,
                "code": "internal_server_error",
                "message": "boom"
            }),
        )]);
        let output = run_fetch_with("token", &ctx, &second, &mut state);
        assert_eq!(second.requests().len(), 1, "only the due query is re-run");
        let sections = output.sections.as_ref().unwrap();
        assert!(sections[0].error.is_none());
        assert_eq!(sections[0].items.len(), 1);
        assert_eq!(sections[0].items[0].id.as_deref(), Some("p1"));
        assert_eq!(sections[0].items[0].text, "Cached row Done");
        let summary = sections[0].summary.as_ref().unwrap();
        assert_eq!(summary.tone, Tone::Crit);
        assert!(summary.text.starts_with("Update failed:"));
        assert!(summary.text.contains("HTTP 500"));
        let schedule = state.schedules.get("ds-1").unwrap();
        assert!(schedule.last_pages.is_some());
        assert!(schedule.last_error.is_some());

        let value = output_json(&output);
        assert!(value.get("view").is_none());
        assert_eq!(value["sections"][0]["summary"]["tone"], "crit");
        assert!(value["sections"][0].get("error").is_none());
        assert_eq!(value["sections"][0]["items"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn non_due_cached_error_renders_cached_rows_and_skips_http() {
        let ctx = context(json!({
            "selected_bases": ["ds-1"],
            base_field_key("ds-1", "refresh"): 300
        }));
        let (selected, _) = select_bases(&["ds-1".to_string()], MAX_SELECTED_BASES);
        let config = parse_base_config(&ctx, &selected[0]);
        let config_fp = config_fingerprint(&config);
        let meta = parse_data_source_meta(
            "ds-1",
            &ds_entry("ds-1", "Tasks", true),
        )
        .unwrap();
        let token = "token";
        let token_fp = token_fingerprint(token);
        let mut state = PluginState::default();
        state.token_fingerprint = Some(token_fp);
        state.connection = Some(CachedConnection {
            token_fingerprint: token_fp,
            state: ConnectionState::Connected { user: bot_user() },
        });
        state.discovery = Some(DiscoveryCache {
            token_fingerprint: token_fp,
            entries: vec![NotionDiscoveredBase {
                id: "ds-1".to_string(),
                title: "Tasks".to_string(),
                ..Default::default()
            }],
            fetched_cycle: 1,
        });
        state.cycles = 1;
        state.metadata.insert("ds-1".to_string(), meta);
        state.schedules.insert(
            "ds-1".to_string(),
            BaseSchedule {
                fetched_once: true,
                elapsed_seconds: 60,
                last_error: Some("Could not query Notion data source: HTTP 503".to_string()),
                last_pages: Some(vec![
                    Page::from_value(&page_json("p-cached", "Cached non-due", None, None)).unwrap(),
                ]),
                config_fingerprint: config_fp,
                has_config_fingerprint: true,
                refresh_seconds: 300,
            },
        );
        let transport = ScriptedTransport::new(Vec::new());
        let output = run_fetch_with(token, &ctx, &transport, &mut state);
        assert!(transport.requests().is_empty(), "non-due base must use cache only");
        let sections = output.sections.as_ref().unwrap();
        assert!(sections[0].error.is_none());
        assert_eq!(sections[0].items.len(), 1);
        assert_eq!(sections[0].items[0].text, "Cached non-due");
        let summary = sections[0].summary.as_ref().unwrap();
        assert_eq!(summary.tone, Tone::Crit);
        assert!(summary.text.starts_with("Update failed:"));
        assert!(summary.text.contains("HTTP 503"));
        assert_eq!(state.schedules.get("ds-1").unwrap().refresh_seconds, 300);
    }

    #[test]
    fn discovery_failure_with_cache_keeps_list_and_retries_later() {
        let mut state = PluginState::default();
        let ctx = context(json!({}));
        let first = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", false)]),
        ]);
        let first_output = run_fetch_with("token", &ctx, &first, &mut state);
        let schema = first_output.settings_schema.as_ref().unwrap();
        assert_eq!(
            schema
                .iter()
                .find(|field| field.key == "selected_bases")
                .unwrap()
                .options
                .as_ref()
                .unwrap()[0]
                .value,
            "ds-1"
        );

        for _ in 0..14 {
            let transport = ScriptedTransport::new(Vec::new());
            let _ = run_fetch_with("token", &ctx, &transport, &mut state);
            assert!(transport.requests().is_empty());
        }

        // Cycle 16: discovery refresh fails; cached list is kept and no error view is shown.
        let failure = ScriptedTransport::new(vec![MockReply::Json(
            500,
            json!({
                "object": "error",
                "status": 500,
                "code": "internal_server_error",
                "message": "search down"
            }),
        )]);
        let output = run_fetch_with("token", &ctx, &failure, &mut state);
        assert_eq!(failure.requests().len(), 1);
        assert_eq!(failure.requests()[0].url, "https://api.notion.com/v1/search");
        assert!(output.view.as_ref().unwrap().error.is_none());
        let schema = output.settings_schema.as_ref().unwrap();
        assert_eq!(
            schema
                .iter()
                .find(|field| field.key == "selected_bases")
                .unwrap()
                .options
                .as_ref()
                .unwrap()[0]
                .value,
            "ds-1"
        );
        assert_eq!(state.discovery.as_ref().unwrap().fetched_cycle, 16);

        // Retry is delayed another 15 cycles, then succeeds and updates the options.
        for _ in 0..14 {
            let transport = ScriptedTransport::new(Vec::new());
            let _ = run_fetch_with("token", &ctx, &transport, &mut state);
            assert!(transport.requests().is_empty());
        }
        let retry = ScriptedTransport::new(vec![search_ok(vec![ds_entry(
            "ds-2",
            "Projects",
            false,
        )])]);
        let output = run_fetch_with("token", &ctx, &retry, &mut state);
        assert_eq!(retry.requests().len(), 1);
        let schema = output.settings_schema.as_ref().unwrap();
        assert_eq!(
            schema
                .iter()
                .find(|field| field.key == "selected_bases")
                .unwrap()
                .options
                .as_ref()
                .unwrap()[0]
                .value,
            "ds-2"
        );
    }

    #[test]
    fn deselecting_bases_evicts_metadata_and_schedules() {
        let mut state = PluginState::default();
        let ctx = context(json!({ "selected_bases": ["ds-1"] }));
        let first = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", true)]),
            query_ok(vec![page_json("p1", "Row", None, None)]),
        ]);
        let _ = run_fetch_with("token", &ctx, &first, &mut state);
        assert!(state.metadata.contains_key("ds-1"));
        assert!(state.schedules.contains_key("ds-1"));

        let empty_ctx = context(json!({}));
        let second = ScriptedTransport::new(Vec::new());
        let output = run_fetch_with("token", &empty_ctx, &second, &mut state);
        assert!(second.requests().is_empty());
        assert!(state.metadata.is_empty());
        assert!(state.schedules.is_empty());
        let schema = output.settings_schema.as_ref().unwrap();
        assert!(schema.iter().any(|field| field.key == "selected_bases"));
    }

    #[test]
    fn output_budget_enforced_for_worst_case_bases_rows_and_schema() {
        let ids: Vec<String> = (0..7)
            .map(|index| format!("11111111-2222-3333-4444-{index:012}"))
            .collect();
        let (selected, _) = select_bases(&ids, MAX_SELECTED_BASES);
        let mut settings = Map::new();
        settings.insert(SELECTED_BASES_KEY.to_string(), json!(ids));
        for base in &selected {
            settings.insert(
                base_field_key(&base.key_prefix, "limit").to_string(),
                json!(50),
            );
        }
        let ctx = context(Value::Object(settings));

        let mut props = Map::new();
        props.insert(
            "Name".to_string(),
            json!({ "type": "title", "title": {} }),
        );
        for index in 0..80 {
            props.insert(
                format!("Prop_{index:03}_{}", "p".repeat(60)),
                json!({ "type": "rich_text", "rich_text": {} }),
            );
        }
        let properties = Value::Object(props);
        let entries: Vec<Value> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                json!({
                    "object": "data_source",
                    "id": id,
                    "title": [ { "plain_text": format!("Worst Case Base {index}") } ],
                    "properties": properties.clone()
                })
            })
            .collect();

        let mut replies = vec![users_me_ok(), search_ok(entries)];
        let long_title = "x".repeat(120);
        for base_index in 0..7 {
            let pages: Vec<Value> = (0..50)
                .map(|row| {
                    let page_id = format!(
                        "page-{base_index:02}-{row:02}-{}",
                        "0".repeat(25)
                    );
                    page_json(&page_id, &long_title, None, None)
                })
                .collect();
            replies.push(query_ok(pages));
        }
        let transport = ScriptedTransport::new(replies);
        let mut state = PluginState::default();
        let output = run_fetch_with("token", &ctx, &transport, &mut state);
        let wire = output.to_json(12);
        assert!(
            wire.len() <= OUTPUT_BUDGET_BYTES,
            "serialized output {} exceeds budget {}",
            wire.len(),
            OUTPUT_BUDGET_BYTES
        );
        assert!(wire.len() <= HOST_OUTPUT_LIMIT_BYTES);
        let value: Value = serde_json::from_str(&wire).unwrap();
        assert!(
            value.get("view").is_none(),
            "expected trimmed sections, got error view: {:?}",
            value.get("view")
        );
        let sections = value["sections"].as_array().unwrap();
        assert_eq!(sections.len(), 7);
        let counts: Vec<usize> = sections
            .iter()
            .map(|section| {
                section["items"]
                    .as_array()
                    .map(Vec::len)
                    .unwrap_or(0)
            })
            .collect();
        assert!(counts.iter().sum::<usize>() > 0, "some rows must remain");
        assert!(
            counts[0] >= counts[6],
            "earlier bases keep rows before later bases: {counts:?}"
        );
        assert!(value.get("settingsSchema").is_some());
        for field in output.settings_schema.as_ref().unwrap() {
            field.validate().unwrap();
        }
    }

    #[test]
    fn output_budget_trims_oversized_discovery_options_keeping_selected() {
        let selected_id = "ds-selected";
        let selected_entry = ds_entry(selected_id, "ZZZ Selected", true);
        let mut entries = Vec::with_capacity(401);
        for index in 0..400 {
            let id = format!("11111111-2222-3333-4444-{index:012}");
            let title = format!("Database {index:03} {}", "d".repeat(90));
            entries.push(ds_entry(&id, &title, false));
        }
        entries.push(selected_entry);

        let mut state = PluginState::default();
        let ctx = context(json!({ "selected_bases": [selected_id] }));
        let transport = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(entries),
            query_ok(vec![page_json("p1", "Selected row", None, None)]),
        ]);
        let output = run_fetch_with("token", &ctx, &transport, &mut state);
        let wire = output.to_json(12);
        assert!(
            wire.len() <= OUTPUT_BUDGET_BYTES,
            "serialized output {} exceeds budget {}",
            wire.len(),
            OUTPUT_BUDGET_BYTES
        );
        assert!(wire.len() <= HOST_OUTPUT_LIMIT_BYTES);
        let value: Value = serde_json::from_str(&wire).unwrap();
        assert!(value.get("view").is_none());
        let sections = value["sections"].as_array().unwrap();
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0]["items"].as_array().unwrap().len(), 1);
        let schema = output.settings_schema.as_ref().unwrap();
        for field in schema {
            field.validate().unwrap();
        }
        let selection = schema
            .iter()
            .find(|field| field.key == "selected_bases")
            .expect("selected_bases field remains");
        let options = selection.options.as_ref().unwrap();
        assert!(!options.is_empty());
        assert!(options.len() < 401, "options were trimmed to fit");
        assert!(
            options.iter().any(|option| option.value == selected_id),
            "currently selected option is preserved"
        );
    }
}
