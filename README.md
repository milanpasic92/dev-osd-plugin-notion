# dev-osd-plugin-notion

Notion integration for **DevOsd** — a sandboxed WASM plugin (plugin model v2, host ABI `2.0.0`,
output ABI 2.x additive `sections` + `Section.collapsed`) that connects to the Notion API with
an Internal Integration / connection token and renders selected Notion databases (data sources)
as collapsible OSD tables.

Current version: **0.2.0** (OSD-90 / UI polish run):
- Separate host-owned **WebView2 settings window** (`settingsEntry: "web/settings.html"`) with a
  datatable-style configuration UI: token status/set/clear/Test, database discovery via
  `POST /v1/search`, per-base title property, all-property column checkboxes, clickable column
  headers for **multiple sorts** and **multiple AND filters**, section title, row limit, refresh
  interval, sample **preview rows** (explicit 1-call preview fetch), and Save & Apply.
- The dynamic `settingsSchema` form, typed row templates (`_template`) and per-base flat
  `base_*` settings keys from 0.1.0 are removed. Old v0.1.0 keys are ignored cleanly; the
  settings page writes a single `notion_config` JSON setting.
- One OSD `Section` per selected database, **collapsed by default** (`"collapsed": true`) with
  the host-rendered ▾/▸ toggle; errors remain visible while collapsed.
- Rows are `title + enabled columns` in schema order separated by two spaces, truncated to 120
  characters with `…`.
- Keeps pinned `Notion-Version: 2026-12-01`, per-cycle request budget (≤3 API calls), default
  60 s refresh, in-memory cache, HTTP 429 `Retry-After` backoff, change markers, and the
  ≤60 KiB output self-budget.

## Install in DevOsd

1. Use or rebuild the committed root package: `devosd-plugin.json`, `plugin.wasm` and the
   `web/` directory (`web/settings.html`, `web/settings.js`, `web/style.css`).
2. In DevOsd open **Settings → Plugins** and enter the GitHub repository URL:

   ```text
   https://github.com/milanpasic92/dev-osd-plugin-notion
   ```

3. Click **Preview install**, review the trust warning (plugin id `notion`, runtime `wasm`,
   HTTP allowlist `api.notion.com`, secret `notion_token`) and confirm. The Plugins tab shows
   **Open settings** (no flat host settings form because the manifest declares `settingsEntry`).
4. Click **Open settings** → paste the Notion token → **Save token** (secret stored in Windows
   Credential Manager, never displayed/logged/config). **Test** calls `GET /v1/users/me` through
   the bridge and shows a clear success or error result.
5. **Load databases** calls `POST /v1/search` (data sources, paginated up to 10×100, filtered for
   `data_source` results, with 2026-12-01 headers) and lists databases shared with the connection.
   Tick up to 7 databases.
6. For each selected database configure title property, columns, sorts, filters, section title,
   row limit (1–50) and refresh seconds (10–300), optionally **Load preview**, then click
   **Save & Apply**. Saving calls bridge `settings.set` with `notion_config`, triggers an
   immediate WASM worker refresh, and the OSD shows one collapsed section per database.

Updates are manual re-installs; settings and the stored secret are preserved for id `notion`.

The manifest still declares the required bootstrap secret `notion_token` so the host blocks
invocation with a configuration error until a token exists; saving/clearing the token on the
settings page triggers an immediate worker refresh so the required-secret error clears/sets
without restarting DevOsd.

## Create a Notion connection and copy the token

