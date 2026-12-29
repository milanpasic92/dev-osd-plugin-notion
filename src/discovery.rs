//! Notion database discovery (`POST /v1/search`) and data source metadata parsing.
//!
//! Pinned API version `2026-12-01` uses the 2025-09-03 data-source split: search filters
//! `{ "property": "object", "value": "data_source" }` and returns `data_source` objects with
//! `id`, `title` (rich text array), `url` and `properties` (full property schema). Search
//! pagination uses `start_cursor` / `page_size` (100) with `has_more` / `next_cursor`.

use crate::api::{ApiError, HttpTransport, NotionClient, RequestBudget};
use crate::model::Page;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// `page_size` sent to `/v1/search`.
pub const SEARCH_PAGE_SIZE: u32 = 100;
/// Maximum number of `/v1/search` pages fetched per discovery refresh.
pub const MAX_DISCOVERY_PAGES: usize = 10;

/// One property of a data source schema (name, Notion type and select/status/multi-select
/// option names when present).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PropertyMeta {
    /// Property name (schema key; Notion property names are unique).
    pub name: String,
    /// Notion property type (`title`, `rich_text`, `status`, `select`, `date`, ...).
    pub kind: String,
    /// Option names for `select` / `status` / `multi_select` properties.
    pub options: Vec<String>,
}

/// Cached schema metadata of one Notion data source.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DataSourceMeta {
    /// Data source ID.
    pub id: String,
    /// Data source title (`""` when the response has none).
    pub title: String,
    /// Properties sorted deterministically by name.
    pub properties: Vec<PropertyMeta>,
}

impl DataSourceMeta {
    /// Exact (case-sensitive) property lookup by name.
    pub fn property(&self, name: &str) -> Option<&PropertyMeta> {
        self.properties.iter().find(|property| property.name == name)
    }

    /// Case-insensitive property lookup by name (first match in sorted order).
    pub fn property_ignore_case(&self, name: &str) -> Option<&PropertyMeta> {
        let needle = name.to_lowercase();
        self.properties
            .iter()
            .find(|property| property.name.to_lowercase() == needle)
    }

    /// Names of all `title`-typed properties (sorted by property name).
    pub fn title_property_names(&self) -> Vec<&str> {
        self.properties
            .iter()
            .filter(|property| property.kind == "title")
            .map(|property| property.name.as_str())
            .collect()
    }

    /// First `title`-typed property name, used as the default title property.
    pub fn first_title_property(&self) -> Option<&str> {
        self.title_property_names().into_iter().next()
    }

    /// First property with the given Notion type (sorted by property name).
    pub fn first_property_of_kind(&self, kind: &str) -> Option<&PropertyMeta> {
        self.properties.iter().find(|property| property.kind == kind)
    }
}

/// One discovered Notion data source returned by search.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiscoveredBase {
    /// Data source ID (used as the multiselect option value and in query paths).
    pub id: String,
    /// Plain-text title (`""` when absent).
    pub title: String,
    /// Notion URL when returned by search.
    pub url: String,
    /// Notion object kind (`data_source`, or `database` when a database result was tolerated).
    pub object: String,
    /// Property metadata parsed from search results (full property schema is included by the
    /// API; tolerate responses without it).
    pub meta: Option<DataSourceMeta>,
}

/// One parsed page of `POST /v1/search` results.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchPage {
    /// Data source entries found on this page (pages and unknown objects are ignored).
    pub results: Vec<DiscoveredBase>,
    /// Whether Notion reports more pages.
    pub has_more: bool,
    /// Opaque next-page cursor when present.
    pub next_cursor: Option<String>,
}

/// Outcome of a full paginated discovery refresh.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiscoveryOutcome {
    /// Deduplicated entries sorted deterministically by lowercase title, then ID.
    pub entries: Vec<DiscoveredBase>,
    /// Number of `/v1/search` pages fetched.
    pub pages_fetched: usize,
    /// True when pagination stopped at the page cap while `has_more` was still true.
    pub truncated: bool,
}

