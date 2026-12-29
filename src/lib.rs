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

use api::{ApiError, HttpTransport, NOTION_VERSION, NotionClient, RequestBudget};
use devosd::{
    Context, Item, LogLevel, PluginOutput, Result, Section, SettingField, Summary, Tone, View,
};
use model::UserMe;
use discovery::{
    DataSourceMeta, DiscoveredBase, DiscoveryPager, MAX_DISCOVERY_PAGES, parse_data_source_meta,
    parse_query_pages,
};
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use tables::{
    BaseConfig, BaseSchedule, DEFAULT_REFRESH_SECONDS, MAX_NEXT_REFRESH_SECONDS,
    MAX_SELECTED_BASES, MIN_NEXT_REFRESH_SECONDS, SELECTED_BASES_KEY, SelectedBase,
    TOKEN_SECRET_KEY, advance_elapsed_clamped, apply_successful_rows, build_query_plan,
    build_settings_schema, cached_notice_section_with_markers, config_fingerprint, error_section,
    fit_output_budget, is_base_due, next_refresh_seconds, parse_base_config, pending_section,
    rendered_rows, reset_markers_if_config_changed, select_bases, stale_error_section_with_markers,
    success_section_with_markers, token_field, truncate_chars,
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
/// Maximum Notion API HTTP requests made in one `devosd_fetch` cycle (the WASM sandbox has no
/// clock/sleep; a deterministic budget of 3 requests per cycle keeps the average at or below
/// ~3 req per 10 s (~0.3 req/s) on the short backlog cadence and lower on the normal 60 s poll).
pub const MAX_API_CALLS_PER_CYCLE: u32 = 3;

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

/// In-progress incremental discovery search (spanning cycles when the request budget runs out
/// or a 429 pauses the search; resumed from the saved cursor).
#[derive(Debug, Clone)]
struct DiscoveryProgress {
    token_fingerprint: u64,
    pager: DiscoveryPager,
}

/// In-memory plugin state for the worker lifetime (static WASM memory; cleared on worker
/// restart and reset for token changes). This is the entire cache: no disk/host storage API is
/// available to WASM plugins, so cached pages/snapshots/markers are lost on worker restart.
#[derive(Default)]
struct PluginState {
    token_fingerprint: Option<u64>,
    connection: Option<CachedConnection>,
    discovery: Option<DiscoveryCache>,
    discovery_progress: Option<DiscoveryProgress>,
    metadata: HashMap<String, DataSourceMeta>,
    schedules: HashMap<String, BaseSchedule>,
    last_interval_seconds: u64,
    cycles: u32,
    /// Remaining virtual seconds of the global 429 backoff (`0` = not backing off).
    rate_limit_backoff: u64,
    /// Backoff interval scheduled on the previous fetch while backing off; clamps how much a
    /// single virtual elapsed step may decrement the remaining backoff.
    last_backoff_interval: u64,
    /// Last 429 error text for the rate-limit notice while backing off (never contains secrets).
    rate_limit_message: Option<String>,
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

/// Rate-limit error text for views/sections while a 429 is in effect (`<=240` chars, no
/// secrets; `message` is an `ApiError` display string).
fn rate_limit_error_text(message: &str, remaining_seconds: u64) -> String {
    let base = truncate_chars(message, 200);
    truncate_chars(
        &format!("{base}; retry in {remaining_seconds}s"),
        tables::MAX_SECTION_ERROR_CHARS,
    )
}

/// Next refresh delay while a global 429 backoff remains: `max(10, remaining)` clamped to
/// `5..=3600`.
fn backoff_next_refresh(remaining_seconds: u64) -> u64 {
    remaining_seconds
        .max(MIN_NEXT_REFRESH_SECONDS)
        .clamp(5, MAX_NEXT_REFRESH_SECONDS)
}

/// Committed discovery entries for the current token, else partial entries of an in-progress
/// discovery search (so the UI/settings schema are not misleadingly empty while paging).
fn available_entries(state: &PluginState, fingerprint: u64) -> Vec<DiscoveredBase> {
    if let Some(cache) = state
        .discovery
        .as_ref()
        .filter(|cache| cache.token_fingerprint == fingerprint)
    {
        return cache.entries.clone();
    }
    if let Some(progress) = state
        .discovery_progress
        .as_ref()
        .filter(|progress| progress.token_fingerprint == fingerprint)
    {
        return progress.pager.partial_entries();
    }
    Vec::new()
}

/// Builds cached output while a global 429 backoff is active (or immediately after a 429):
/// makes no API requests, keeps the last good pages and active markers, and shows a clear
/// critical rate-limit notice on every section/view.
fn cached_backoff_output(
    state: &mut PluginState,
    ctx: &Context,
    fingerprint: u64,
    user: Option<&UserMe>,
    selected: &[SelectedBase],
    next_seconds: u64,
) -> PluginOutput {
    let entries = available_entries(state, fingerprint);
    let schema = build_settings_schema(&entries, selected, &state.metadata);
    let message = state
        .rate_limit_message
        .clone()
        .unwrap_or_else(|| "Notion API rate limited (HTTP 429)".to_string());

    if selected.is_empty() {
        if let Some(user) = user {
            let mut view = connected_view(user, &entries);
            let label = connected_label(user);
            let summary = truncate_chars(
                &format!("Rate limited — retry in {next_seconds}s (Notion connected — {label})"),
                ROW_MAX_CHARS,
            );
            view.summary = Some(Summary::with_tone(summary, Tone::Crit));
            return PluginOutput::new(view)
                .with_next_refresh_seconds(next_seconds)
                .with_settings_schema(schema);
        }
        return PluginOutput::new(View::from_error(rate_limit_error_text(
            &message,
            next_seconds,
        )))
        .with_next_refresh_seconds(next_seconds)
        .with_settings_schema(token_only_schema());
    }

    let mut sections: Vec<Section> = Vec::with_capacity(selected.len());
    for base in selected {
        let discovered_title = discovered_title_for(&entries, &base.id);
        let config = parse_base_config(ctx, base);
        let meta = state.metadata.get(&base.id).cloned();
        let existing = state.schedules.get(&base.id).cloned();
        match existing {
            Some(mut schedule) => {
                reset_markers_if_config_changed(&mut schedule, &config);
                let notice = truncate_chars(
                    &format!("Rate limited — cached rows (retry in {next_seconds}s)"),
                    ROW_MAX_CHARS,
                );
                let section = match (&meta, &schedule.last_pages) {
                    (Some(meta), Some(pages)) => cached_notice_section_with_markers(
                        &config,
                        meta,
                        pages,
                        &discovered_title,
                        &schedule.markers,
                        notice,
                    ),
                    (Some(meta), None) => {
                        let text = schedule
                            .last_error
                            .clone()
                            .unwrap_or_else(|| rate_limit_error_text(&message, next_seconds));
                        error_section(&config, &discovered_title, Some(meta), text)
                    }
                    (None, _) => {
                        let text = schedule
                            .last_error
                            .clone()
                            .filter(|error| !error.contains("429"))
                            .unwrap_or_else(|| rate_limit_error_text(&message, next_seconds));
                        error_section(&config, &discovered_title, None, text)
                    }
                };
                state.schedules.insert(base.id.clone(), schedule);
                sections.push(section);
            }
            None => {
                let text = rate_limit_error_text(&message, next_seconds);
                sections.push(error_section(
                    &config,
                    &discovered_title,
                    meta.as_ref(),
                    text,
                ));
            }
        }
    }
    PluginOutput::from_sections(sections)
        .with_next_refresh_seconds(next_seconds)
        .with_settings_schema(schema)
}

/// Applies a 429 backoff and returns the cached backoff output with the remaining delay as
/// `nextRefreshSeconds`, updating the virtual clock and backoff interval tracking.
fn rate_limit_abort_output(
    state: &mut PluginState,
    ctx: &Context,
    fingerprint: u64,
    user: &UserMe,
    selected: &[SelectedBase],
    error: &ApiError,
    backoff: u64,
) -> PluginOutput {
    state.rate_limit_backoff = backoff;
    state.rate_limit_message = Some(error.to_string());
    let next_seconds = backoff_next_refresh(backoff);
    let output = cached_backoff_output(state, ctx, fingerprint, Some(user), selected, next_seconds);
    state.last_interval_seconds = next_seconds;
    state.last_backoff_interval = next_seconds;
    output
}

/// Marks a due attempt as completed (non-429 failure or success): fetched_once, elapsed 0,
/// current config fingerprint and refresh interval.
fn mark_attempt_refreshed(schedule: &mut BaseSchedule, config: &BaseConfig) {
    schedule.fetched_once = true;
    schedule.elapsed_seconds = 0;
    schedule.config_fingerprint = config_fingerprint(config);
    schedule.has_config_fingerprint = true;
    schedule.refresh_seconds = config.refresh_seconds;
}

/// Single place for failed due-attempt schedule semantics:
/// - `keep_due = false` (non-429 error): mark the attempt complete so the base retries on its
///   refresh interval; keep cached pages and freeze active markers (markers reset only when the
///   display/config fingerprint changed).
/// - `keep_due = true` (429 / budget deferral): keep the due state (`fetched_once`, elapsed and
///   config fingerprint untouched) so the base retries as soon as backoff/budget allows; keep
///   cached pages and freeze markers (reset only on display/config fingerprint change).
fn finalize_failure(
    schedule: &mut BaseSchedule,
    config: &BaseConfig,
    message: impl Into<String>,
    keep_due: bool,
) {
    if !keep_due {
        mark_attempt_refreshed(schedule, config);
    }
    schedule.refresh_seconds = config.refresh_seconds;
    reset_markers_if_config_changed(schedule, config);
    schedule.last_error = Some(message.into());
}

/// Renders a base's cached state consistently (markers applied/frozen, cached rows + critical
/// stale-error summary when an error exists, cached rows + marker summary when healthy, or an
/// error section only when no cached rows exist). With `pending_without_cache`, a due base with
/// no cached rows/error renders the neutral queued `pending_section` (budget deferral) instead of
/// an error. `metadata_fallback` is used when metadata is missing and there is no cached error.
fn render_cached_or_error(
    config: &BaseConfig,
    meta: Option<&DataSourceMeta>,
    schedule: &BaseSchedule,
    discovered_title: &str,
    pending_without_cache: bool,
    metadata_fallback: &str,
) -> Section {
    match meta {
        Some(meta) => match (&schedule.last_error, &schedule.last_pages) {
            (Some(message), Some(pages)) => stale_error_section_with_markers(
                config,
                meta,
                pages,
                discovered_title,
                message,
                &schedule.markers,
            ),
            (Some(message), None) => {
                error_section(config, discovered_title, Some(meta), message.clone())
            }
            (None, Some(pages)) => success_section_with_markers(
                config,
                meta,
                pages,
                discovered_title,
                &schedule.markers,
            ),
            (None, None) => {
                if pending_without_cache {
                    pending_section(config, discovered_title, Some(meta))
                } else {
                    debug_assert!(false, "non-due base must have cached rows or a cached error");
                    error_section(
                        config,
                        discovered_title,
                        Some(meta),
                        "No cached Notion rows are available yet.",
                    )
                }
            }
        },
        None => {
            if let Some(message) = &schedule.last_error {
                error_section(config, discovered_title, None, message.clone())
            } else if pending_without_cache {
                pending_section(config, discovered_title, None)
            } else {
                error_section(config, discovered_title, None, metadata_fallback)
            }
        }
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
        state.discovery_progress = None;
        state.metadata.clear();
        state.schedules.clear();
        state.last_interval_seconds = 0;
    }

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

    // Drop cached query/snapshot/marker state and metadata for bases no longer selected.
    state.schedules.retain(|id, _| selected_ids.contains(id));
    state.metadata.retain(|id, _| selected_ids.contains(id));

    // Advance the virtual clock by the interval scheduled on the previous fetch. The global 429
    // backoff decrement is clamped to `min(elapsed_step, last_backoff_interval)` so a stale or
    // host-forced oversized interval cannot consume the Retry-After window prematurely;
    // per-base schedules clamp to the base refresh.
    let elapsed_step = state.last_interval_seconds;
    if state.rate_limit_backoff > 0 {
        let backoff_step = elapsed_step.min(state.last_backoff_interval);
        state.rate_limit_backoff = state.rate_limit_backoff.saturating_sub(backoff_step);
        if state.rate_limit_backoff == 0 {
            state.rate_limit_message = None;
            state.last_backoff_interval = 0;
        }
    }
    if elapsed_step > 0 {
        for schedule in state.schedules.values_mut() {
            advance_elapsed_clamped(schedule, elapsed_step);
        }
    }

    let cached_connection = state
        .connection
        .clone()
        .filter(|cached| cached.token_fingerprint == fingerprint);
    if let Some(CachedConnection {
        state: ConnectionState::InvalidToken { status, code },
        ..
    }) = &cached_connection
    {
        let output = invalid_token_output(*status, code, token_only_schema());
        state.last_interval_seconds = REFRESH_SECONDS;
        return output;
    }

    // Global 429 backoff: skip ALL API calls, render cached rows/markers with a clear notice.
    if state.rate_limit_backoff > 0 {
        let remaining = state.rate_limit_backoff;
        let next_seconds = backoff_next_refresh(remaining);
        let cached_user = match &cached_connection {
            Some(CachedConnection {
                state: ConnectionState::Connected { user },
                ..
            }) => Some(user.clone()),
            _ => None,
        };
        let output = cached_backoff_output(
            state,
            ctx,
            fingerprint,
            cached_user.as_ref(),
            &selected,
            next_seconds,
        );
        state.last_interval_seconds = next_seconds;
        state.last_backoff_interval = next_seconds;
        return output;
    }

    let client = NotionClient::new(token, transport);
    let mut budget = RequestBudget::new(MAX_API_CALLS_PER_CYCLE);
    let user = match cached_connection {
        Some(CachedConnection {
            state: ConnectionState::Connected { user },
            ..
        }) => user,
        _ => {
            if !budget.consume() {
                let output = error_output(
                    "Notion request budget exhausted before token validation.",
                    token_only_schema(),
                );
                state.last_interval_seconds = REFRESH_SECONDS;
                return output;
            }
            match client.get_self() {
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
                Err(error) => {
                    if let Some(backoff) = error.rate_limit_backoff_seconds() {
                        state.rate_limit_backoff = backoff;
                        state.rate_limit_message = Some(error.to_string());
                        ctx.log(
                            LogLevel::Warn,
                            &format!("Notion token validation rate limited: {error}"),
                        );
                        let output = PluginOutput::new(View::from_error(
                            rate_limit_error_text(&error.to_string(), backoff),
                        ))
                        .with_next_refresh_seconds(backoff)
                        .with_settings_schema(token_only_schema());
                        state.last_interval_seconds = backoff;
                        state.last_backoff_interval = backoff;
                        return output;
                    }
                    if let ApiError::Auth {
                        status,
                        code,
                        message,
                    } = error
                    {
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
                    ctx.log(
                        LogLevel::Warn,
                        &format!("Notion token validation failed: {error}"),
                    );
                    let output = error_output(
                        format!("Could not reach Notion: {error}"),
                        token_only_schema(),
                    );
                    state.last_interval_seconds = REFRESH_SECONDS;
                    return output;
                }
            }
        }
    };

    let mut work_remaining = false;

    // Discovery (cached 15 fetch cycles; refresh on token change / worker restart). Paginated
    // search continues across cycles within the request budget and resumes after backoff.
    if discovery_due(state.discovery.as_ref(), fingerprint, state.cycles) {
        let has_pending = state
            .discovery_progress
            .as_ref()
            .is_some_and(|progress| progress.token_fingerprint == fingerprint);
        if !has_pending {
            state.discovery_progress = Some(DiscoveryProgress {
                token_fingerprint: fingerprint,
                pager: DiscoveryPager::with_wanted_meta(selected_ids.iter().cloned()),
            });
        }
        let step_result = match state.discovery_progress.as_mut() {
            Some(progress) if progress.token_fingerprint == fingerprint => {
                Some(progress.pager.step(&client, MAX_DISCOVERY_PAGES, &mut budget))
            }
            _ => None,
        };
        let Some(step_result) = step_result else {
            debug_assert!(false, "discovery progress must exist for the current token");
            let output = error_output(
                "Notion discovery state is missing; refresh to reload.",
                token_only_schema(),
            );
            state.last_interval_seconds = REFRESH_SECONDS;
            return output;
        };
        match step_result {
            Ok(Some(outcome)) => {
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
                let mut entries = outcome.entries;
                for entry in &mut entries {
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
                    entries,
                    fetched_cycle: state.cycles,
                });
                state.discovery_progress = None;
            }
            Ok(None) => {
                // Budget exhausted while search pages remain: keep the pager and finish on the
                // short backlog refresh cadence.
                work_remaining = true;
            }
            Err(error) => {
                if let Some(backoff) = error.rate_limit_backoff_seconds() {
                    ctx.log(
                        LogLevel::Warn,
                        &format!("Notion discovery rate limited: {error}"),
                    );
                    // Keep the in-progress pager so pagination resumes after the backoff.
                    return rate_limit_abort_output(
                        state, ctx, fingerprint, &user, &selected, &error, backoff,
                    );
                }
                state.discovery_progress = None;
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
    let entries = available_entries(state, fingerprint);

    if selected.is_empty() {
        let schema = build_settings_schema(&entries, &[], &state.metadata);
        let view = connected_view(&user, &entries);
        let next_seconds = if work_remaining {
            MIN_NEXT_REFRESH_SECONDS
        } else {
            REFRESH_SECONDS
        };
        state.last_interval_seconds = next_seconds;
        return PluginOutput::new(view)
            .with_next_refresh_seconds(next_seconds)
            .with_settings_schema(schema);
    }

    let configs: Vec<BaseConfig> = selected
        .iter()
        .map(|base| parse_base_config(ctx, base))
        .collect();

    // Priority phase A: missing metadata for due selected bases (after discovery pages).
    let mut metadata_errors: HashMap<String, String> = HashMap::new();
    for (base, config) in selected.iter().zip(configs.iter()) {
        if state.metadata.contains_key(&base.id) {
            continue;
        }
        if !is_base_due(state.schedules.get(&base.id), config) {
            continue;
        }
        if budget.exhausted() || !budget.consume() {
            work_remaining = true;
            continue;
        }
        match client.retrieve_data_source(&base.id) {
            Ok(value) => match parse_data_source_meta(&base.id, &value) {
                Ok(meta) => {
                    state.metadata.insert(base.id.clone(), meta);
                }
                Err(error) => {
                    let message = format!("Could not load database properties: {error}");
                    ctx.log(
                        LogLevel::Warn,
                        &format!("Notion base {}: {message}", base.id),
                    );
                    metadata_errors.insert(base.id.clone(), message);
                }
            },
            Err(error) => {
                let message = format!("Could not load database properties: {error}");
                ctx.log(
                    LogLevel::Warn,
                    &format!("Notion base {}: {message}", base.id),
                );
                if let Some(backoff) = error.rate_limit_backoff_seconds() {
                    // Keep the base due (do not mark the attempt as complete) and remember the
                    // error for cached/error rendering while backing off.
                    let mut schedule =
                        state.schedules.get(&base.id).cloned().unwrap_or_default();
                    finalize_failure(&mut schedule, config, message, true);
                    state.schedules.insert(base.id.clone(), schedule);
                    return rate_limit_abort_output(
                        state, ctx, fingerprint, &user, &selected, &error, backoff,
                    );
                }
                metadata_errors.insert(base.id.clone(), message);
            }
        }
    }

    // Priority phase B: due base queries (one query per base; deferred bases stay due).
    let mut sections: Vec<Section> = Vec::with_capacity(selected.len());
    for (base, config) in selected.iter().zip(configs.iter()) {
        let discovered_title = discovered_title_for(&entries, &base.id);
        let existing_schedule = state.schedules.get(&base.id).cloned();
        let due = is_base_due(existing_schedule.as_ref(), config);
        let meta_option = state.metadata.get(&base.id).cloned();

        if !due {
            let Some(mut schedule) = existing_schedule else {
                debug_assert!(false, "non-due base always has schedule state");
                let message = metadata_errors
                    .get(&base.id)
                    .cloned()
                    .unwrap_or_else(|| {
                        "Notion schedule state is missing; refresh to reload.".to_string()
                    });
                sections.push(error_section(
                    config,
                    &discovered_title,
                    meta_option.as_ref(),
                    message,
                ));
                continue;
            };
            reset_markers_if_config_changed(&mut schedule, config);
            let metadata_fallback = metadata_errors
                .get(&base.id)
                .cloned()
                .unwrap_or_else(|| "Notion database metadata is not available.".to_string());
            let section = render_cached_or_error(
                config,
                meta_option.as_ref(),
                &schedule,
                &discovered_title,
                false,
                &metadata_fallback,
            );
            schedule.refresh_seconds = config.refresh_seconds;
            state.schedules.insert(base.id.clone(), schedule);
            sections.push(section);
            continue;
        }

        // Due base.
        let mut schedule = existing_schedule.unwrap_or_default();

        let Some(meta) = meta_option else {
            if let Some(message) = metadata_errors.get(&base.id) {
                // Metadata attempt failed (non-429): mark the due attempt complete, keep cached
                // pages if any (cannot render pages without metadata), show the error.
                finalize_failure(&mut schedule, config, message.clone(), false);
                let section = render_cached_or_error(
                    config,
                    None,
                    &schedule,
                    &discovered_title,
                    false,
                    message,
                );
                state.schedules.insert(base.id.clone(), schedule);
                sections.push(section);
            } else {
                // Metadata fetch was deferred by the request budget: stay due next cycle.
                work_remaining = true;
                reset_markers_if_config_changed(&mut schedule, config);
                schedule.refresh_seconds = config.refresh_seconds;
                let section = render_cached_or_error(
                    config,
                    None,
                    &schedule,
                    &discovered_title,
                    true,
                    "Notion database metadata is not available.",
                );
                state.schedules.insert(base.id.clone(), schedule);
                sections.push(section);
            }
            continue;
        };

        if budget.exhausted() {
            // Query deferred by the request budget: stay due next cycle, render cached rows or a
            // benign queued summary (no error).
            work_remaining = true;
            reset_markers_if_config_changed(&mut schedule, config);
            schedule.refresh_seconds = config.refresh_seconds;
            let section = render_cached_or_error(
                config,
                Some(&meta),
                &schedule,
                &discovered_title,
                true,
                "Notion database metadata is not available.",
            );
            state.schedules.insert(base.id.clone(), schedule);
            sections.push(section);
            continue;
        }

        match build_query_plan(config, &meta) {
            Err(message) => {
                ctx.log(
                    LogLevel::Warn,
                    &format!("Notion base {}: {message}", base.id),
                );
                finalize_failure(&mut schedule, config, message, false);
                let section = render_cached_or_error(
                    config,
                    Some(&meta),
                    &schedule,
                    &discovered_title,
                    false,
                    "Notion database metadata is not available.",
                );
                state.schedules.insert(base.id.clone(), schedule);
                sections.push(section);
            }
            Ok(plan) => {
                let _ = budget.consume();
                let params: Vec<(&str, &str)> = plan
                    .filter_properties
                    .iter()
                    .map(|name| ("filter_properties", name.as_str()))
                    .collect();
                match client.query_data_source_with_params(&base.id, &plan.body, &params) {
                    Ok(value) => match parse_query_pages(&value) {
                        Ok(mut pages) => {
                            pages.truncate(config.limit as usize);
                            mark_attempt_refreshed(&mut schedule, config);
                            reset_markers_if_config_changed(&mut schedule, config);
                            let rows = rendered_rows(config, &meta, &pages);
                            apply_successful_rows(&mut schedule, config, &rows);
                            schedule.last_error = None;
                            schedule.last_pages = Some(pages);
                            let section = success_section_with_markers(
                                config,
                                &meta,
                                schedule.last_pages.as_deref().unwrap_or(&[]),
                                &discovered_title,
                                &schedule.markers,
                            );
                            state.schedules.insert(base.id.clone(), schedule);
                            sections.push(section);
                        }
                        Err(error) => {
                            let message =
                                format!("Could not query Notion data source: {error}");
                            ctx.log(
                                LogLevel::Warn,
                                &format!("Notion base {}: {message}", base.id),
                            );
                            finalize_failure(&mut schedule, config, message, false);
                            let section = render_cached_or_error(
                                config,
                                Some(&meta),
                                &schedule,
                                &discovered_title,
                                false,
                                "Notion database metadata is not available.",
                            );
                            state.schedules.insert(base.id.clone(), schedule);
                            sections.push(section);
                        }
                    },
                    Err(error) => {
                        let message = format!("Could not query Notion data source: {error}");
                        ctx.log(
                            LogLevel::Warn,
                            &format!("Notion base {}: {message}", base.id),
                        );
                        if let Some(backoff) = error.rate_limit_backoff_seconds() {
                            // Keep the base due so the query retries right after the backoff;
                            // keep cached pages and freeze markers (no successful render).
                            finalize_failure(&mut schedule, config, message, true);
                            state.schedules.insert(base.id.clone(), schedule);
                            return rate_limit_abort_output(
                                state, ctx, fingerprint, &user, &selected, &error, backoff,
                            );
                        }
                        finalize_failure(&mut schedule, config, message, false);
                        let section = render_cached_or_error(
                            config,
                            Some(&meta),
                            &schedule,
                            &discovered_title,
                            false,
                            "Notion database metadata is not available.",
                        );
                        state.schedules.insert(base.id.clone(), schedule);
                        sections.push(section);
                    }
                }
            }
        }
    }

    let schema = build_settings_schema(&entries, &selected, &state.metadata);
    let base_next = next_refresh_seconds(configs.iter(), &state.schedules);
    let next_seconds = if work_remaining {
        MIN_NEXT_REFRESH_SECONDS
    } else {
        base_next
    }
    .clamp(5, MAX_NEXT_REFRESH_SECONDS);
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
    use crate::tables::{
    BaseMarkers, HOST_OUTPUT_LIMIT_BYTES, MarkerKind, OUTPUT_BUDGET_BYTES, RowMarker, RowSnapshot,
    base_field_key, marker_config_fingerprint,
};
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
        // Cycle 1: token validation + search + first query = 3 requests (budget); the second
        // base query is deferred to the short 10 s backlog cycle.
        let transport = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![
                ds_entry("ds-2", "Projects", true),
                ds_entry("ds-1", "Tasks", true),
            ]),
            query_ok(vec![page_json("page-1", "Fix tray", Some("In Progress"), Some("2026-12-30"))]),
        ]);
        let first_output = run_fetch_with("token", &ctx, &transport, &mut state);
        assert!(first_output.view.is_none());
        let first_requests = transport.requests();
        assert_eq!(first_requests.len(), 3, "never exceed the per-cycle request budget");
        assert_eq!(first_requests[0].url, "https://api.notion.com/v1/users/me");
        assert_eq!(first_requests[1].url, "https://api.notion.com/v1/search");
        assert_eq!(
            first_requests[2].url.split('?').next(),
            Some("https://api.notion.com/v1/data_sources/ds-1/query")
        );
        assert_eq!(first_output.next_refresh_seconds, Some(10));
        let first_sections = first_output.sections.as_ref().unwrap();
        assert_eq!(first_sections.len(), 2);
        assert_eq!(first_sections[0].id.as_deref(), Some("base-ds-1"));
        assert_eq!(
            first_sections[0].items[0].text,
            "Fix tray In Progress 2026-12-30"
        );
        assert_eq!(first_sections[1].id.as_deref(), Some("base-ds-2"));
        assert_eq!(first_sections[1].title, "Projects");
        assert!(first_sections[1].error.is_none());
        assert!(first_sections[1].items.is_empty());
        assert!(first_sections[1]
            .summary
            .as_ref()
            .unwrap()
            .text
            .contains("Queued"));

        // Cycle 2 (10 s later): the deferred second base query runs.
        let second_transport = ScriptedTransport::new(vec![query_ok(vec![page_json(
            "page-2",
            "Ship it",
            None,
            Some("2027-01-01"),
        )])]);
        let output = run_fetch_with("token", &ctx, &second_transport, &mut state);
        let second_requests = second_transport.requests();
        assert_eq!(second_requests.len(), 1);
        assert_eq!(
            second_requests[0].url.split('?').next(),
            Some("https://api.notion.com/v1/data_sources/ds-2/query")
        );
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
        // 10 virtual seconds elapsed since the 10 s backlog cycle: ds-1 has 50 s remaining.
        assert_eq!(output.next_refresh_seconds, Some(50));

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

        let query_request = &first_requests[2];
        assert_eq!(query_request.method, "POST");
        assert_eq!(
            query_request.url.split('?').next(),
            Some("https://api.notion.com/v1/data_sources/ds-1/query")
        );
        assert!(query_request.url.contains("filter_properties=Name"));
        assert!(query_request.url.contains("filter_properties=Status"));
        assert!(query_request.url.contains("filter_properties=Date"));
        assert_eq!(request_json(query_request)["page_size"], 5);
        assert!(query_request
            .body
            .as_deref()
            .unwrap()
            .find("\"sorts\"")
            .is_none());
        assert!(query_request
            .body
            .as_deref()
            .unwrap()
            .find("\"filter\"")
            .is_none());

        let value = output_json(&output);
        assert!(value.get("view").is_none());
        assert!(value["sections"].as_array().is_some());
        assert_eq!(value["sections"][0]["id"], "base-ds-1");
        assert_eq!(value["sections"][1]["title"], "Projects");
        assert_eq!(value["settingsSchema"].as_array().unwrap().len(), 18);
        assert_eq!(value["nextRefreshSeconds"], 50);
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
        ]);
        let first_output = run_fetch_with("token", &ctx, &transport, &mut state);
        assert_eq!(transport.requests().len(), 3);
        assert_eq!(first_output.next_refresh_seconds, Some(10));

        // Cycle 2: the deferred ds-2 query returns 404 while ds-1 renders its cached row.
        let second_transport = ScriptedTransport::new(vec![MockReply::Json(
            404,
            json!({
                "object": "error",
                "status": 404,
                "code": "object_not_found",
                "message": "Could not find data_source with ID: ds-2."
            }),
        )]);
        let output = run_fetch_with("token", &ctx, &second_transport, &mut state);
        assert_eq!(second_transport.requests().len(), 1);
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
        assert_eq!(output.next_refresh_seconds, Some(50));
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
        // Cycle 1: validation + search + ds-1 query (budget 3), ds-2 deferred.
        let first = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![
                ds_entry("ds-1", "Tasks", true),
                ds_entry("ds-2", "Projects", true),
            ]),
            query_ok(vec![page_json("p1", "Task A", None, None)]),
        ]);
        let output = run_fetch_with("token", &ctx, &first, &mut state);
        assert_eq!(output.next_refresh_seconds, Some(10));
        assert_eq!(first.requests().len(), 3);

        // Cycle 2 (10 s later): ds-2 baseline query; ds-1 is not due yet (10 < 60).
        let setup = ScriptedTransport::new(vec![query_ok(vec![page_json(
            "p2",
            "Task B",
            None,
            None,
        )])]);
        let output = run_fetch_with("token", &ctx, &setup, &mut state);
        assert_eq!(setup.requests().len(), 1);
        assert_eq!(output.next_refresh_seconds, Some(50));
        assert_eq!(state.schedules.get("ds-1").unwrap().refresh_seconds, 60);
        assert_eq!(state.schedules.get("ds-2").unwrap().refresh_seconds, 300);

        // After 50 more virtual seconds ds-1 (elapsed 60) is due; ds-2 (elapsed 50/300) renders
        // cached pages without a request.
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
        // Establish both bases under the request budget (cycle 1: ds-1, cycle 2: ds-2).
        let first = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![
                ds_entry("ds-1", "Tasks", true),
                ds_entry("ds-2", "Projects", true),
            ]),
            query_ok(vec![page_json("p1", "A", None, None)]),
        ]);
        let _ = run_fetch_with("token", &first_ctx, &first, &mut state);
        let setup = ScriptedTransport::new(vec![query_ok(vec![page_json(
            "p2",
            "Old B",
            None,
            None,
        )])]);
        let _ = run_fetch_with("token", &first_ctx, &setup, &mut state);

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
                snapshot: None,
                markers: Default::default(),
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

    fn seed_two_cached_bases(token: &str, ctx: &Context) -> (PluginState, Vec<SelectedBase>) {
        let token_fp = token_fingerprint(token);
        let ids = vec!["ds-1".to_string(), "ds-2".to_string()];
        let (selected, _) = select_bases(&ids, MAX_SELECTED_BASES);
        let mut state = PluginState::default();
        state.token_fingerprint = Some(token_fp);
        state.connection = Some(CachedConnection {
            token_fingerprint: token_fp,
            state: ConnectionState::Connected { user: bot_user() },
        });
        state.discovery = Some(DiscoveryCache {
            token_fingerprint: token_fp,
            entries: vec![
                NotionDiscoveredBase {
                    id: "ds-1".to_string(),
                    title: "Tasks".to_string(),
                    ..Default::default()
                },
                NotionDiscoveredBase {
                    id: "ds-2".to_string(),
                    title: "Projects".to_string(),
                    ..Default::default()
                },
            ],
            fetched_cycle: 1,
        });
        state.cycles = 1;
        state.last_interval_seconds = 60;
        for (index, base) in selected.iter().enumerate() {
            let entry = ds_entry(
                &base.id,
                if index == 0 { "Tasks" } else { "Projects" },
                true,
            );
            let meta = parse_data_source_meta(&base.id, &entry).unwrap();
            state.metadata.insert(base.id.clone(), meta);
            let config = parse_base_config(ctx, base);
            let page_value = page_json(
                if index == 0 { "p1" } else { "p2" },
                if index == 0 { "Alpha" } else { "Beta" },
                None,
                None,
            );
            let pages = vec![Page::from_value(&page_value).unwrap()];
            let rows = rendered_rows(&config, state.metadata.get(&base.id).unwrap(), &pages);
            let mut markers = BaseMarkers::default();
            markers.entries.insert(
                rows[0].0.clone(),
                RowMarker {
                    kind: MarkerKind::Added,
                    remaining: 1,
                    removed_text: String::new(),
                },
            );
            state.schedules.insert(
                base.id.clone(),
                BaseSchedule {
                    fetched_once: true,
                    elapsed_seconds: 0,
                    last_error: None,
                    last_pages: Some(pages),
                    config_fingerprint: config_fingerprint(&config),
                    has_config_fingerprint: true,
                    refresh_seconds: 60,
                    snapshot: Some(RowSnapshot {
                        config_fingerprint: marker_config_fingerprint(&config),
                        rows: rows.into_iter().collect(),
                    }),
                    markers,
                },
            );
        }
        (state, selected)
    }

    #[test]
    fn request_budget_limits_discovery_pages_and_backlog_next_refresh() {
        let mut state = PluginState::default();
        let ctx = context(json!({}));
        let cycle1 = ScriptedTransport::new(vec![
            users_me_ok(),
            MockReply::Json(
                200,
                json!({
                    "object": "list",
                    "has_more": true,
                    "next_cursor": "c1",
                    "results": [ ds_entry("ds-1", "Alpha", false) ]
                }),
            ),
            MockReply::Json(
                200,
                json!({
                    "object": "list",
                    "has_more": true,
                    "next_cursor": "c2",
                    "results": [ ds_entry("ds-2", "Beta", false) ]
                }),
            ),
        ]);
        let output = run_fetch_with("token", &ctx, &cycle1, &mut state);
        assert_eq!(
            cycle1.requests().len(),
            MAX_API_CALLS_PER_CYCLE as usize,
            "cycle uses exactly the third request for search page 2"
        );
        assert_eq!(output.next_refresh_seconds, Some(10));
        assert!(state.discovery_progress.is_some());
        let schema = output.settings_schema.as_ref().unwrap();
        let options = schema
            .iter()
            .find(|field| field.key == SELECTED_BASES_KEY)
            .unwrap()
            .options
            .as_ref()
            .unwrap();
        assert_eq!(options.len(), 2, "partial discovery entries stay visible");

        let cycle2 = ScriptedTransport::new(vec![MockReply::Json(
            200,
            json!({
                "object": "list",
                "has_more": false,
                "next_cursor": null,
                "results": [ ds_entry("ds-3", "Gamma", false) ]
            }),
        )]);
        let output = run_fetch_with("token", &ctx, &cycle2, &mut state);
        assert_eq!(cycle2.requests().len(), 1);
        assert_eq!(cycle2.requests()[0].url, "https://api.notion.com/v1/search");
        assert_eq!(request_json(&cycle2.requests()[0])["start_cursor"], "c2");
        assert_eq!(output.next_refresh_seconds, Some(60));
        assert!(state.discovery_progress.is_none());
        let schema = output.settings_schema.as_ref().unwrap();
        let options = schema
            .iter()
            .find(|field| field.key == SELECTED_BASES_KEY)
            .unwrap()
            .options
            .as_ref()
            .unwrap();
        assert_eq!(options.len(), 3);
    }

    #[test]
    fn rate_limit_429_aborts_cycle_backs_off_and_resumes_with_cached_rows() {
        let token = "token";
        let ctx = context(json!({ "selected_bases": ["ds-1", "ds-2"] }));
        let (mut state, selected) = seed_two_cached_bases(token, &ctx);
        let cycle1 = ScriptedTransport::new(vec![MockReply::JsonWithHeader(
            429,
            json!({
                "object": "error",
                "status": 429,
                "code": "rate_limited",
                "message": "Rate limited"
            }),
            "retry-after",
            "30",
        )]);
        let output = run_fetch_with(token, &ctx, &cycle1, &mut state);
        assert_eq!(
            cycle1.requests().len(),
            1,
            "429 aborts immediately; the second due base is not queried"
        );
        assert_eq!(
            cycle1.requests()[0].url.split('?').next(),
            Some("https://api.notion.com/v1/data_sources/ds-1/query")
        );
        assert_eq!(output.next_refresh_seconds, Some(30));
        assert_eq!(state.rate_limit_backoff, 30);
        assert!(state
            .rate_limit_message
            .as_deref()
            .is_some_and(|message| message.contains("429")));
        for base in &selected {
            let config = parse_base_config(&ctx, base);
            assert!(
                is_base_due(state.schedules.get(&base.id), &config),
                "rate-limited base stays due until retried"
            );
        }
        let sections = output.sections.as_ref().unwrap();
        assert_eq!(sections.len(), 2);
        for (section, page_id) in sections.iter().zip(["p1", "p2"]) {
            assert!(section.error.is_none());
            assert_eq!(section.items.len(), 1);
            assert_eq!(section.items[0].id.as_deref(), Some(page_id));
            assert!(section.items[0].changed);
            assert_eq!(section.items[0].highlight, devosd::Highlight::Ok);
            let summary = section.summary.as_ref().unwrap();
            assert_eq!(summary.tone, Tone::Crit);
            assert!(summary.text.contains("Rate limited"));
            assert!(summary.text.contains("retry in 30s"));
        }

        // Simulated early host refresh with 10 virtual seconds elapsed: still backing off ->
        // zero API calls, cached rows/markers frozen, backoff decremented 30 -> 20.
        state.last_interval_seconds = 10;
        let idle = ScriptedTransport::new(Vec::new());
        let output = run_fetch_with(token, &ctx, &idle, &mut state);
        assert!(idle.requests().is_empty(), "no API calls during backoff");
        assert_eq!(output.next_refresh_seconds, Some(20));
        assert_eq!(state.rate_limit_backoff, 20);
        let sections = output.sections.as_ref().unwrap();
        assert_eq!(sections.len(), 2);
        assert!(sections[0]
            .summary
            .as_ref()
            .unwrap()
            .text
            .contains("retry in 20s"));
        assert_eq!(sections[0].items.len(), 1);
        assert!(sections[0].items[0].changed);
        assert_eq!(sections[0].items[0].highlight, devosd::Highlight::Ok);
        for base in &selected {
            let marker = state
                .schedules
                .get(&base.id)
                .unwrap()
                .markers
                .entries
                .values()
                .next()
                .unwrap();
            assert_eq!(marker.remaining, 1, "markers frozen while backing off");
        }

        // Next cycle consumes the remaining 20 s: backoff clears, both due bases resume (<=3).
        let resume = ScriptedTransport::new(vec![
            query_ok(vec![page_json("p1", "Updated 1", None, None)]),
            query_ok(vec![page_json("p2", "Updated 2", None, None)]),
        ]);
        let output = run_fetch_with(token, &ctx, &resume, &mut state);
        let requests = resume.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].url.split('?').next(),
            Some("https://api.notion.com/v1/data_sources/ds-1/query")
        );
        assert_eq!(
            requests[1].url.split('?').next(),
            Some("https://api.notion.com/v1/data_sources/ds-2/query")
        );
        assert_eq!(state.rate_limit_backoff, 0);
        assert!(state.rate_limit_message.is_none());
        assert_eq!(output.next_refresh_seconds, Some(60));
        let sections = output.sections.as_ref().unwrap();
        assert_eq!(sections[0].items[0].text, "Updated 1");
        assert_eq!(sections[1].items[0].text, "Updated 2");
        assert_eq!(sections[0].summary.as_ref().unwrap().tone, Tone::Neutral);
    }

    #[test]
    fn rate_limit_on_token_validation_uses_default_backoff_then_recovers() {
        let mut state = PluginState::default();
        let ctx = context(json!({}));
        let first = ScriptedTransport::new(vec![MockReply::JsonWithHeader(
            429,
            json!({
                "object": "error",
                "status": 429,
                "code": "rate_limited",
                "message": "Rate limited"
            }),
            "retry-after",
            "Wed, 21 Oct 2026 07:28:00 GMT",
        )]);
        let output = run_fetch_with("token", &ctx, &first, &mut state);
        assert_eq!(first.requests().len(), 1);
        let error = output
            .view
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap();
        assert!(error.contains("Notion API rate limited"));
        assert!(error.contains("429"));
        assert!(error.contains("retry in 60s"));
        assert_eq!(output.next_refresh_seconds, Some(60));
        assert_eq!(state.rate_limit_backoff, 60);
        assert_eq!(output.settings_schema.as_ref().unwrap().len(), 1);

        let second = ScriptedTransport::new(vec![users_me_ok(), search_ok(Vec::new())]);
        let output = run_fetch_with("token", &ctx, &second, &mut state);
        assert_eq!(second.requests().len(), 2);
        assert_eq!(output.next_refresh_seconds, Some(60));
        assert!(output.view.as_ref().unwrap().error.is_none());
        assert_eq!(state.rate_limit_backoff, 0);
    }

    #[test]
    fn rate_limit_during_discovery_keeps_partial_progress_and_resumes_after_backoff() {
        let mut state = PluginState::default();
        let ctx = context(json!({}));
        let cycle1 = ScriptedTransport::new(vec![
            users_me_ok(),
            MockReply::Json(
                200,
                json!({
                    "object": "list",
                    "has_more": true,
                    "next_cursor": "c1",
                    "results": [ ds_entry("ds-1", "Alpha", false) ]
                }),
            ),
            MockReply::JsonWithHeader(
                429,
                json!({
                    "object": "error",
                    "status": 429,
                    "code": "rate_limited",
                    "message": "Rate limited"
                }),
                "retry-after",
                "15",
            ),
        ]);
        let output = run_fetch_with("token", &ctx, &cycle1, &mut state);
        assert_eq!(cycle1.requests().len(), 3);
        assert_eq!(output.next_refresh_seconds, Some(15));
        assert_eq!(state.rate_limit_backoff, 15);
        assert!(state.discovery_progress.is_some());
        let view = output.view.as_ref().unwrap();
        assert!(view.error.is_none());
        let summary = view.summary.as_ref().unwrap();
        assert_eq!(summary.tone, Tone::Crit);
        assert!(summary.text.contains("Rate limited"));
        assert!(summary.text.contains("retry in 15s"));
        let options = output
            .settings_schema
            .as_ref()
            .unwrap()
            .iter()
            .find(|field| field.key == SELECTED_BASES_KEY)
            .unwrap()
            .options
            .as_ref()
            .unwrap();
        assert_eq!(options.len(), 1, "partial discovery entry stays visible");

        let cycle2 = ScriptedTransport::new(vec![MockReply::Json(
            200,
            json!({
                "object": "list",
                "has_more": false,
                "next_cursor": null,
                "results": [ ds_entry("ds-2", "Beta", false) ]
            }),
        )]);
        let output = run_fetch_with("token", &ctx, &cycle2, &mut state);
        assert_eq!(cycle2.requests().len(), 1, "resumes from the saved cursor");
        assert_eq!(request_json(&cycle2.requests()[0])["start_cursor"], "c1");
        assert_eq!(output.next_refresh_seconds, Some(60));
        assert!(state.discovery_progress.is_none());
        assert_eq!(state.rate_limit_backoff, 0);
        let view = output.view.as_ref().unwrap();
        assert!(view.error.is_none());
        assert!(view
            .summary
            .as_ref()
            .unwrap()
            .text
            .starts_with("Notion connected"));
        let options = output
            .settings_schema
            .as_ref()
            .unwrap()
            .iter()
            .find(|field| field.key == SELECTED_BASES_KEY)
            .unwrap()
            .options
            .as_ref()
            .unwrap();
        assert_eq!(options.len(), 2);
    }

    #[test]
    fn change_markers_detect_add_change_remove_hold_and_expire_across_cycles() {
        let mut state = PluginState::default();
        let ctx = context(json!({ "selected_bases": ["ds-1"] }));

        // Cycle 1: baseline (no markers).
        let c1 = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", true)]),
            query_ok(vec![
                page_json("p1", "Alpha", None, None),
                page_json("p2", "Beta", None, None),
            ]),
        ]);
        let out1 = run_fetch_with("token", &ctx, &c1, &mut state);
        assert_eq!(c1.requests().len(), 3);
        assert_eq!(out1.next_refresh_seconds, Some(60));
        let s1 = &out1.sections.as_ref().unwrap()[0];
        assert_eq!(s1.items.len(), 2);
        assert!(s1.items.iter().all(|item| !item.changed));
        assert_eq!(
            s1.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("2 rows")
        );

        // Cycle 2: p1 changed (status), p2 removed, p3 added.
        let c2 = ScriptedTransport::new(vec![query_ok(vec![
            page_json("p1", "Alpha2", Some("Done"), None),
            page_json("p3", "Gamma", None, None),
        ])]);
        let out2 = run_fetch_with("token", &ctx, &c2, &mut state);
        assert_eq!(c2.requests().len(), 1);
        assert_eq!(out2.next_refresh_seconds, Some(60));
        let s2 = &out2.sections.as_ref().unwrap()[0];
        assert_eq!(s2.max_rows, Some(6));
        assert_eq!(s2.items.len(), 3);
        assert_eq!(s2.items[0].id.as_deref(), Some("p1"));
        assert_eq!(s2.items[0].text, "Alpha2 Done");
        assert!(s2.items[0].changed);
        assert_eq!(s2.items[0].highlight, devosd::Highlight::Warn);
        assert_eq!(s2.items[1].id.as_deref(), Some("p3"));
        assert_eq!(s2.items[1].text, "Gamma");
        assert!(s2.items[1].changed);
        assert_eq!(s2.items[1].highlight, devosd::Highlight::Ok);
        assert_eq!(s2.items[2].id.as_deref(), Some("p2"));
        assert_eq!(s2.items[2].text, "\u{2212} Beta");
        assert!(s2.items[2].changed);
        assert_eq!(s2.items[2].highlight, devosd::Highlight::Crit);
        assert_eq!(
            s2.summary.as_ref().unwrap().text,
            "2 rows · +1 ~1 \u{2212}1"
        );

        // Cycle 3: unchanged successful fetch -> markers still held (remaining 2 -> 1).
        let c3 = ScriptedTransport::new(vec![query_ok(vec![
            page_json("p1", "Alpha2", Some("Done"), None),
            page_json("p3", "Gamma", None, None),
        ])]);
        let out3 = run_fetch_with("token", &ctx, &c3, &mut state);
        assert_eq!(c3.requests().len(), 1);
        let s3 = &out3.sections.as_ref().unwrap()[0];
        assert_eq!(s3.items.len(), 3);
        assert!(s3.items[2].text.starts_with("\u{2212} "));
        assert!(state
            .schedules
            .get("ds-1")
            .unwrap()
            .markers
            .entries
            .values()
            .all(|marker| marker.remaining == 1));

        // Cycle 4: unchanged successful fetch -> markers expire.
        let c4 = ScriptedTransport::new(vec![query_ok(vec![
            page_json("p1", "Alpha2", Some("Done"), None),
            page_json("p3", "Gamma", None, None),
        ])]);
        let out4 = run_fetch_with("token", &ctx, &c4, &mut state);
        let s4 = &out4.sections.as_ref().unwrap()[0];
        assert_eq!(s4.max_rows, Some(5));
        assert_eq!(s4.items.len(), 2);
        assert!(s4.items.iter().all(|item| !item.changed));
        assert_eq!(
            s4.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("2 rows")
        );

        // Cycle 5: removed page reappears -> marked as added normally.
        let c5 = ScriptedTransport::new(vec![query_ok(vec![
            page_json("p1", "Alpha2", Some("Done"), None),
            page_json("p3", "Gamma", None, None),
            page_json("p2", "Beta", None, None),
        ])]);
        let out5 = run_fetch_with("token", &ctx, &c5, &mut state);
        let s5 = &out5.sections.as_ref().unwrap()[0];
        assert_eq!(s5.items.len(), 3);
        assert_eq!(s5.items[2].id.as_deref(), Some("p2"));
        assert!(s5.items[2].changed);
        assert_eq!(s5.items[2].highlight, devosd::Highlight::Ok);
        assert_eq!(
            s5.summary.as_ref().unwrap().text,
            "3 rows · +1 ~0 \u{2212}0"
        );
    }

    #[test]
    fn config_change_resets_marker_baseline_without_stale_markers() {
        let base_refresh = base_field_key("ds-1", "refresh");
        let base_section = base_field_key("ds-1", "section");
        let base_template = base_field_key("ds-1", "template");
        let mut state = PluginState::default();
        let ctx = context(json!({
            "selected_bases": ["ds-1"],
            base_refresh.clone(): 300
        }));

        let c1 = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", true)]),
            query_ok(vec![page_json("p1", "Alpha", None, None)]),
        ]);
        let out1 = run_fetch_with("token", &ctx, &c1, &mut state);
        assert_eq!(out1.next_refresh_seconds, Some(300));
        assert_eq!(c1.requests().len(), 3);

        // Cycle 2: changed row -> Changed marker active.
        let c2 = ScriptedTransport::new(vec![query_ok(vec![page_json(
            "p1", "Alpha2", None, None,
        )])]);
        let out2 = run_fetch_with("token", &ctx, &c2, &mut state);
        assert_eq!(c2.requests().len(), 1);
        let s2 = &out2.sections.as_ref().unwrap()[0];
        assert!(s2.items[0].changed);
        assert_eq!(s2.items[0].highlight, devosd::Highlight::Warn);
        assert_eq!(
            s2.summary.as_ref().unwrap().text,
            "1 row · +0 ~1 \u{2212}0"
        );

        // Cycle 3: early host refresh (10 virtual seconds) with a section-title-only change:
        // no query is due, markers are cleared because the display config changed.
        state.last_interval_seconds = 10;
        let renamed_ctx = context(json!({
            "selected_bases": ["ds-1"],
            base_refresh.clone(): 300,
            base_section.clone(): "Renamed"
        }));
        let idle = ScriptedTransport::new(Vec::new());
        let out3 = run_fetch_with("token", &renamed_ctx, &idle, &mut state);
        assert!(idle.requests().is_empty());
        assert_eq!(out3.next_refresh_seconds, Some(290));
        let s3 = &out3.sections.as_ref().unwrap()[0];
        assert_eq!(s3.title, "Renamed");
        assert!(!s3.items[0].changed);
        assert_eq!(
            s3.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("1 row")
        );
        let schedule = state.schedules.get("ds-1").unwrap();
        assert!(schedule.snapshot.is_none());
        assert!(schedule.markers.entries.is_empty());

        // Cycle 4: template change (query-affecting) after 290 s -> due query becomes the new
        // baseline; no markers even though the rendered text changed.
        let template_ctx = context(json!({
            "selected_bases": ["ds-1"],
            base_refresh.clone(): 300,
            base_section.clone(): "Renamed",
            base_template: "{title}!"
        }));
        let c4 = ScriptedTransport::new(vec![query_ok(vec![page_json(
            "p1", "Alpha2", None, None,
        )])]);
        let out4 = run_fetch_with("token", &template_ctx, &c4, &mut state);
        assert_eq!(c4.requests().len(), 1);
        let s4 = &out4.sections.as_ref().unwrap()[0];
        assert_eq!(s4.items[0].text, "Alpha2!");
        assert!(!s4.items[0].changed);
        assert_eq!(
            s4.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("1 row")
        );
        assert_eq!(out4.next_refresh_seconds, Some(300));
    }

    #[test]
    fn timeout_error_keeps_cached_rows_and_freezes_change_markers() {
        let token = "token-value-secret";
        let mut state = PluginState::default();
        let ctx = context(json!({ "selected_bases": ["ds-1"] }));
        let c1 = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", true)]),
            query_ok(vec![page_json("p1", "Alpha", None, None)]),
        ]);
        let _ = run_fetch_with(token, &ctx, &c1, &mut state);
        let c2 = ScriptedTransport::new(vec![query_ok(vec![page_json(
            "p1", "Alpha2", None, None,
        )])]);
        let _ = run_fetch_with(token, &ctx, &c2, &mut state);
        assert_eq!(
            state.schedules.get("ds-1").unwrap().markers.entries["p1"].remaining,
            2
        );

        let c3 = ScriptedTransport::new(vec![MockReply::HostError(
            "timeout".to_string(),
            "request timed out after 15s".to_string(),
        )]);
        let output = run_fetch_with(token, &ctx, &c3, &mut state);
        assert_eq!(c3.requests().len(), 1);
        let section = &output.sections.as_ref().unwrap()[0];
        assert!(section.error.is_none());
        assert_eq!(section.items.len(), 1);
        assert_eq!(section.items[0].text, "Alpha2");
        assert!(section.items[0].changed);
        assert_eq!(section.items[0].highlight, devosd::Highlight::Warn);
        let summary = section.summary.as_ref().unwrap();
        assert_eq!(summary.tone, Tone::Crit);
        assert!(summary.text.starts_with("Update failed:"));
        assert!(summary.text.contains("timeout"));
        assert_eq!(
            state.schedules.get("ds-1").unwrap().markers.entries["p1"].remaining,
            2,
            "markers are frozen on error"
        );
        let wire = output_json(&output).to_string();
        assert!(!wire.contains(token));
    }

    #[test]
    fn deselecting_base_evicts_change_markers_and_snapshot() {
        let mut state = PluginState::default();
        let ctx = context(json!({ "selected_bases": ["ds-1"] }));
        let c1 = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", true)]),
            query_ok(vec![page_json("p1", "Alpha", None, None)]),
        ]);
        let _ = run_fetch_with("token", &ctx, &c1, &mut state);
        let c2 = ScriptedTransport::new(vec![query_ok(vec![page_json(
            "p1", "Alpha2", None, None,
        )])]);
        let _ = run_fetch_with("token", &ctx, &c2, &mut state);
        assert!(state
            .schedules
            .get("ds-1")
            .unwrap()
            .markers
            .has_active());
        assert!(state.schedules.get("ds-1").unwrap().snapshot.is_some());

        let empty_ctx = context(json!({}));
        let idle = ScriptedTransport::new(Vec::new());
        let output = run_fetch_with("token", &empty_ctx, &idle, &mut state);
        assert!(idle.requests().is_empty());
        assert!(state.schedules.is_empty());
        assert!(state.metadata.is_empty());
        assert!(output.view.is_some());

        // Reselecting re-fetches evicted metadata + rows and establishes a fresh baseline
        // (no stale markers).
        let c3 = ScriptedTransport::new(vec![
            MockReply::Json(200, ds_entry("ds-1", "Tasks", true)),
            query_ok(vec![page_json("p1", "Alpha2", None, None)]),
        ]);
        let output = run_fetch_with("token", &ctx, &c3, &mut state);
        assert_eq!(c3.requests().len(), 2);
        let section = &output.sections.as_ref().unwrap()[0];
        assert_eq!(section.items.len(), 1);
        assert!(!section.items[0].changed);
        assert_eq!(
            section.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("1 row")
        );
    }

    #[test]
    fn output_budget_enforced_with_markers_and_removed_rows() {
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
        let configs: Vec<BaseConfig> = selected
            .iter()
            .map(|base| parse_base_config(&ctx, base))
            .collect();

        let mut props = Map::new();
        props.insert("Name".to_string(), json!({ "type": "title", "title": {} }));
        for index in 0..80 {
            props.insert(
                format!("Prop_{index:03}_{}", "p".repeat(60)),
                json!({ "type": "rich_text", "rich_text": {} }),
            );
        }
        let properties = Value::Object(props);

        let token = "token";
        let token_fp = token_fingerprint(token);
        let mut state = PluginState::default();
        state.token_fingerprint = Some(token_fp);
        state.connection = Some(CachedConnection {
            token_fingerprint: token_fp,
            state: ConnectionState::Connected { user: bot_user() },
        });
        let entries: Vec<NotionDiscoveredBase> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| NotionDiscoveredBase {
                id: id.clone(),
                title: format!("Worst Case Base {index}"),
                ..Default::default()
            })
            .collect();
        state.discovery = Some(DiscoveryCache {
            token_fingerprint: token_fp,
            entries,
            fetched_cycle: 1,
        });
        state.cycles = 1;
        for (index, id) in ids.iter().enumerate() {
            let meta = parse_data_source_meta(
                id,
                &json!({
                    "object": "data_source",
                    "id": id,
                    "title": [ { "plain_text": format!("Worst Case Base {index}") } ],
                    "properties": properties.clone()
                }),
            )
            .unwrap();
            state.metadata.insert(id.clone(), meta);
        }

        let long_title = "x".repeat(120);
        for (base_index, (base, config)) in selected.iter().zip(configs.iter()).enumerate() {
            let meta = state.metadata.get(&base.id).unwrap();
            let pages: Vec<Page> = (0..50)
                .map(|row| {
                    Page::from_value(&page_json(
                        &format!("page-{base_index:02}-{row:02}-{}", "0".repeat(25)),
                        &long_title,
                        None,
                        None,
                    ))
                    .unwrap()
                })
                .collect();
            let rows = rendered_rows(config, meta, &pages);
            let mut markers = BaseMarkers::default();
            for (id, _text) in &rows {
                markers.entries.insert(
                    id.clone(),
                    RowMarker {
                        kind: MarkerKind::Changed,
                        remaining: 2,
                        removed_text: String::new(),
                    },
                );
            }
            for row in 0..10 {
                markers.entries.insert(
                    format!("gone-{base_index:02}-{row:02}-{}", "9".repeat(25)),
                    RowMarker {
                        kind: MarkerKind::Removed,
                        remaining: 2,
                        removed_text: long_title.clone(),
                    },
                );
            }
            state.schedules.insert(
                base.id.clone(),
                BaseSchedule {
                    fetched_once: true,
                    elapsed_seconds: 0,
                    last_error: None,
                    last_pages: Some(pages),
                    config_fingerprint: config_fingerprint(config),
                    has_config_fingerprint: true,
                    refresh_seconds: config.refresh_seconds,
                    snapshot: Some(RowSnapshot {
                        config_fingerprint: marker_config_fingerprint(config),
                        rows: rows.into_iter().collect(),
                    }),
                    markers,
                },
            );
        }

        let transport = ScriptedTransport::new(Vec::new());
        let output = run_fetch_with(token, &ctx, &transport, &mut state);
        assert!(
            transport.requests().is_empty(),
            "cached non-due cycle makes no API calls"
        );
        let wire = output.to_json(12);
        assert!(
            wire.len() <= OUTPUT_BUDGET_BYTES,
            "serialized output {} exceeds budget {}",
            wire.len(),
            OUTPUT_BUDGET_BYTES
        );
        assert!(wire.len() <= HOST_OUTPUT_LIMIT_BYTES);
        let value: Value = serde_json::from_str(&wire).unwrap();
        assert!(value.get("view").is_none(), "expected sections, not fallback error");
        let sections = value["sections"].as_array().unwrap();
        assert_eq!(sections.len(), 7);
        let total_items: usize = sections
            .iter()
            .map(|section| {
                section["items"]
                    .as_array()
                    .map(Vec::len)
                    .unwrap_or(0)
            })
            .sum();
        assert!(total_items > 0, "some marked rows remain after budget trimming");
        for field in output.settings_schema.as_ref().unwrap() {
            field.validate().unwrap();
        }
    }

    #[test]
    fn backoff_decrement_clamps_elapsed_step_to_last_backoff_interval() {
        let token = "token";
        let ctx = context(json!({ "selected_bases": ["ds-1", "ds-2"] }));
        let (mut state, _selected) = seed_two_cached_bases(token, &ctx);
        state.rate_limit_backoff = 60;
        state.last_backoff_interval = 10;
        state.last_interval_seconds = 600;
        state.rate_limit_message =
            Some("Notion API rate limited (HTTP 429, rate_limited)".to_string());

        let idle = ScriptedTransport::new(Vec::new());
        let output = run_fetch_with(token, &ctx, &idle, &mut state);
        assert!(idle.requests().is_empty());
        assert_eq!(
            state.rate_limit_backoff, 50,
            "only min(600, last_backoff_interval 10) virtual seconds consumed"
        );
        assert_eq!(output.next_refresh_seconds, Some(50));
        assert_eq!(state.last_backoff_interval, 50);

        let resume = ScriptedTransport::new(vec![
            query_ok(vec![page_json("p1", "Updated 1", None, None)]),
            query_ok(vec![page_json("p2", "Updated 2", None, None)]),
        ]);
        let output = run_fetch_with(token, &ctx, &resume, &mut state);
        assert_eq!(state.rate_limit_backoff, 0);
        assert_eq!(resume.requests().len(), 2);
        assert_eq!(output.next_refresh_seconds, Some(60));
    }

    #[test]
    fn rate_limit_on_metadata_retrieval_backs_off_and_resumes() {
        let mut state = PluginState::default();
        let ctx = context(json!({ "selected_bases": ["ds-1"] }));
        let first = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", false)]),
            MockReply::JsonWithHeader(
                429,
                json!({
                    "object": "error",
                    "status": 429,
                    "code": "rate_limited",
                    "message": "Rate limited"
                }),
                "retry-after",
                "20",
            ),
        ]);
        let output = run_fetch_with("token", &ctx, &first, &mut state);
        let requests = first.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].method, "GET");
        assert_eq!(
            requests[2].url,
            "https://api.notion.com/v1/data_sources/ds-1"
        );
        assert_eq!(output.next_refresh_seconds, Some(20));
        assert_eq!(state.rate_limit_backoff, 20);
        let sections = output.sections.as_ref().unwrap();
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].title, "Tasks");
        let error = sections[0].error.as_deref().unwrap();
        assert!(error.contains("rate limited"));
        assert!(error.contains("429"));
        assert!(error.contains("retry in 20s"));
        assert!(!state.schedules.get("ds-1").unwrap().fetched_once);

        let resume = ScriptedTransport::new(vec![
            MockReply::Json(200, ds_entry("ds-1", "Tasks", true)),
            query_ok(vec![page_json("p1", "Recovered", None, None)]),
        ]);
        let output = run_fetch_with("token", &ctx, &resume, &mut state);
        assert_eq!(resume.requests().len(), 2);
        assert_eq!(state.rate_limit_backoff, 0);
        assert_eq!(output.next_refresh_seconds, Some(60));
        let section = &output.sections.as_ref().unwrap()[0];
        assert!(section.error.is_none());
        assert_eq!(section.items[0].text, "Recovered");
    }

    #[test]
    fn discovery_401_marks_token_invalid_and_caches_error() {
        let mut state = PluginState::default();
        let ctx = context(json!({}));
        let first = ScriptedTransport::new(vec![
            users_me_ok(),
            MockReply::Json(
                401,
                json!({
                    "object": "error",
                    "status": 401,
                    "code": "unauthorized",
                    "message": "API token is invalid."
                }),
            ),
        ]);
        let output = run_fetch_with("bad-token", &ctx, &first, &mut state);
        assert_eq!(first.requests().len(), 2);
        let error = output
            .view
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap();
        assert!(error.starts_with("Invalid Notion token"));
        assert!(error.contains("HTTP 401"));
        assert!(error.contains("unauthorized"));
        assert_eq!(output.next_refresh_seconds, Some(60));
        assert!(state.connection.as_ref().is_some_and(|cached| matches!(
            &cached.state,
            ConnectionState::InvalidToken { status: 401, .. }
        )));

        let second = ScriptedTransport::new(Vec::new());
        let output = run_fetch_with("bad-token", &ctx, &second, &mut state);
        assert!(second.requests().is_empty());
        assert!(output
            .view
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap()
            .starts_with("Invalid Notion token"));
    }

    #[test]
    fn cached_backoff_output_handles_meta_without_pages_and_missing_meta_bases() {
        let token = "token";
        let token_fp = token_fingerprint(token);
        let ctx = context(json!({ "selected_bases": ["ds-1", "ds-2"] }));
        let mut state = PluginState::default();
        state.token_fingerprint = Some(token_fp);
        state.connection = Some(CachedConnection {
            token_fingerprint: token_fp,
            state: ConnectionState::Connected { user: bot_user() },
        });
        state.discovery = Some(DiscoveryCache {
            token_fingerprint: token_fp,
            entries: vec![
                NotionDiscoveredBase {
                    id: "ds-1".to_string(),
                    title: "Tasks".to_string(),
                    ..Default::default()
                },
                NotionDiscoveredBase {
                    id: "ds-2".to_string(),
                    title: "Projects".to_string(),
                    ..Default::default()
                },
            ],
            fetched_cycle: 1,
        });
        state.cycles = 1;
        state.metadata.insert(
            "ds-1".to_string(),
            parse_data_source_meta("ds-1", &ds_entry("ds-1", "Tasks", true)).unwrap(),
        );
        state.schedules.insert(
            "ds-1".to_string(),
            BaseSchedule {
                last_error: Some("Could not query Notion data source: HTTP 500".to_string()),
                refresh_seconds: 60,
                ..BaseSchedule::default()
            },
        );
        state.schedules.insert(
            "ds-2".to_string(),
            BaseSchedule {
                refresh_seconds: 60,
                ..BaseSchedule::default()
            },
        );
        state.rate_limit_backoff = 20;
        state.last_backoff_interval = 20;
        state.rate_limit_message =
            Some("Notion API rate limited (HTTP 429, rate_limited)".to_string());
        state.last_interval_seconds = 0;

        let idle = ScriptedTransport::new(Vec::new());
        let output = run_fetch_with(token, &ctx, &idle, &mut state);
        assert!(idle.requests().is_empty());
        assert_eq!(output.next_refresh_seconds, Some(20));
        let sections = output.sections.as_ref().unwrap();
        assert_eq!(sections.len(), 2);

        // Base with metadata but no cached pages: previous error shown.
        assert_eq!(sections[0].title, "Tasks");
        let error0 = sections[0].error.as_deref().unwrap();
        assert!(error0.contains("HTTP 500"));
        assert!(sections[0].items.is_empty());

        // Base without metadata: rate-limit error text.
        assert_eq!(sections[1].title, "Projects");
        let error1 = sections[1].error.as_deref().unwrap();
        assert!(error1.contains("429"));
        assert!(error1.contains("retry in 20s"));
        assert!(sections[1].items.is_empty());
    }

    #[test]
    fn repeated_429_after_resume_keeps_backing_off_then_recovers() {
        let mut state = PluginState::default();
        let ctx = context(json!({ "selected_bases": ["ds-1"] }));
        let c1 = ScriptedTransport::new(vec![
            users_me_ok(),
            search_ok(vec![ds_entry("ds-1", "Tasks", true)]),
            query_ok(vec![page_json("p1", "Alpha", None, None)]),
        ]);
        let out1 = run_fetch_with("token", &ctx, &c1, &mut state);
        assert_eq!(out1.next_refresh_seconds, Some(60));
        let rate_body = json!({
            "object": "error",
            "status": 429,
            "code": "rate_limited",
            "message": "Rate limited"
        });

        let c2 = ScriptedTransport::new(vec![MockReply::JsonWithHeader(
            429,
            rate_body.clone(),
            "retry-after",
            "12",
        )]);
        let out2 = run_fetch_with("token", &ctx, &c2, &mut state);
        assert_eq!(c2.requests().len(), 1);
        assert_eq!(out2.next_refresh_seconds, Some(12));
        assert_eq!(state.rate_limit_backoff, 12);
        let s2 = &out2.sections.as_ref().unwrap()[0];
        assert_eq!(s2.items[0].text, "Alpha");
        assert!(s2
            .summary
            .as_ref()
            .unwrap()
            .text
            .contains("retry in 12s"));

        // Backoff expires -> same due base is retried and hits a second 429.
        let c3 = ScriptedTransport::new(vec![MockReply::JsonWithHeader(
            429,
            rate_body,
            "retry-after",
            "25",
        )]);
        let out3 = run_fetch_with("token", &ctx, &c3, &mut state);
        assert_eq!(c3.requests().len(), 1);
        assert_eq!(out3.next_refresh_seconds, Some(25));
        assert_eq!(state.rate_limit_backoff, 25);
        let s3 = &out3.sections.as_ref().unwrap()[0];
        assert_eq!(s3.items.len(), 1);
        assert!(s3
            .summary
            .as_ref()
            .unwrap()
            .text
            .contains("retry in 25s"));

        let c4 = ScriptedTransport::new(vec![query_ok(vec![page_json(
            "p1",
            "Updated 1",
            None,
            None,
        )])]);
        let out4 = run_fetch_with("token", &ctx, &c4, &mut state);
        assert_eq!(c4.requests().len(), 1);
        assert_eq!(state.rate_limit_backoff, 0);
        assert_eq!(out4.next_refresh_seconds, Some(60));
        let s4 = &out4.sections.as_ref().unwrap()[0];
        assert_eq!(s4.items[0].text, "Updated 1");
        assert_eq!(s4.summary.as_ref().unwrap().tone, Tone::Neutral);
    }
}
