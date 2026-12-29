# dev-osd-plugin-notion

Notion integration for **DevOsd** — a sandboxed WASM plugin (plugin model v2, host ABI `2.0.0`,
`settingsSchema` + `sections` are ABI 2.x additive extensions) that connects to the Notion API
with an Internal Integration / internal connection token and renders selected Notion databases
(data sources) as OSD tables.

Current status (`0.1.0`): packages **OSD-64 + OSD-67** (scaffold, token Connect/Test, API
client, property flattening), **OSD-65** (database discovery + dynamic database selection) and
**OSD-66** (dynamic per-base settings, row templates/columns, sort/filter, multi-section
tables). Change markers / polling refinements (n3) and Pages (n4, deferred) are not part of this
branch.

## Install in DevOsd

1. Build or use the committed root artifacts (`devosd-plugin.json` + `plugin.wasm`, generated
   from the pinned source).
2. In DevOsd open **Settings → Plugins** and enter the GitHub repository URL:

   ```text
   https://github.com/milanpasic92/dev-osd-plugin-notion
   ```

   (Optionally pin a tag with `/tree/v0.1.0` once tagged. GitHub install works from the default
   branch after the PR is merged.)
3. Click **Preview install**, review the trust warning (plugin id `notion`, runtime `wasm`,
   HTTP allowlist `api.notion.com`, secret `notion_token`) and confirm.
4. Open the plugin's settings, paste the Notion token into **Notion Integration Token** (a
   password-style secret field stored via **Set/Replace**), and save. The next refresh validates
   the token, discovers accessible databases, and publishes the dynamic settings form.
5. Re-open **Plugins → Notion → Open settings**, tick one or more **Notion databases** under
   `selected_bases`, save, and the OSD shows one section per selected database. Per-database
   fields appear below the database list as soon as a database is selected.

Updates are manual re-installs; settings and the stored secret are preserved for id `notion`.

## Create a Notion connection and copy the token