/// Incremental paginated `/v1/search` state so discovery can span multiple fetch cycles within
/// the per-cycle request budget (WASM has no clock/sleep; pages are resumed across cycles).
///
/// Only small entry fields (id/title/url/object) are retained for all discovered data sources;
/// full property-schema `meta` is kept only for the `wanted_meta` IDs (the currently selected
/// bases, at most 7) to bound memory across pages. All other entries have `meta = None` at insert
/// and in outcomes; wanted metadata is attached again in [`Self::partial_entries`].
#[derive(Debug, Clone, Default)]
pub struct DiscoveryPager {
    cursor: Option<String>,
    by_id: BTreeMap<String, DiscoveredBase>,
    meta_by_id: BTreeMap<String, DataSourceMeta>,
    wanted_meta: BTreeSet<String>,
    pages_fetched: usize,
    complete: bool,
    truncated: bool,
}

impl DiscoveryPager {
    /// Starts a fresh search pager that keeps no property metadata for any entry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a fresh search pager that retains property metadata only for `ids` (the selected
    /// bases); metadata for all other discovered entries is stripped at insert time.
    pub fn with_wanted_meta(ids: impl IntoIterator<Item = String>) -> Self {
        Self {
            wanted_meta: ids.into_iter().collect(),
            ..Self::default()
        }
    }

    /// Whether all pages (or the page cap) have been fetched.
    #[allow(dead_code)]
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// Entries accumulated so far, deduplicated and sorted deterministically (title, then ID),
    /// with property metadata attached only for the `wanted_meta` (selected) IDs.
    pub fn partial_entries(&self) -> Vec<DiscoveredBase> {
        let mut entries: Vec<DiscoveredBase> = self
            .by_id
            .values()
            .cloned()
            .map(|mut entry| {
                entry.meta = self
                    .wanted_meta
                    .contains(&entry.id)
                    .then(|| self.meta_by_id.get(&entry.id).cloned())
                    .flatten();
                entry
            })
            .collect();
        sort_discovered(&mut entries);
        entries
    }

    /// Fetches search pages while the request `budget` allows, up to `max_pages` pages total.
    ///
    /// Returns `Ok(Some(outcome))` when discovery is complete (all pages, page cap, cursor loop
    /// guard, or error-free end) and `Ok(None)` when the cycle budget was exhausted while more
    /// pages remain (call [`Self::step`] again next cycle to resume from the saved cursor).
    pub fn step<T: HttpTransport>(
        &mut self,
        client: &NotionClient<'_, T>,
        max_pages: usize,
        budget: &mut RequestBudget,
    ) -> Result<Option<DiscoveryOutcome>, ApiError> {
        if self.complete {
            return Ok(Some(self.outcome()));
        }
        let max_pages = max_pages.max(1);
        loop {
            if !budget.consume() {
                return Ok(None);
            }
            let mut body = Map::new();
            body.insert(
                "filter".to_string(),
                serde_json::json!({ "property": "object", "value": "data_source" }),
            );
            body.insert(
                "page_size".to_string(),
                serde_json::json!(SEARCH_PAGE_SIZE),
            );
            if let Some(cursor_value) = &self.cursor {
                body.insert("start_cursor".to_string(), serde_json::json!(cursor_value));
            }

            let value = client.search(&Value::Object(body))?;
            self.pages_fetched += 1;
            let page = parse_search_page(&value)?;
            for mut entry in page.results {
                // Bound pager memory: never retain property schemas for unselected entries; keep
                // selected entries' metadata in a separate small map and strip it from the entry.
                let meta = if self.wanted_meta.contains(&entry.id) {
                    entry.meta.take()
                } else {
                    entry.meta = None;
                    None
                };
                if let Some(meta) = meta {
                    self.meta_by_id.entry(entry.id.clone()).or_insert(meta);
                }
                match self.by_id.get_mut(&entry.id) {
                    Some(existing) => {
                        if existing.title.trim().is_empty() && !entry.title.trim().is_empty() {
                            existing.title = entry.title;
                        }
                        if existing.url.trim().is_empty() && !entry.url.trim().is_empty() {
                            existing.url = entry.url;
                        }
                    }
                    None => {
                        self.by_id.insert(entry.id.clone(), entry);
                    }
                }
            }

            if !page.has_more {
                self.complete = true;
                break;
            }
            let Some(next_cursor) = page.next_cursor else {
                self.complete = true;
                break;
            };
            if self.pages_fetched >= max_pages {
                self.truncated = true;
                self.complete = true;
                break;
            }
            if self.cursor.as_deref() == Some(next_cursor.as_str()) {
                self.complete = true;
                break;
            }
            self.cursor = Some(next_cursor);
        }
        Ok(Some(self.outcome()))
    }

