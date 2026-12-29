//! Notion — DevOsd WASM plugin (plugin model v2, host ABI 2.0.0).
//!
//! Package 1 (OSD-64 + OSD-67): repo scaffold, manifest, secret `notion_token` with
//! Connect/Test validation (`GET /v1/users/me`), Notion API client and property flattening.
//! Database tables, discovery and polling are added in later packages on the same repo.
//!
//! Connect/Test: WASM settings forms have no per-plugin action button, so validation happens
//! on fetch. When the token secret is present the plugin calls `GET /v1/users/me` with the
//! pinned `Notion-Version` header. A 401/403 response shows an "Invalid Notion token" error
//! view; a 2xx response shows a connected summary. The validated result is cached in plugin
//! memory for the worker lifetime, keyed by a non-cryptographic fingerprint of the token (the
//! token itself is never stored in the cache), so later refreshes do not call `/users/me`
//! again. A token change changes the fingerprint and triggers re-validation; a worker restart
//! clears the cache.
//!
//! Pinned Notion API version: see [`api::NOTION_VERSION`] (`2026-12-01`). See README for the
//! 2025-09-03 data-source split implications.

mod api;
mod flatten;
mod model;

use api::{ApiError, NOTION_VERSION, NotionClient};
use devosd::{Context, Item, LogLevel, PluginOutput, Result, Tone, View};
use model::UserMe;
use std::sync::Mutex;

pub use api::{
    ApiError as NotionApiError, HttpTransport as NotionHttpTransport, NotionClient as NotionApiClient,
    NOTION_BASE_URL, NOTION_VERSION as PINNED_NOTION_VERSION, USER_AGENT, map_http_error,
};
pub use flatten::{
    EMPTY_DISPLAY, extract_relation_ids, flatten_properties, flatten_property,
    flatten_property_or_dash, flatten_property_with_relations, format_datetime,
};
pub use model::{Page, UserMe as NotionUser};

const TOKEN_SECRET_KEY: &str = "notion_token";
const REFRESH_SECONDS: u64 = 60;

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

static CONNECTION_CACHE: Mutex<Option<CachedConnection>> = Mutex::new(None);

fn cache_get() -> Option<CachedConnection> {
    match CONNECTION_CACHE.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn cache_set(entry: CachedConnection) {
    match CONNECTION_CACHE.lock() {
        Ok(mut guard) => *guard = Some(entry),
        Err(poisoned) => *poisoned.into_inner() = Some(entry),
    }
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

fn connected_output(user: &UserMe) -> PluginOutput {
    let label = user
        .workspace_name
        .as_deref()
        .filter(|workspace| !workspace.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| user.display_name());
    let mut view = View::new().with_summary(format!("Notion connected — {label}"), Tone::Ok);
    if let Some(workspace) = user.workspace_name.as_deref() {
        view = view.with_item(
            Item::new("Workspace")
                .id("notion-workspace")
                .label("WORKSPACE")
                .value(workspace),
        );
    }
    view = view.with_item(
        Item::new(format!("Connected as {}", user.display_name()))
            .id("notion-bot")
            .label("INTEGRATION")
            .value(if user.user_type.is_empty() {
                "connected".to_string()
            } else {
                user.user_type.clone()
            }),
    );
    view = view.with_item(
        Item::new("Notion tables are coming in the next step.")
            .id("notion-next-step")
            .label("NEXT"),
    );
    PluginOutput::new(view).with_next_refresh_seconds(REFRESH_SECONDS)
}

fn invalid_token_output(status: u16, code: &str) -> PluginOutput {
    let detail = if code.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}, {code}")
    };
    PluginOutput::new(View::from_error(format!(
        "Invalid Notion token ({detail}). Check the Notion Integration Token in plugin settings."
    )))
    .with_next_refresh_seconds(REFRESH_SECONDS)
}