1. Sign in to Notion and open the [Developer portal](https://app.notion.com/developers/connections)
   (Notion → Settings → Connections; older docs call this an **Internal Integration**).
2. On **Developer connections**, select **New connection**, name it (for example `DevOsd`),
   choose authentication method **API token**, and create it. You must be a workspace owner.
3. Open the connection's **Configuration** tab and copy the **API token** (starts with `ntn_`).
   Optionally check the connection's capabilities (read content / read user information).
4. Paste the token into the DevOsd plugin setting **Notion Integration Token**.

The token is required; while it is missing DevOsd shows a configuration error and does not run
the plugin.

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
base's OSD section while other selected bases still render.

## Connect / Test behavior

WASM settings forms have no per-plugin action button, so the token is validated on the first
refresh after it is set or changed:

- The plugin reads the `notion_token` secret and calls `GET https://api.notion.com/v1/users/me`
  with the pinned `Notion-Version` header.
- **Valid token:** discovery runs and the OSD shows a connected summary plus guidance if no
  database is selected yet (`Notion connected — <workspace>`).
- **Invalid token (HTTP 401 / 403):** a clear error view is shown
  (`Invalid Notion token (HTTP 401, unauthorized)...`) — no crash, no host error alarm. The
  dynamic settings form still includes the `notion_token` secret field so the token stays
  editable.
- **Network/host/API errors:** shown as `Could not reach Notion: ...` and retried on the next
  refresh.
- **Caching:** the validation result (valid or 401/403 invalid) is cached in plugin memory for
  the worker lifetime, keyed by a non-cryptographic fingerprint (FNV-1a) of the token; the token
  itself is never kept in the cache. Later refreshes do not call `/users/me` again. Changing the
  token in settings changes the fingerprint and re-validates; restarting the plugin worker clears
  the cache.

## Database discovery (`OSD-65`)

- `POST /v1/search` with the pinned `Notion-Version: 2026-12-01`, body
  `{ "filter": { "property": "object", "value": "data_source" }, "page_size": 100 }` plus
  `start_cursor` for pagination. Up to **10 pages** are fetched per discovery refresh (100
  results/page). Results are deduplicated by data source ID and sorted deterministically by
  lowercase title, then ID. `database` results are tolerated (their `data_sources[]` entries are
  expanded when present; otherwise the database entry itself is kept) and `page` results are
  ignored.
- Discovery entries use the data source `id` as option value, its plain-text `title` as option
  label, and keep `url`/`object` internally. Full property schema returned by search is used for
  currently selected bases; metadata for other bases is fetched on demand.
- **Caching:** discovery is cached in WASM static memory (the worker instance persists across
  refreshes). It refreshes when the token fingerprint changes, on worker restart, or every
  **15 fetch cycles** (so `/v1/search` is not called every 60 s refresh). If a refresh fails while
  a cached discovery exists, the cached list is kept and the search is retried after the next 15
  cycles.
- **Errors:** HTTP 401 during search is treated as an invalid token; HTTP 403 / other errors
  produce a clear error view (`Could not list Notion databases: ...`) with the token field still
  editable and no crash.
- **No selected bases:** the output is a single `view` guiding `Select databases in Plugins →
  Notion → Open settings` (or that no databases are shared yet) plus the dynamic settings schema
  containing the token and the `selected_bases` multiselect when discovery returned options.

## Dynamic settings (`settingsSchema`, `OSD-65` + `OSD-66`)

The plugin always returns a dynamic `settingsSchema` in successful output, replacing the
manifest settings form in the Plugins settings UI (the manifest still declares the bootstrap
`notion_token` secret so the host blocks invocation until a token is configured). Values are
stored flat under `plugins.notion.settings` keyed by field `key`.

### Top-level fields

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `notion_token` | `secret` (required) | — | Notion Integration Token (Credential Manager `DevOsd:plugin:notion:notion_token`). |
| `selected_bases` | `multiselect` | `[]` | Discovered data sources, options `{ value: <data source id>, label: <title> }`. Omitted when discovery has no options (empty multiselect options are invalid schema). Checked databases are rendered in the order selected; up to **7** selected bases are supported (the dynamic schema cap is 64 fields: token + selection + 8 fields per base; extra selections are ignored and logged). |

Per-base fields are emitted in the same order as `selected_bases`, with keys:

```text
base_<lowercase data_source_id>_<suffix>
```

Data source IDs are UUIDs (lowercase with hyphens); non-valid characters are replaced with `-`
and the fragment is truncated so every key matches `^[a-z0-9][a-z0-9_-]*$` and is at most 64
characters (e.g. `base_f336d0bc-b841-465b-8045-024475c079dd_template`). If several selected IDs
sanitize to the same fragment (e.g. `abc` / `ABC`), every member of that colliding group gets a
deterministic hash suffix derived from the data source ID (`base_<fragment>-<16-hex-hash>_...`),
so key prefixes do not depend on selection order.

### Per-base fields

| Suffix | Type | Default | Behavior / clamp |
| --- | --- | --- | --- |
| `_title` | `select` | first title property | Property names of Notion `title` type from the data source schema. Defaults to the first title property; if the setting is empty/missing or unknown, the first title-typed property of the page is used. If metadata is unavailable (or has no title property), this field is **omitted** rather than emitting an empty select. |
| `_columns` | `list` | `[]` | Ordered property names to show when the row template is **empty**: title first, then listed columns (title dedupe compares resolved property names case-insensitively). The description lists available property names with their types, truncated to at most ~200 chars. Empty list + empty template falls back to the default template (`{title}  {status}  {date}`, i.e. title plus status/date properties when present). |
| `_template` | `string` | `{title}  {status}  {date}` | Row template (max 500 chars stored). Placeholders: `{title}` = configured title property; `{Property Name}` = exact property name (case-sensitive); `{status}` / `{date}` are standard slots matched case-insensitively to a property named `status`/`date`, else the first `status`/`date`-typed property. Unknown or empty placeholders render as empty. Whitespace is collapsed and the row is truncated to at most 120 Unicode scalar values with `…`. If the template is empty and `_columns` is non-empty, columns are rendered; if both are empty the default template is used. |
| `_sort` | `string` | `""` | `Property asc` or `Property desc` (property name may contain spaces; the **last whitespace-separated word** is the direction; `asc`/`desc` and `ascending`/`descending` accepted case-insensitively). The property must exist in the data source schema (exact case). Empty = no `sorts` sent (Notion default order). Maps to `sorts: [{ "property": ..., "direction": "ascending" | "descending" }]`. |
| `_filter` | `string` | `""` | Simple `Property=value` equality (trim; property must exist in schema; value required) or a raw Notion JSON filter object starting with `{` (must be a JSON object, max **8192 bytes**) passed verbatim as `filter`. Empty = all rows. |
| `_limit` | `number` | `5` | Row limit; rounded and clamped to **1..=50** (also used as `page_size` and section `maxRows`; host caps at 64). |
| `_refresh` | `number` | `60` | Per-base query refresh interval in seconds; rounded and clamped to **10..=300**. |
| `_section` | `string` | database/discovered title | Section header text normalized/truncated to **64** chars; empty = database title (or `Notion <short id>` when unavailable). |

When metadata retrieval fails for a selected base, `_title` is omitted, `_columns` uses a
fallback description, the remaining fields are still emitted, and that base's OSD section shows a
clear metadata error (no rows exist to cache); the schema stays valid. A failed update with cached
rows keeps those rows with a critical summary instead (see below).

### Simple filter mapping (`Property=value`)

| Property type | Notion filter |
| --- | --- |
| `title` | `{ "property": P, "title": { "contains": V } }` |
| `rich_text` | `{ "property": P, "rich_text": { "contains": V } }` |
| `select` | `{ "property": P, "select": { "equals": V } }` |
| `status` | `{ "property": P, "status": { "equals": V } }` (option name; 2026-12-01) |
| `multi_select` | `{ "property": P, "multi_select": { "contains": V } }` |
| `date` | `{ "property": P, "date": { "equals": V } }` |
| `number` | `{ "property": P, "number": { "equals": <number> } }` (value must parse as a finite number) |
| `checkbox` | `{ "property": P, "checkbox": { "equals": true/false } }` (`true/false/yes/no/1/0`) |
| `people` | `{ "property": P, "people": { "contains": V } }` |
| `relation` | `{ "property": P, "relation": { "contains": V } }` |
| `unique_id` | `{ "property": P, "unique_id": { "equals": <integer> } }` |

Other property types (`formula`, `rollup`, timestamps, etc.) are rejected by the simple DSL
with a clear base error; use a raw JSON filter object instead. Examples:

```text
Status=Done
Done=true
Points=3.5
Name=roadmap
{"and":[{"property":"Done","checkbox":{"equals":true}},{"property":"Status","status":{"equals":"In Progress"}}]}
```

With `2026-12-01`, data source queries return only the title property unless `filter_properties`
is passed. The plugin automatically passes repeated `filter_properties` query parameters for the
configured title property and all properties needed by the template/columns.

## Table rendering, sections, refresh and caching (`OSD-66`)

- For each selected base (in settings order, up to 7), the plugin loads schema metadata (cached
  per base in memory; refreshed from discovery search results every 15 cycles, otherwise fetched
  once with `GET /v1/data_sources/{id}`) and queries rows with
  `POST /v1/data_sources/{id}/query` using `page_size = _limit`, optional `sorts`, optional
  `filter`, and repeated `filter_properties`.
- Rows are flattened with the property flattening from `src/flatten.rs` (all supported types;
  missing/empty -> empty string, row-level fallback `—`). Each row is rendered from the template
  (or columns/default template as documented above), collapsed to a single line, truncated to
  <=120 chars with `…`, and emitted as `Item { id: <Notion page id>, text: <row> }`. Empty rows
  fall back to the page title, then `—`.
- Output is multi-section: `PluginOutput::from_sections(sections).with_next_refresh_seconds(next)
  .with_settings_schema(schema)`. One `Section` per selected base:
  - `id`: stable `base-<sanitized data source id>` (UUID example `base-f336d0bc-...`; change
    tracking namespace for n3).
  - `title`: `_section` setting or database/discovered title (<=64 chars).
  - `maxRows`: `_limit` (1..=50).
  - `summary`: `"{n} rows"` (`"1 row"` for one), or `"Update failed: <message>"` with tone `crit`
    when a refresh failed but cached last successful rows are available.
  - `items`: up to `_limit` pages with stable page IDs.
  - Per-base metadata/config/query failures render `Section::from_error(title, message)` (<=240
    chars; no cached rows) only when no cached rows can be shown; if cached rows exist they are
    kept with the critical `Update failed: ...` summary instead, and other bases still render.
- **Per-base refresh scheduling (virtual clock):** WASM has no wall clock, so the plugin
  accumulates virtual elapsed seconds from the `nextRefreshSeconds` value it returned on the
  previous fetch, **clamped per base to `min(previous nextRefreshSeconds, base _refresh)`** to
  bound distortion when the host triggers immediate refreshes (settings change / Refresh now).
  A base is **due** when it was never fetched, when its query-affecting settings changed
  (`_title`, `_columns`, `_template`, `_sort`, `_filter`, `_limit` fingerprint), or when elapsed
  >= `_refresh`. All due bases are queried in that refresh; non-due bases render their cached last
  successful pages (or cached error rows). On a due attempt elapsed resets to 0 (also on failure,
  so failed bases retry on their refresh interval) and last successful pages are retained on
  failure. `_section` and `_refresh` changes render from cache / reschedule immediately. The
  returned `nextRefreshSeconds` is `max(10, min remaining due time)` clamped to `5..=3600` (60
  when no bases are selected), so the default 60 s polling queries all due bases each refresh. A
  settings change triggers an immediate host refresh; query-affecting changes force that base's
  query so the change is visible on the next fetch.
- Order of selected bases is preserved; discovery/search results are only sorted for the
  settings options list. Metadata and schedule state for deselected bases are evicted on the next
  fetch. Last successful pages are cached in memory (ready for n3 change markers/poll
  integration).

## Limits and validation summary

| Item | Limit |
| --- | --- |
| `/v1/search` | `page_size=100`, max 10 pages per discovery refresh, cached for 15 fetch cycles |
| Selected bases | max 7 rendered/configured (64-field `settingsSchema` cap: token + selection + 8 fields/base) |
| Dynamic schema fields | <=64, validated against manifest `settings` rules (token secret key declared in `capabilities.secrets`) |
| Row limit | integer clamped 1..=50 (`page_size`, section `maxRows`) |
| Per-base refresh | integer clamped 10..=300 s, default 60 |
| Plugin `nextRefreshSeconds` | `max(10, min remaining)` clamped 5..=3600; 60 when no bases |
| Row text | single line, <=120 Unicode scalar values incl. `…`; page ID item id |
| Section title | <=64 chars (normalized/truncated) |
| Filter JSON | <=8192 bytes, JSON object |
| Output JSON | **<=60 KiB enforced budget** (4 KiB headroom under the 64 KiB host cap), shared by sections + settingsSchema |

### Output size budget

The host rejects output JSON over **64 KiB** (persistent plugin error state), so the plugin
deterministically budgets every returned output to **<=60 KiB** (61,440 bytes) before returning:

1. Schema descriptions are truncated progressively (`200 -> 120 -> 60 -> 24` chars, then removed)
   if the non-row overhead (schema + section headers/summaries) does not fit; `_columns`
   descriptions are already capped at ~200 chars (property list truncated).
2. If the schema/overhead alone is still too large, select/multiselect options are dropped from
   the end of the `selected_bases` list first (currently selected base IDs are preserved until
   last; fields with no options left are omitted) — relevant only for very large discovery lists.
3. Rows are then removed from the **last** sections first (preserving earlier bases and earlier
   rows; `"{n} rows"` summaries are updated); section structure is kept.
4. If even the overhead cannot fit, a valid error view plus only the `notion_token` field is
   returned as a last-resort fallback.

Worst-case tests cover 7 bases × 50 rows × 120-char values with many/long properties and huge
discovery option lists, asserting serialized JSON <=60 KiB, <=64 KiB host cap, and a valid
output (no invalid-output error state).

## Security and limits

- **WASM sandbox:** no filesystem, process, environment, clock or socket access; only the host
  imports `http_request`, `secret_get` and `log`.
- **HTTP allowlist:** `capabilities.http = ["api.notion.com"]` — HTTPS port 443 only, no
  redirects, 15 s per-request timeout, request body ≤ 1 MiB, response body ≤ 2 MiB.
- **Secret:** the token is declared as `capabilities.secrets = ["notion_token"]` and stored in
  **Windows Credential Manager** as generic credential target
  `DevOsd:plugin:notion:notion_token`; it is never written to `config.json`, the manifest, or
  plugin logs, and is redacted by the host from log messages after it is read. Do not commit a
  token to the repo or put it in issue reports.
- **Logging:** only request outcomes (status codes, Notion error code/message, workspace name,
  discovery counts, base IDs/error text) are logged; never the token or `Authorization` header.
- **Notion rate limits:** per-connection limits apply (~180 requests/min on most plans, ~3 req/s
  for data source queries on some endpoints). The plugin caches discovery (15 cycles), metadata
  per base, and last pages for non-due bases to reduce request volume; it still makes 1 query per
  due base per refresh interval. HTTP `429` includes `Retry-After`, surfaced as
  `ApiError::RateLimited { retry_after, .. }` for decimal-seconds values (HTTP-date values are
  ignored because WASM has no wall clock). Rate-limit backoff/change-marker integration is n3.
- **Permissions:** the connection needs read content capability and each database/data source
  must be shared with it (see above). Search 403, metadata 404, and query 404/403 are surfaced as
  clear errors (error view or per-base section error), never crashes.

## Pinned Notion API version and endpoint notes

`Notion-Version` is pinned to **`2026-12-01`** (`api::NOTION_VERSION`; current stable version as
of 2026-12-29). The Notion API rejects requests without `Notion-Version`.

The **2025-09-03 data-source split** is in effect:

- A **database** is a container (`GET /v1/databases/{database_id}` returns `data_sources[]` with
  `id` and `name`); rows and schema live in **data sources**.
- Query rows with `POST /v1/data_sources/{data_source_id}/query` and read schema with
  `GET /v1/data_sources/{data_source_id}`. Database IDs and data source IDs are not
  interchangeable; discovery returns data source IDs (`filter` value `data_source`).
- With `2026-12-01`, search and data source queries return **only the title property** unless
  `filter_properties` is passed (the API client supports repeated `filter_properties` query
  parameters and the table renderer passes the needed properties). Status filters use option
  names with `equals` on `2026-12-01`; `group_equals` / `group_does_not_equal` match status
  groups. The old `archived` field is replaced by `in_trash` (since `2026-03-11`). Data source
  query filters use property filters or compound `and`/`or` objects (raw JSON filters are passed
  through).

API client surface (`src/api.rs`): `NotionClient` with `get_self()`, `search(body)`,
`retrieve_database(id)`, `retrieve_data_source(id)`, `query_data_source(id, body)` and
`query_data_source_with_params(id, body, params)`, plus URL/query helpers. Errors map to
`ApiError::{Auth, NotFound, RateLimited, Http, Transport, Parse}` including Notion error
`code`/`message`.

## Property flattening (`src/flatten.rs`)

`flatten_property(&Value) -> String` turns a Notion page property into one line of text.
Missing, `null` and empty values flatten to `""`; `flatten_property_or_dash` returns `"—"` for
empty values. Supported types: `title`, `rich_text`, `select`, `status`, `date` (start/end/
timezone, readable datetime format), `number`, `checkbox` (`Yes`/`No`), `multi_select`,
`formula` (number/string/boolean/date, best effort), `rollup` (number/date/array/unsupported/
incomplete, best effort), `relation` (page IDs, optionally resolved to names via
`flatten_property_with_relations`), plus best-effort `url`, `email`, `phone_number`,
`created_time`, `last_edited_time`, `unique_id`, `people`, `files`, `created_by`,
`last_edited_by`. Unknown types fall back safely (`""` or a plain string payload) and never
panic. `src/model.rs` provides `UserMe` (`/users/me`) and `Page` (`id`, `url`, timestamps,
`parent_id`, `properties`, `title()`, `property()`, `flattened_properties()`).

## Build

Prerequisites: Rust **1.100.0** with the `wasm32-unknown-unknown` target (pinned by
`rust-toolchain.toml`), and the `cargo devosd` CLI from the SDK
(`https://github.com/milanpasic92/dev-osd-plugin-sdk`):

```powershell
rustup toolchain install 1.100.0 --target wasm32-unknown-unknown
cargo install --git https://github.com/milanpasic92/dev-osd-plugin-sdk cargo-devosd
```

(Alternative from a local clone: `git clone https://github.com/milanpasic92/dev-osd-plugin-sdk`
then `cargo install --path dev-osd-plugin-sdk\cli`.)

The crate depends on the SDK via a pinned git revision in `Cargo.toml`
(`rev = "b8b3424f9ababcf2691185a7f595c2a89c5b9c26"` — sections + dynamic settings support);
`Cargo.lock` is committed for reproducibility. Build and validate from the repo root:

```powershell
cargo devosd build
Copy-Item dist\devosd-plugin.json .\devosd-plugin.json
Copy-Item dist\plugin.wasm .\plugin.wasm
cargo devosd validate .\devosd-plugin.json
cargo test
cargo check
```

`cargo devosd build` compiles to `wasm32-unknown-unknown` (release), extracts and validates the
Manifest v2 embedded by `#[devosd::plugin]` in `src/lib.rs`, and writes `dist/`. The root
`devosd-plugin.json` and `plugin.wasm` are the publishable artifacts consumed by GitHub install
(keep them in sync after every rebuild). `cargo test` runs native unit tests for the API client
(mock transport), discovery/metadata parsing, dynamic schema generation, sort/filter DSL,
row rendering/truncation, scheduling, multi-section orchestration, flattening fixtures, models
and manifest; host `http_request`/`secret_get` are shimmed on native targets, so live Notion
calls only happen inside DevOsd.

## Verification status / unverified live items

Unit/mock tests cover discovery pagination/filter parsing, permission/search errors, metadata
parsing/caching, dynamic schema generation (including missing metadata fallbacks), sort/filter
DSL and Notion query bodies, template/column rendering and truncation, refresh scheduling math
and multi-section output. **Live Notion API calls and an isolated DevOsd end-to-end run were not
executed in this environment** (no real token was used; real workspace data sources, live
`/v1/search` data-source result shapes, and host-rendered dynamic settings UI remain VERIFIED
only by unit/mock tests until the isolated DevOsd E2E step/n4). Notes for n3: per-base schedules
and cached last successful pages plus query/error metadata are in `PluginState` /
`BaseSchedule`; change markers and rate-limit-aware polling can build on them.

## Layout

- `src/lib.rs` — `#[devosd::plugin]` metadata/manifest, `fetch`, Connect/Test cache, discovery
  cache, per-base scheduling and multi-section orchestration.
- `src/api.rs` — HTTP client wrapper, headers, URL/query building, search/query endpoints, error
  mapping.
- `src/discovery.rs` — `/v1/search` pagination/parsing, data source metadata parsing, query page
  parsing.
- `src/tables.rs` — per-base settings parsing/clamps, dynamic `settingsSchema` builder,
  template/columns rendering, sort/filter DSL, query planning, sections, scheduling math.
- `src/flatten.rs` — property flattening and date/number/rich-text helpers.
- `src/model.rs` — `UserMe` and `Page` models.
- `devosd-plugin.json`, `plugin.wasm` — publishable plugin package at repo root.
- `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml` — pinned build configuration.
- `LICENSE` — MIT.

## License

MIT — see [LICENSE](LICENSE). Copyright (c) 2026 milanpasic92.