    fn outcome(&self) -> DiscoveryOutcome {
        DiscoveryOutcome {
            entries: self.partial_entries(),
            pages_fetched: self.pages_fetched,
            truncated: self.truncated,
        }
    }
}

fn sort_discovered(entries: &mut [DiscoveredBase]) {
    entries.sort_by(|a, b| {
        let left = a.title.trim().to_lowercase();
        let right = b.title.trim().to_lowercase();
        left.cmp(&right).then_with(|| a.id.cmp(&b.id))
    });
}

/// Runs a paginated `/v1/search` for data sources (max `max_pages` pages, deduplicated by ID,
/// sorted by title/id) without a request budget (used by direct callers/tests).
#[allow(dead_code)]
pub fn discover_bases<T: HttpTransport>(
    client: &NotionClient<'_, T>,
    max_pages: usize,
) -> Result<DiscoveryOutcome, ApiError> {
    let mut pager = DiscoveryPager::new();
    let mut budget = RequestBudget::new(u32::MAX);
    loop {
        match pager.step(client, max_pages, &mut budget)? {
            Some(outcome) => return Ok(outcome),
            None => continue,
        }
    }
}

/// Parses one `/v1/search` response page.
pub fn parse_search_page(value: &Value) -> Result<SearchPage, ApiError> {
    let object = value
        .as_object()
        .ok_or_else(|| ApiError::Parse("search response is not a JSON object".to_string()))?;
    if let Some(kind) = object.get("object").and_then(Value::as_str) {
        if kind != "list" {
            return Err(ApiError::Parse(format!(
                "search response object '{kind}' is not 'list'"
            )));
        }
    }
    let results = object
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::Parse("search response is missing 'results' array".to_string()))?;

    let mut entries = Vec::new();
    for item in results {
        let Some(item_object) = item.as_object() else {
            continue;
        };
        let kind = item_object.get("object").and_then(Value::as_str).unwrap_or("");
        match kind {
            "data_source" => {
                if let Some(entry) = parse_data_source_entry(item_object, "data_source", "") {
                    entries.push(entry);
                }
            }
            "database" => {
                let mut expanded = Vec::new();
                let database_title = title_from_object(item_object);
                if let Some(data_sources) = item_object
                    .get("data_sources")
                    .and_then(Value::as_array)
                {
                    for data_source in data_sources {
                        if let Some(data_source_object) = data_source.as_object() {
                            if let Some(entry) = parse_data_source_entry(
                                data_source_object,
                                "data_source",
                                &database_title,
                            ) {
                                expanded.push(entry);
                            }
                        }
                    }
                }
                if expanded.is_empty() {
                    if let Some(entry) = parse_data_source_entry(item_object, "database", "") {
                        entries.push(entry);
                    }
                } else {
                    entries.extend(expanded);
                }
            }
            _ => {}
        }
    }

    let has_more = object
        .get("has_more")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let next_cursor = object
        .get("next_cursor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_string);

    Ok(SearchPage {
        results: entries,
        has_more,
        next_cursor,
    })
}

fn parse_data_source_entry(
    object: &Map<String, Value>,
    kind: &str,
    fallback_title: &str,
) -> Option<DiscoveredBase> {
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?
        .to_string();
    let mut title = title_from_object(object);
    if title.trim().is_empty() && !fallback_title.trim().is_empty() {
        title = fallback_title.trim().to_string();
    }
    let url = object
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let meta = object
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| meta_from_properties(&id, &title, properties));
    Some(DiscoveredBase {
        id,
        title,
        url,
        object: kind.to_string(),
        meta,
    })
}

/// Parses `GET /v1/data_sources/{id}` (or a full data source object from search) into schema
/// metadata.
pub fn parse_data_source_meta(id: &str, value: &Value) -> Result<DataSourceMeta, ApiError> {
    let object = value
        .as_object()
        .ok_or_else(|| ApiError::Parse("data source response is not a JSON object".to_string()))?;
    if let Some(kind) = object.get("object").and_then(Value::as_str) {
        if kind != "data_source" {
            return Err(ApiError::Parse(format!(
                "expected Notion object 'data_source', got '{kind}'"
            )));
        }
    }
    let properties = object
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| ApiError::Parse("data source response is missing 'properties' object".to_string()))?;
    let title = title_from_object(object);
    Ok(meta_from_properties(id, &title, properties))
}