1. Sign in to Notion and open the [Developer portal](https://app.notion.com/developers/connections)
   (Notion → Settings → Connections; older docs call this an **Internal Integration**).
2. On **Developer connections**, select **New connection**, name it (for example `DevOsd`),
   choose authentication method **API token**, and create it. You must be a workspace owner.
3. Open the connection's **Configuration** tab and copy the **API token** (starts with `ntn_`).
   Optionally check the connection's capabilities (read content / read user information).
4. Paste the token into the settings window's token field and click **Save token**, then **Test**.

## Share databases and pages with the connection

A new connection has **no page access**. Every database or page the plugin should read must be
shared with it (access to a parent page is inherited by its child pages/databases):

- **From Notion:** open the page or database → `•••` (top-right) → **Connections** →
  **+ Add connection** → search and select your connection (older UI: **Connect to**).
- **From the Developer portal:** open the connection → **Content access** → **Edit access**,
  then select pages and databases.

Related databases must also be shared for `relation` / `rollup` properties to include their
columns/values. If a database is not shared, Notion returns `404 object_not_found`; missing read
content capability returns `403`. A per-base metadata/query failure is shown as an error in that
base's OSD section (visible even though the section starts collapsed) while other selected bases
still render.

## Settings window (`web/`)

The settings page runs in a separate host-owned WebView2 window (same per-plugin profile,
`https://plugin.devosd.example/` virtual origin mapped to `<plugin>/web`, DENY_CORS, same
lockdown/CSP as web plugin pages). It uses only the injected `window.devosd` bridge:

- `plugin.info`, `log`, `open_external` (guide link opens the system browser).
- `secret.get/set/delete` for `notion_token` (value kept in page memory only, never rendered).
- `settings.get` / `settings.set` for the non-secret `notion_config` setting. `settings.set`
  merges supplied keys, persists atomically, and triggers the WASM worker reload. Save errors
  are shown inline and leave persisted state unchanged.
- `http.request` for **all** Notion API calls (no browser `fetch`; CSP `connect-src 'self'`).
  Requests are enforced against the manifest allowlist `api.notion.com` (HTTPS 443, GET/POST/
  PUT/PATCH/DELETE/HEAD, 15 s timeout, ≤1 MiB request, ≤2 MiB response, no redirects).

All Notion requests send the pinned `Notion-Version: 2026-12-01` header. Clear error messages
are shown for HTTP 401/403/429/404 and bridge errors (`not_allowed`, `timeout`, `network`, …).
The page fits the ~560×640 settings window and scrolls/resizes.

Page files:

- `web/settings.html` — structure (CSP `default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'`).
- `web/style.css` — static dark OSD palette (#121212 background, #abb2bf text, blue/yellow/green/red accents).
- `web/settings.js` — bridge calls, discovery, datatable UI/logic, preview, config persistence.

### Datatable UI behavior

- **Token section:** configured/not configured badge from `secret.get`; save/clear via
  `secret.set`/`secret.delete`; **Test** calls `GET /v1/users/me` (uses the typed token if a new
  one is entered, otherwise the stored token) and shows workspace/name or a clear error.
- **Discovery:** **Load databases** fetches `POST /v1/search` with
  `{ filter: { property: "object", value: "data_source" }, page_size: 100 }` plus
  `start_cursor` pagination (max 10 pages). `data_source` results are listed; `database`
  results are expanded via `data_sources[]` when present. Selected bases not present in the
  latest discovery remain listed as "metadata unavailable" and keep their config editable.
- **Per-base card:**
  - **Title property** select (defaults to the first `title`-typed property).
  - **Columns:** every property in the database schema is listed with a checkbox in schema
    order; the title property is shown checked/disabled as always first. Saved `columns` are
    non-title property names in schema order; an empty explicit list means title-only rows.
  - **Preview/config table:** title first, then all properties. Dimmed columns are not in
    `columns` (not rendered in OSD rows). Clicking any column header opens a menu:
    - **Sort:** Sort ascending / Sort descending / Remove sort. Multiple sorts (up to **4**) are
      kept in add order and shown as removable badges with order numbers.
    - **Filter by value:** per-type input (`select`/`status`/`multi_select` option lists,
      `checkbox` true/false, `date` date input, `number` numeric input, `title`/`rich_text`
      text contains, `relation`/`people` best-effort ID contains, `unique_id` integer; other
      types show a "not supported" hint and cannot add a filter). Multiple filters (up to 16)
      combine with AND and are shown as removable badges.
  - **Preview rows:** explicit **Load preview** button issues one `POST
    /v1/data_sources/{id}/query` with the current limit/sorts/filters/`filter_properties` and
    renders flattened property cells; no implicit background API calls are made.
  - **Section title**, **Row limit (1–50)**, **Refresh seconds (10–300)** inputs.
- **Save & Apply:** validates/clamps values, checks the bridge 16 KiB settings limit, calls
  `settings.set({ notion_config: config })`, shows saved/dirty status, and the host immediately
  refreshes the WASM plugin.

## Config persistence schema

Non-secret config is stored flat under `config.json` → `plugins.notion.settings.notion_config`
as a JSON object (the plugin also accepts the same object encoded as a JSON string). It is well
under both the 16 KiB bridge cap and 64 KiB input cap. Secrets are excluded and live only in
Credential Manager target `DevOsd:plugin:notion:notion_token`.

```json
{
  "version": 1,
  "bases": [
    {
      "id": "f336d0bc-b841-465b-8045-024475c079dd",
      "title": "Tasks",
      "title_property": "Name",
      "columns": ["Status", "Date"],
      "sorts": [
        { "property": "Date", "direction": "descending" },
        { "property": "Status", "direction": "ascending" }
      ],
      "filters": [
        { "property": "Status", "value": "In Progress" },
        { "property": "Done", "value": false }
      ],
      "section_title": "Sprint",
      "limit": 5,
      "refresh_seconds": 60
    }
  ]
}
```

| Field | Type | Default / clamp | Meaning |
| --- | --- | --- | --- |
| `bases` | array | `[]`, max **7** (extra ignored + logged) | Selected data sources in display order; duplicate IDs dropped. |
| `id` | string | required | Data source ID (used in query URL and stable section id `base-<id>`). |
| `title` | string | `""` | Cached display title (fallback when metadata/discovery title absent). |
| `title_property` | string | `""` → first title-typed property | Title column/property; unknown value falls back to first title property. |
| `columns` | array of strings | omitted → all non-title properties in schema order; `[]` → title only | Enabled non-title columns in display order; title is always first and skipped if listed. |
| `sorts` | array of `{property, direction}` | `[]`, max **4**, duplicate properties ignored | `direction`: `ascending`/`descending` (also accepts `asc`/`desc`). Property must exist in schema or that base shows a config error. |
| `filters` | array of `{property, value}` | `[]`, max **16** | Combined with AND. `value`: string / number / boolean; mapped by schema property type (see below). |
| `section_title` | string | `""` → database/discovered title | OSD header, normalized/truncated to 64 chars. |
| `limit` | number | `5`, clamped **1..=50** | `page_size`, rendered row cap, section `maxRows` basis. |
| `refresh_seconds` | number | `60`, clamped **10..=300** | Per-base query refresh interval. |

Unknown/legacy v0.1.0 keys (`selected_bases`, `base_*_*`, `_template`, `_sort`, `_filter`, …)
are ignored cleanly. Invalid `notion_config` (bad JSON / non-object / non-array `bases`) produces
a clear configuration error view telling the user to fix it in **Open settings**; it never
panics. Missing/empty `notion_config` with a valid token shows the "No Notion databases selected
yet" guidance view.

### Filter mapping (pinned Notion-Version 2026-12-01)

Multiple filters become `filter: { "and": [ ... ] }`; a single filter is sent directly.
`filter_properties` query parameters include the title property, enabled columns, and all
sort/filter properties.

| Property type | Notion filter |
| --- | --- |
| `title` | `{ "property": P, "title": { "contains": V } }` |
| `rich_text` | `{ "property": P, "rich_text": { "contains": V } }` |
| `select` | `{ "property": P, "select": { "equals": V } }` |
| `status` | `{ "property": P, "status": { "equals": V } }` |
| `multi_select` | `{ "property": P, "multi_select": { "contains": V } }` |
| `date` | `{ "property": P, "date": { "equals": V } }` |
| `number` | `{ "property": P, "number": { "equals": <number> } }` |
| `checkbox` | `{ "property": P, "checkbox": { "equals": <bool> } }` |
| `people` | `{ "property": P, "people": { "contains": V } }` |
| `relation` | `{ "property": P, "relation": { "contains": V } }` |
| `unique_id` | `{ "property": P, "unique_id": { "equals": <integer> } }` |

Other types (`formula`, `rollup`, timestamps, …) are rejected for that base with a clear
section error (the settings UI disables adding them).

## OSD tables, collapsed sections, refresh, cache and markers

- Each selected base is queried with `POST /v1/data_sources/{id}/query` body
  `{ page_size, sorts?, filter? }` plus repeated `filter_properties` query params. Metadata is
  cached per base; discovery (`/v1/search`) is still cached in worker memory for 15 fetch
  cycles and used for titles/selected-base metadata on first discovery (returns partial entries
  while paging; no discovery runs when no bases are configured).
- Row rendering: title value, then enabled columns in saved/schema order, separated by **two
  spaces**; each value whitespace-collapsed, empty values omitted, row truncated to **120**
  Unicode scalar values with `…`; completely empty rows fall back to `—`. All property types are
  flattened by `src/flatten.rs` (null/empty handling preserved). There is no row template.
- One `Section` per base: stable id `base-<sanitized data source id>`, resolved title (≤64
  chars), `maxRows` (limit + active removed markers, hard cap 64), summary counts, items with
  stable Notion page IDs and markers, `collapsed: true` by default (error/pending/cached
  sections too). The host renders clickable ▾/▸ headers, remembers user toggles per section
  across refreshes, hides summary/items while collapsed, and still shows non-empty error lines.
- **Change markers:** added rows green (`ok`), changed rows yellow (`warn`), removed rows as
  transient red `− <old text>` rows held for 2 successful renders; frozen on errors/backoff/
  non-due cycles; baseline resets on any config/display change or when a base is reselected.
- **Scheduling:** WASM has no clock; virtual elapsed seconds come from `nextRefreshSeconds`,
  clamped per base to `min(previous interval, base refresh)`. Query-affecting config changes
  (title property, columns, sorts, filters, limit) force an immediate due query; section title
  and refresh changes render from cache/reschedule.
- **Request budget:** ≤**3** Notion API requests per `devosd_fetch` cycle (token validation →
  discovery pages → missing metadata → due queries), deferred work uses the 10 s backlog
  cadence; idle default is 60 s per base.
- **429 handling:** `Retry-After` decimal seconds (HTTP-date/missing → 60 s), global backoff
  `max(retry_after, 10)` clamped 5..=3600 s; stops all API calls, shows cached rows with a
  critical `Rate limited — cached rows (retry in Ns)` notice and keeps the base due.
- **Cache:** all state is in WASM static memory (worker lifetime): connection validation,
  discovery, metadata, schedules, cached pages, snapshots/markers. Worker restart clears it.
- **Output budget:** every output is deterministically trimmed to **≤60 KiB** (4 KiB headroom
  under the 64 KiB host cap) by dropping rows from the last sections first while keeping section
  structure and accurate marker summaries; a short error view is the last resort.

## Security and limits

- WASM sandbox: only host imports `http_request`, `secret_get`, `log`; no filesystem/env/clock.
- HTTP allowlist `capabilities.http = ["api.notion.com"]` — HTTPS 443, no redirects, 15 s
  timeout, request ≤1 MiB, response ≤2 MiB; the settings page `http.request` uses the same
  allowlist/limits.
- Secret `notion_token` is in Credential Manager (`DevOsd:plugin:notion:notion_token`), never
  in `config.json`, settings, storage, logs, page DOM or previews. Logs contain only outcomes/
  counts/base IDs/error codes.
- Limits: bases ≤7, sorts ≤4/base, filters ≤16/base, row limit 1..50, refresh 10..300 s,
  section title ≤64 chars, row ≤120 chars, settings page config ≤16 KiB, WASM input ≤64 KiB
  (host), output ≤60 KiB (self) / 64 KiB (host).

## Build, validate and test

Prerequisites: Rust **1.100.0** with `wasm32-unknown-unknown` (`rust-toolchain.toml`) and the
DevOsd SDK CLI (`cargo devosd`, from `https://github.com/milanpasic92/dev-osd-plugin-sdk`).
The SDK dependency is pinned in `Cargo.toml` to the commit that adds WASM `settingsEntry`
(`settings_entry = "web/settings.html"`) and `Section.collapsed` (`with_collapsed`).
`Cargo.lock` is committed for reproducibility.

```powershell
$env:CARGO_TARGET_DIR = 'E:\cargo-target-devosd-notion-ui'
cargo devosd build
Copy-Item dist\devosd-plugin.json .\devosd-plugin.json -Force
Copy-Item dist\plugin.wasm .\plugin.wasm -Force
cargo devosd validate (Resolve-Path .\devosd-plugin.json)
cargo test
node --check .\web\settings.js
git diff --check
```

`cargo devosd build` compiles release `wasm32-unknown-unknown`, extracts/validates the manifest
embedded by `#[devosd::plugin]` in `src/lib.rs`, and writes `dist/`. The publishable root
package is `devosd-plugin.json` + `plugin.wasm` + `web/` (settings page assets only; no
`index.html` required for WASM). `cargo test` runs native unit/mock tests (no real token or
network); host `http_request`/`secret_get` are shimmed on native targets.

## Manual test checklist

Use an isolated DevOsd profile if possible and a real token only in an isolated test profile;
never commit/share the token or logs.

1. **No token:** fresh install → OSD shows configuration error; **Plugins → Notion → Open
   settings** opens the separate resizable settings window sized for ~560×640; token status
   "Not configured"; no flat host form shown.
2. **Save/test token:** invalid token → Save stores it (badge Configured), **Test** shows clear
   HTTP 401 error; valid token → Test shows connected workspace/user; Clear removes it and OSD
   returns to configuration error; saving a valid token immediately refreshes the worker.
3. **Discovery:** Load databases lists shared data sources with title/id/property counts;
   unshared databases absent; pagination works with many databases; 401/403/429/network errors
   show clear messages; stored secret never appears in DOM/console/log.
4. **Columns:** select a base → all properties listed in schema order with title first
   checked/disabled; unchecking hides column (dimmed in preview table); empty columns = title
   only; reordering follows schema order, no typed column names or row template anywhere.
5. **Multi-sort:** click Date header → Sort descending; click Status header → Sort ascending;
   badges show `1. Date ▼ desc`, `2. Status ▲ asc`; add up to 4 (5th blocked with hint);
   remove/change one; preview and OSD rows reflect `sorts` order and directions.
6. **Multi-filter:** add Status=Done and Done=false and a title/date/number/checkbox filter;
   badges show values, combined with AND in preview/OSD; unsupported property types show a
   disabled hint; remove filters via badge ×.
7. **Save & Apply:** edits survive until Save; Save shows saved status and dirty indicator
   clears; immediate OSD refresh shows sections; save failure (e.g. oversized/invalid) shows
   clear error and keeps edits.
8. **Collapsed sections:** all Notion sections start collapsed (▸) on first render; header
   arrow toggles to expanded (▾) showing summary/items; user toggle persists across refreshes
   for that section; error sections render error line even when collapsed; click a column header
   menu works inside the scrollable preview table.
9. **Preview/errors:** Load preview performs one query call and shows rows/schema; 401/403/429/
   404 metadata/query errors show per-section errors without breaking other bases; missing
   metadata in discovery shows the graceful "metadata unavailable" state.
10. **Rate limit/cache:** on 429 the next refresh backs off per Retry-After (default 60 s), all
    sections show cached rows with the critical rate-limit notice, no API calls during backoff;
    recovery resumes; change markers show green/yellow/red `− text` for 2 successful renders
    and reset on config change; worker restart clears cache/baselines.

## Layout

- `src/lib.rs` — `#[devosd::plugin]` metadata/manifest (incl. `settings_entry`), `fetch`, token
  validation cache, discovery cache/progress, per-cycle request budget, 429 backoff, per-base
  scheduling, cached rendering and multi-section orchestration.
- `src/tables.rs` — `notion_config` parsing (legacy keys ignored, clamps/caps), row rendering,
  multi-sort/multi-filter mapping and query plan, sections (collapsed default), markers,
  scheduling math, output budget trim.
- `src/api.rs` — Notion HTTP client, headers (User-Agent `0.2.0`, `Notion-Version: 2026-12-01`),
  endpoints, error mapping, `RequestBudget`, backoff helpers.
- `src/discovery.rs` — `/v1/search` pagination/parsing, data source metadata and query page
  parsing.
- `src/flatten.rs` — property flattening and date/number/rich-text helpers.
- `src/model.rs` — `UserMe` and `Page` models.
- `web/settings.html`, `web/settings.js`, `web/style.css` — separate settings window UI.
- `devosd-plugin.json`, `plugin.wasm` — publishable root manifest + WASM artifact.
- `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml` — pinned build configuration.
- `LICENSE` — MIT.

## Verification status / unverified live items

Unit/mock tests cover config parsing/legacy-key ignore/caps, filter mapping per type (including
all AND filters + multi-sorts query bodies), row rendering (title + enabled columns, two-space
separator, 120-char truncation, empty fallback, no template), collapsed section flag in struct
and wire JSON, discovery pagination/cache/error paths, per-cycle request budget, 429 backoff,
cached rows and change markers, and the 60 KiB output budget with markers/removed rows. JS syntax
is checked with `node --check`; manifest validated with the SDK CLI; no real Notion API calls or
token were used in this environment. Live Notion API behavior, real host-rendered settings
window/bridge/WebView2 interaction, host arrow toggle persistence, and live 429 headers remain
for the isolated DevOsd E2E pass.

## License

MIT — see [LICENSE](LICENSE). Copyright (c) 2026 milanpasic92.