#[devosd::plugin(
    id = "notion",
    name = "Notion",
    description = "Notion integration for DevOsd: validates your Internal Integration Token and lays the groundwork for Notion database tables in the OSD.",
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
        return Ok(PluginOutput::from_error(
            "Notion token is not configured. Set the Notion Integration Token in plugin settings.",
        )
        .with_next_refresh_seconds(REFRESH_SECONDS));
    };

    let fingerprint = token_fingerprint(&token);
    if let Some(cached) = cache_get() {
        if cached.token_fingerprint == fingerprint {
            return Ok(match cached.state {
                ConnectionState::Connected { user } => connected_output(&user),
                ConnectionState::InvalidToken { status, code } => invalid_token_output(status, &code),
            });
        }
    }

    let client = NotionClient::new(&token, ctx);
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
            cache_set(CachedConnection {
                token_fingerprint: fingerprint,
                state: ConnectionState::Connected { user: user.clone() },
            });
            Ok(connected_output(&user))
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
            cache_set(CachedConnection {
                token_fingerprint: fingerprint,
                state: ConnectionState::InvalidToken {
                    status,
                    code: code.clone(),
                },
            });
            Ok(invalid_token_output(status, &code))
        }
        Err(other) => {
            ctx.log(
                LogLevel::Warn,
                &format!("Notion token validation failed: {other}"),
            );
            Ok(PluginOutput::from_error(format!(
                "Could not reach Notion: {other}"
            ))
            .with_next_refresh_seconds(REFRESH_SECONDS))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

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
    fn missing_token_returns_configuration_error_view() {
        let output = fetch(&Context::default()).unwrap();
        let error = output.view.error.expect("error view expected");
        assert!(error.contains("Notion token is not configured"));
        assert!(output.next_refresh_seconds.is_none() || output.next_refresh_seconds == Some(60));
    }

    #[test]
    fn connected_output_shows_summary_and_stable_items() {
        let output = connected_output(&bot_user());
        let view = &output.view;
        assert!(view.error.is_none());
        assert_eq!(
            view.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("Notion connected — Acme Workspace")
        );
        assert_eq!(view.summary.as_ref().map(|summary| summary.tone), Some(Tone::Ok));
        let ids: Vec<&str> = view
            .items
            .iter()
            .map(|item| item.id.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(ids, vec!["notion-workspace", "notion-bot", "notion-next-step"]);
        assert_eq!(view.items[0].value.as_deref(), Some("Acme Workspace"));
        assert_eq!(view.items[1].text, "Connected as DevOsd Integration");
        assert_eq!(output.next_refresh_seconds, Some(60));

        let mut no_workspace = bot_user();
        no_workspace.workspace_name = None;
        let output = connected_output(&no_workspace);
        assert_eq!(
            output.view.summary.as_ref().map(|summary| summary.text.as_str()),
            Some("Notion connected — DevOsd Integration")
        );
        assert_eq!(output.view.items.len(), 2);
    }

    #[test]
    fn invalid_token_output_is_clear_error_not_crash() {
        let output = invalid_token_output(401, "unauthorized");
        let error = output.view.error.unwrap();
        assert!(error.starts_with("Invalid Notion token"));
        assert!(error.contains("HTTP 401"));
        assert!(error.contains("unauthorized"));

        let without_code = invalid_token_output(403, "");
        let error = without_code.view.error.unwrap();
        assert!(error.starts_with("Invalid Notion token"));
        assert!(error.contains("HTTP 403"));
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
    fn cache_roundtrip_and_fingerprint_matching() {
        cache_set(CachedConnection {
            token_fingerprint: 42,
            state: ConnectionState::Connected { user: bot_user() },
        });
        let cached = cache_get().expect("cache entry expected");
        assert_eq!(cached.token_fingerprint, 42);
        match cached.state {
            ConnectionState::Connected { user } => assert_eq!(user.id, bot_user().id),
            other => panic!("unexpected cache state: {other:?}"),
        }
        cache_set(CachedConnection {
            token_fingerprint: 42,
            state: ConnectionState::InvalidToken {
                status: 401,
                code: "unauthorized".to_string(),
            },
        });
        let cached = cache_get().unwrap();
        assert!(matches!(
            cached.state,
            ConnectionState::InvalidToken { status: 401, .. }
        ));
    }
}
