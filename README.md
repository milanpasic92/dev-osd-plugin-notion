# dev-osd-plugin-notion

Notion integration for **DevOsd** — a sandboxed WASM plugin (plugin model v2, host ABI `2.0.0`)
that connects to the Notion API with an Internal Integration / internal connection token and
renders Notion data in the OSD.

Current release (`0.1.0`, package 1) contains the repo scaffold, manifest, token secret with
**Connect/Test** validation, a Notion API client and property flattening. Database discovery,
tables and polling are added in the next packages on this repository.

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
   the token.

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
columns/values. If a database is not shared, Notion returns `404 object_not_found` (or omits
related properties).

## Connect / Test behavior

WASM settings forms have no per-plugin action button, so the token is validated on the first
refresh after it is set or changed:

- The plugin reads the `notion_token` secret and calls `GET https://api.notion.com/v1/users/me`
  with the pinned `Notion-Version` header.
- **Valid token:** the OSD section shows a connected summary (`Notion connected — <workspace>`)
  plus bot/workspace details. Tables come in the next package.
- **Invalid token (HTTP 401 / 403):** a clear error view is shown
  (`Invalid Notion token (HTTP 401, unauthorized)...`) — no crash, no host error alarm.
- **Network/host/API errors:** shown as `Could not reach Notion: ...` and retried on the next
  refresh.
- **Caching:** the validation result (valid or 401/403 invalid) is cached in plugin memory for
  the worker lifetime, keyed by a non-cryptographic fingerprint (FNV-1a) of the token; the token
  itself is never kept in the cache. Later refreshes do not call `/users/me` again. Changing the token in
  settings changes the fingerprint and re-validates; restarting the plugin worker clears the
  cache.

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
- **Logging:** only request outcomes (status codes, Notion error code/message, workspace name)
  are logged; never the token or `Authorization` header.
- **Notion rate limits:** per-connection limits apply (~180 requests/min on most plans, ~3 req/s
  for data source queries on some endpoints); HTTP `429` includes `Retry-After`, which the API
  client surfaces as `ApiError::RateLimited { retry_after, .. }` for the decimal-seconds form
  (RFC 7231 HTTP-date values are ignored because WASM has no wall clock).

## Pinned Notion API version and endpoint notes

`Notion-Version` is pinned to **`2026-12-01`** (`api::NOTION_VERSION`; current stable version as
of 2026-12-29). The Notion API rejects requests without `Notion-Version`.

The **2025-09-03 data-source split** (task notes sometimes call it 2025-09-01; the released
version is `2025-09-03`) is in effect:

- A **database** is a container (`GET /v1/databases/{database_id}` returns `data_sources[]` with
  `id` and `name`); rows and schema live in **data sources**.
- Query rows with `POST /v1/data_sources/{data_source_id}/query` and read schema with
  `GET /v1/data_sources/{data_source_id}`. Database IDs and data source IDs are not
  interchangeable; resolve a database URL/ID to its data source via `GET /v1/databases/{id}`.
- With `2026-12-01`, search and data source queries return **only the title property** unless
  `filter_properties` is passed (the API client supports repeated `filter_properties` query
  parameters). Status filters use `group_equals` / `group_does_not_equal` for groups; the old
  `archived` field is replaced by `in_trash` (since `2026-03-11`).

API client surface (`src/api.rs`): `NotionClient` with `get_self()`, `retrieve_database(id)`,
`retrieve_data_source(id)`, `query_data_source(id, body)` and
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
(`rev = "3f03bc3cb8b372209d39707a749b817ef7234560"`); `Cargo.lock` is committed for
reproducibility. Build and validate from the repo root:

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
(mock transport), flattening fixtures, models and manifest; host `http_request`/`secret_get` are
shimmed on native targets, so live Notion calls only happen inside DevOsd.

For local development against an SDK checkout, temporarily point `devosd` at a local path
(`devosd = { package = "dev-osd-plugin-sdk", path = "F:\\projects\\DevOsd-plugin-sdk" }`) or
use a Cargo patch override — do **not** commit a machine-local path dependency; keep the pinned
git `rev` in `Cargo.toml`.

## Layout

- `src/lib.rs` — `#[devosd::plugin]` metadata/manifest, `fetch`, Connect/Test cache and views.
- `src/api.rs` — HTTP client wrapper, headers, URL/query building, error mapping.
- `src/flatten.rs` — property flattening and date/number/rich-text helpers.
- `src/model.rs` — `UserMe` and `Page` models.
- `devosd-plugin.json`, `plugin.wasm` — publishable plugin package at repo root.
- `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml` — pinned build configuration.
- `LICENSE` — MIT.

## License

MIT — see [LICENSE](LICENSE). Copyright (c) 2026 milanpasic92.