fn meta_from_properties(
    id: &str,
    title: &str,
    properties: &Map<String, Value>,
) -> DataSourceMeta {
    let mut property_entries: Vec<(String, &Value)> = properties
        .iter()
        .map(|(name, config)| (name.clone(), config))
        .collect();
    property_entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::with_capacity(property_entries.len());
    for (name, config) in property_entries {
        let kind = config
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let options = extract_options(config, &kind);
        out.push(PropertyMeta {
            name,
            kind,
            options,
        });
    }
    DataSourceMeta {
        id: id.to_string(),
        title: title.to_string(),
        properties: out,
    }
}

fn extract_options(config: &Value, kind: &str) -> Vec<String> {
    if !matches!(kind, "select" | "status" | "multi_select") {
        return Vec::new();
    }
    let Some(options) = config
        .get(kind)
        .and_then(Value::as_object)
        .and_then(|payload| payload.get("options"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut seen = BTreeMap::new();
    let mut names = Vec::new();
    for option in options {
        let Some(name) = option
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        if seen.insert(name.to_string(), ()).is_none() {
            names.push(name.to_string());
        }
    }
    names
}

fn title_from_object(object: &Map<String, Value>) -> String {
    for key in ["title", "name"] {
        if let Some(value) = object.get(key) {
            let text = rich_text_plain(value);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

/// Concatenates Notion rich text items into plain text (also accepts a plain string).
pub fn rich_text_plain(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_string();
    }
    let Some(items) = value.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        if let Some(plain) = object.get("plain_text").and_then(Value::as_str) {
            out.push_str(plain);
            continue;
        }
        if let Some(content) = object
            .get("text")
            .and_then(|text| text.get("content"))
            .and_then(Value::as_str)
        {
            out.push_str(content);
            continue;
        }
        if let Some(expression) = object
            .get("equation")
            .and_then(|equation| equation.get("expression"))
            .and_then(Value::as_str)
        {
            out.push_str(expression);
        }
    }
    out
}

/// Parses `POST /v1/data_sources/{id}/query` results into pages (non-page children such as
/// wiki data sources are skipped).
pub fn parse_query_pages(value: &Value) -> Result<Vec<Page>, ApiError> {
    let object = value
        .as_object()
        .ok_or_else(|| ApiError::Parse("query response is not a JSON object".to_string()))?;
    if let Some(kind) = object.get("object").and_then(Value::as_str) {
        if kind != "list" {
            return Err(ApiError::Parse(format!(
                "query response object '{kind}' is not 'list'"
            )));
        }
    }
    let results = object
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::Parse("query response is missing 'results' array".to_string()))?;
    let mut pages = Vec::new();
    for result in results {
        if let Some(kind) = result.get("object").and_then(Value::as_str) {
            if kind != "page" {
                continue;
            }
        }
        pages.push(Page::from_value(result)?);
    }
    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{MockReply, ScriptedTransport};
    use serde_json::json;

    #[test]
    fn parses_data_sources_tolerates_database_results_and_ignores_pages() {
        let page = json!({
            "object": "list",
            "has_more": true,
            "next_cursor": "cursor-1",
            "results": [
                {
                    "object": "data_source",
                    "id": "ds-2",
                    "title": [{ "plain_text": "Tasks", "text": { "content": "Tasks" } }],
                    "url": "https://www.notion.so/ds2",
                    "properties": {
                        "Name": { "type": "title", "title": {} },
                        "Status": {
                            "type": "status",
                            "status": { "options": [ { "name": "Todo" }, { "name": "Done" } ] }
                        }
                    }
                },
                {
                    "object": "page",
                    "id": "page-1",
                    "properties": {}
                },
                {
                    "object": "database",
                    "id": "db-1",
                    "title": [{ "plain_text": "Projects DB" }],
                    "data_sources": [
                        { "id": "ds-1", "name": "Projects", "url": "https://www.notion.so/ds1" }
                    ]
                },
                {
                    "object": "database",
                    "id": "db-2",
                    "title": [{ "plain_text": "Legacy DB" }],
                    "url": "https://www.notion.so/db2"
                },
                { "object": "data_source", "title": "missing id" }
            ]
        });
        let parsed = parse_search_page(&page).unwrap();
        assert!(parsed.has_more);
        assert_eq!(parsed.next_cursor.as_deref(), Some("cursor-1"));
        assert_eq!(parsed.results.len(), 3);

        let tasks = &parsed.results[0];
        assert_eq!(tasks.id, "ds-2");
        assert_eq!(tasks.title, "Tasks");
        assert_eq!(tasks.url, "https://www.notion.so/ds2");
        assert_eq!(tasks.object, "data_source");
        let meta = tasks.meta.as_ref().unwrap();
        assert_eq!(meta.title, "Tasks");
        assert_eq!(meta.title_property_names(), vec!["Name"]);
        assert_eq!(meta.property("Status").unwrap().kind, "status");
        assert_eq!(
            meta.property("Status").unwrap().options,
            vec!["Todo", "Done"]
        );

        let projects = &parsed.results[1];
        assert_eq!(projects.id, "ds-1");
        assert_eq!(projects.title, "Projects");
        assert_eq!(projects.object, "data_source");

        let legacy = &parsed.results[2];
        assert_eq!(legacy.id, "db-2");
        assert_eq!(legacy.title, "Legacy DB");
        assert_eq!(legacy.object, "database");
    }

    #[test]
    fn search_paginates_dedupes_and_sorts_deterministically() {
        let transport = ScriptedTransport::new(vec![
            MockReply::Json(
                200,
                json!({
                    "object": "list",
                    "has_more": true,
                    "next_cursor": "cursor-1",
                    "results": [
                        { "object": "data_source", "id": "ds-b", "title": [{ "plain_text": "Zeta" }] },
                        { "object": "data_source", "id": "ds-dup", "title": [{ "plain_text": "Beta" }] }
                    ]
                }),
            ),
            MockReply::Json(
                200,
                json!({
                    "object": "list",
                    "has_more": false,
                    "next_cursor": null,
                    "results": [
                        { "object": "data_source", "id": "ds-a", "title": [{ "plain_text": "alpha" }], "url": "https://notion.so/a" },
                        { "object": "data_source", "id": "ds-dup", "title": [{ "plain_text": "Beta" }], "url": "https://notion.so/dup" }
                    ]
                }),
            ),
        ]);
        let client = NotionClient::new("tok", &transport);
        let outcome = discover_bases(&client, MAX_DISCOVERY_PAGES).unwrap();
        assert_eq!(outcome.pages_fetched, 2);
        assert!(!outcome.truncated);
        let ids: Vec<&str> = outcome.entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, vec!["ds-a", "ds-dup", "ds-b"]);
        let dup = outcome.entries.iter().find(|entry| entry.id == "ds-dup").unwrap();
        assert_eq!(dup.url, "https://notion.so/dup");

        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        let first = requests[0].body.as_deref().unwrap();
        let first_json: Value = serde_json::from_str(first).unwrap();
        assert_eq!(
            first_json["filter"],
            json!({ "property": "object", "value": "data_source" })
        );
        assert_eq!(first_json["page_size"], 100);
        assert!(first_json.get("start_cursor").is_none());
        assert_eq!(requests[0].url, "https://api.notion.com/v1/search");
        let second_json: Value =
            serde_json::from_str(requests[1].body.as_deref().unwrap()).unwrap();
        assert_eq!(second_json["start_cursor"], "cursor-1");
    }

    #[test]
    fn search_caps_pages_and_reports_truncated() {
        let transport = ScriptedTransport::new(vec![
            MockReply::Json(
                200,
                json!({
                    "object": "list",
                    "has_more": true,
                    "next_cursor": "c1",
                    "results": [],
                }),
            ),
            MockReply::Json(
                200,
                json!({
                    "object": "list",
                    "has_more": true,
                    "next_cursor": "c2",
                    "results": [],
                }),
            ),
        ]);
        let client = NotionClient::new("tok", &transport);
        let outcome = discover_bases(&client, 2).unwrap();
        assert_eq!(outcome.pages_fetched, 2);
        assert!(outcome.truncated);
        assert_eq!(transport.requests().len(), 2);
    }

    #[test]
    fn search_propagates_permission_and_shape_errors() {
        let transport = ScriptedTransport::new(vec![MockReply::Json(
            403,
            json!({
                "object": "error",
                "status": 403,
                "code": "restricted_resource",
                "message": "Insufficient permissions for search."
            }),
        )]);
        let client = NotionClient::new("tok", &transport);
        let error = discover_bases(&client, MAX_DISCOVERY_PAGES).unwrap_err();
        match &error {
            ApiError::Auth { status, code, message } => {
                assert_eq!(*status, 403);
                assert_eq!(code, "restricted_resource");
                assert!(message.contains("Insufficient permissions"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(error.is_auth());
        assert_eq!(error.status(), Some(403));
        assert!(!error.to_string().contains("tok"));

        let transport = ScriptedTransport::new(vec![MockReply::Json(
            200,
            json!({ "object": "list" }),
        )]);
        let client = NotionClient::new("tok", &transport);
        let error = discover_bases(&client, MAX_DISCOVERY_PAGES).unwrap_err();
        assert!(matches!(error, ApiError::Parse(_)));
        assert!(error.to_string().contains("results"));
    }

    #[test]
    fn discovery_pager_resumes_across_cycles_within_request_budget() {
        let transport = ScriptedTransport::new(vec![
            MockReply::Json(
                200,
                json!({
                    "object": "list",
                    "has_more": true,
                    "next_cursor": "c1",
                    "results": [
                        { "object": "data_source", "id": "ds-2", "title": [{ "plain_text": "Beta" }] }
                    ]
                }),
            ),
            MockReply::Json(
                200,
                json!({
                    "object": "list",
                    "has_more": true,
                    "next_cursor": "c2",
                    "results": [
                        { "object": "data_source", "id": "ds-1", "title": [{ "plain_text": "Alpha" }] }
                    ]
                }),
            ),
            MockReply::Json(
                200,
                json!({
                    "object": "list",
                    "has_more": false,
                    "next_cursor": null,
                    "results": [
                        { "object": "data_source", "id": "ds-3", "title": [{ "plain_text": "Gamma" }] }
                    ]
                }),
            ),
        ]);
        let client = NotionClient::new("tok", &transport);
        let mut pager = DiscoveryPager::new();
        assert!(!pager.is_complete());

        // Budget of 1 request per cycle: one page per step, partial entries accumulate.
        let mut budget = RequestBudget::new(1);
        assert!(pager
            .step(&client, MAX_DISCOVERY_PAGES, &mut budget)
            .unwrap()
            .is_none());
        assert!(budget.exhausted());
        let partial: Vec<String> = pager
            .partial_entries()
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(partial, vec!["ds-2"]);
        assert_eq!(transport.requests().len(), 1);

        let mut budget = RequestBudget::new(1);
        assert!(pager
            .step(&client, MAX_DISCOVERY_PAGES, &mut budget)
            .unwrap()
            .is_none());
        assert_eq!(transport.requests().len(), 2);
        let second_request: Value =
            serde_json::from_str(transport.requests()[1].body.as_deref().unwrap()).unwrap();
        assert_eq!(second_request["start_cursor"], "c1");

        let mut budget = RequestBudget::new(1);
        let outcome = pager
            .step(&client, MAX_DISCOVERY_PAGES, &mut budget)
            .unwrap()
            .expect("third page completes discovery");
        assert!(pager.is_complete());
        let ids: Vec<&str> = outcome
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(ids, vec!["ds-1", "ds-2", "ds-3"]);
        assert_eq!(outcome.pages_fetched, 3);
        assert!(!outcome.truncated);
        assert_eq!(transport.requests().len(), 3);
        let third_request: Value =
            serde_json::from_str(transport.requests()[2].body.as_deref().unwrap()).unwrap();
        assert_eq!(third_request["start_cursor"], "c2");
    }

    #[test]
    fn discovery_pager_keeps_metadata_only_for_wanted_selected_ids() {
        let transport = ScriptedTransport::new(vec![MockReply::Json(
            200,
            json!({
                "object": "list",
                "has_more": false,
                "next_cursor": null,
                "results": [
                    {
                        "object": "data_source",
                        "id": "ds-1",
                        "title": [ { "plain_text": "Tasks" } ],
                        "properties": {
                            "Name": { "type": "title", "title": {} },
                            "Status": { "type": "status", "status": { "options": [ { "name": "Done" } ] } }
                        }
                    },
                    {
                        "object": "data_source",
                        "id": "ds-2",
                        "title": [ { "plain_text": "Projects" } ],
                        "properties": {
                            "Name": { "type": "title", "title": {} },
                            "Due": { "type": "date", "date": {} }
                        }
                    }
                ]
            }),
        )]);
        let client = NotionClient::new("tok", &transport);
        let mut pager = DiscoveryPager::with_wanted_meta(vec!["ds-1".to_string()]);
        let mut budget = RequestBudget::new(3);
        let outcome = pager
            .step(&client, MAX_DISCOVERY_PAGES, &mut budget)
            .unwrap()
            .expect("discovery complete");
        assert_eq!(outcome.entries.len(), 2);
        let tasks = outcome
            .entries
            .iter()
            .find(|entry| entry.id == "ds-1")
            .unwrap();
        let meta = tasks.meta.as_ref().expect("selected base metadata attached");
        assert_eq!(meta.title_property_names(), vec!["Name"]);
        assert_eq!(meta.property("Status").unwrap().options, vec!["Done"]);
        let projects = outcome
            .entries
            .iter()
            .find(|entry| entry.id == "ds-2")
            .unwrap();
        assert!(
            projects.meta.is_none(),
            "unselected entry metadata is stripped at insert"
        );

        let partial = pager.partial_entries();
        assert!(partial
            .iter()
            .find(|entry| entry.id == "ds-1")
            .unwrap()
            .meta
            .is_some());
        assert!(partial
            .iter()
            .find(|entry| entry.id == "ds-2")
            .unwrap()
            .meta
            .is_none());
    }

    #[test]
    fn parses_data_source_metadata_options_and_sorted_properties() {
        let value = json!({
            "object": "data_source",
            "id": "ds-1",
            "title": [{ "plain_text": "Tasks" }],
            "properties": {
                "Zeta": { "type": "rich_text", "rich_text": {} },
                "Name": { "type": "title", "title": {} },
                "Status": {
                    "type": "status",
                    "status": { "options": [ { "name": "Todo" }, { "name": "Done" }, { "name": "Todo" } ] }
                },
                "Priority": {
                    "type": "select",
                    "select": { "options": [ { "name": "High" }, { "name": "Low" } ] }
                },
                "Tags": {
                    "type": "multi_select",
                    "multi_select": { "options": [ { "name": "urgent" } ] }
                },
                "Due": { "type": "date", "date": {} }
            }
        });
        let meta = parse_data_source_meta("ds-1", &value).unwrap();
        assert_eq!(meta.id, "ds-1");
        assert_eq!(meta.title, "Tasks");
        let names: Vec<&str> = meta.properties.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["Due", "Name", "Priority", "Status", "Tags", "Zeta"]);
        assert_eq!(meta.title_property_names(), vec!["Name"]);
        assert_eq!(meta.first_title_property(), Some("Name"));
        assert_eq!(meta.first_property_of_kind("date").unwrap().name, "Due");
        assert_eq!(meta.property("Status").unwrap().options, vec!["Todo", "Done"]);
        assert_eq!(meta.property("Priority").unwrap().options, vec!["High", "Low"]);
        assert_eq!(meta.property("Tags").unwrap().options, vec!["urgent"]);
        assert_eq!(meta.property_ignore_case("status").unwrap().name, "Status");
        assert!(meta.property("status").is_none());

        assert!(matches!(
            parse_data_source_meta("ds-1", &json!({"object":"data_source","id":"ds-1"})),
            Err(ApiError::Parse(_))
        ));
        assert!(matches!(
            parse_data_source_meta("ds-1", &json!({"object":"page","id":"p1","properties":{}})),
            Err(ApiError::Parse(_))
        ));
    }

    #[test]
    fn query_response_parses_pages_and_skips_non_page_children() {
        let value = json!({
            "object": "list",
            "results": [
                {
                    "object": "page",
                    "id": "p1",
                    "properties": {
                        "Name": { "type": "title", "title": [ { "plain_text": "Task one" } ] }
                    }
                },
                { "object": "data_source", "id": "child-ds" },
                {
                    "object": "page",
                    "id": "p2",
                    "properties": {}
                }
            ]
        });
        let pages = parse_query_pages(&value).unwrap();
        let ids: Vec<&str> = pages.iter().map(|page| page.id.as_str()).collect();
        assert_eq!(ids, vec!["p1", "p2"]);
        assert_eq!(pages[0].title(), "Task one");

        assert!(matches!(
            parse_query_pages(&json!({"object":"list"})),
            Err(ApiError::Parse(_))
        ));
        assert!(matches!(
            parse_query_pages(&json!({"object":"list","results":[{"object":"page"}]})),
            Err(ApiError::Parse(_))
        ));
    }
}
