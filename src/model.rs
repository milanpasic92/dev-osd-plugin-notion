//! Notion object models used by the plugin (token owner user, page objects and properties).

use crate::api::ApiError;
use crate::flatten::{EMPTY_DISPLAY, flatten_property, flatten_properties};
use serde_json::{Map, Value};

/// The user returned by `GET /v1/users/me` (normally the token's bot user).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UserMe {
    /// User ID.
    pub id: String,
    /// Display name (`""` when Notion returns `null`).
    pub name: String,
    /// `"bot"` for integration tokens, `"person"` for user tokens.
    pub user_type: String,
    /// Bot workspace name when present.
    pub workspace_name: Option<String>,
    /// Bot workspace ID when present.
    pub workspace_id: Option<String>,
    /// Name of the user who owns the integration, when present.
    pub owner_name: Option<String>,
}

impl UserMe {
    /// Parses a Notion user object (`object: "user"`); rejects non-user objects.
    pub fn from_value(value: &Value) -> Result<Self, ApiError> {
        let object = value
            .as_object()
            .ok_or_else(|| ApiError::Parse("expected a Notion user object".to_string()))?;
        if let Some(kind) = object.get("object").and_then(Value::as_str) {
            if kind != "user" {
                return Err(ApiError::Parse(format!(
                    "expected Notion object 'user', got '{kind}'"
                )));
            }
        }
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            return Err(ApiError::Parse(
                "Notion user object is missing 'id'".to_string(),
            ));
        }
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let user_type = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let bot = object.get("bot").and_then(Value::as_object);
        let workspace_name = bot
            .and_then(|bot| bot.get("workspace_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let workspace_id = bot
            .and_then(|bot| bot.get("workspace_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let owner_name = bot
            .and_then(|bot| bot.get("owner"))
            .and_then(Value::as_object)
            .and_then(|owner| owner.get("user"))
            .and_then(Value::as_object)
            .and_then(|user| user.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        Ok(Self {
            id,
            name,
            user_type,
            workspace_name,
            workspace_id,
            owner_name,
        })
    }

    /// Best display label: bot name, then workspace name, then a generic fallback.
    pub fn display_name(&self) -> String {
        if !self.name.trim().is_empty() {
            return self.name.clone();
        }
        if let Some(workspace) = self.workspace_name.as_deref() {
            return workspace.to_string();
        }
        "Notion integration".to_string()
    }
}

/// A Notion page object (row or standalone page) with its `properties` map.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// Page ID.
    pub id: String,
    /// Notion URL of the page (`""` when absent).
    pub url: String,
    /// ISO-8601 creation time (`""` when absent).
    pub created_time: String,
    /// ISO-8601 last-edited time (`""` when absent).
    pub last_edited_time: String,
    /// Whether the page is in the trash (`in_trash` or legacy `archived`).
    pub in_trash: bool,
    /// Parent ID when the page is parented by a database, data source, page or block.
    pub parent_id: Option<String>,
    /// Raw Notion `properties` map.
    pub properties: Map<String, Value>,
}

impl Page {
    /// Parses a Notion page object. Requires an object with a non-empty string `id`.
    pub fn from_value(value: &Value) -> Result<Self, ApiError> {
        let object = value
            .as_object()
            .ok_or_else(|| ApiError::Parse("expected a Notion page object".to_string()))?;
        if let Some(kind) = object.get("object").and_then(Value::as_str) {
            if kind != "page" {
                return Err(ApiError::Parse(format!(
                    "expected Notion object 'page', got '{kind}'"
                )));
            }
        }
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            return Err(ApiError::Parse(
                "Notion page object is missing 'id'".to_string(),
            ));
        }
        let url = string_field(object, "url");
        let created_time = string_field(object, "created_time");
        let last_edited_time = string_field(object, "last_edited_time");
        let in_trash = object
            .get("in_trash")
            .or_else(|| object.get("archived"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parent_id = object
            .get("parent")
            .and_then(Value::as_object)
            .and_then(|parent| {
                ["data_source_id", "database_id", "page_id", "block_id"]
                    .into_iter()
                    .find_map(|key| parent.get(key).and_then(Value::as_str))
            })
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let properties = object
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        Ok(Self {
            id,
            url,
            created_time,
            last_edited_time,
            in_trash,
            parent_id,
            properties,
        })
    }

    /// Flattened text of the page's `title`-type property (`""` when missing).
    pub fn title(&self) -> String {
        self.properties
            .values()
            .find(|property| property.get("type").and_then(Value::as_str) == Some("title"))
            .map(flatten_property)
            .unwrap_or_default()
    }

    /// Flattened text of the named property (`""` when missing/empty).
    pub fn property(&self, name: &str) -> String {
        self.properties
            .get(name)
            .map(flatten_property)
            .unwrap_or_default()
    }

    /// Flattened text of the named property, or `"—"` when missing/empty.
    pub fn property_or_dash(&self, name: &str) -> String {
        let value = self.property(name);
        if value.trim().is_empty() {
            EMPTY_DISPLAY.to_string()
        } else {
            value
        }
    }

    /// All properties flattened as `(name, text)` pairs.
    pub fn flattened_properties(&self) -> Vec<(String, String)> {
        flatten_properties(&self.properties)
    }
}

fn string_field(object: &Map<String, Value>, key: &str) -> String {
    object
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_bot_user_and_person_user() {
        let bot = json!({
            "object": "user",
            "id": "16f3e1c2-9b6a-4f5e-8f1a-7c2d3e4f5a6b",
            "name": "DevOsd Integration",
            "avatar_url": null,
            "type": "bot",
            "bot": {
                "owner": { "type": "workspace", "workspace": true },
                "workspace_id": "0d1e2f3a-4b5c-6d7e-8f90-a1b2c3d4e5f6",
                "workspace_limits": { "max_file_upload_size_in_bytes": 5242880 },
                "workspace_name": "Acme Workspace"
            }
        });
        let user = UserMe::from_value(&bot).unwrap();
        assert_eq!(user.user_type, "bot");
        assert_eq!(user.workspace_name.as_deref(), Some("Acme Workspace"));
        assert_eq!(user.display_name(), "DevOsd Integration");
        assert_eq!(user.owner_name, None);

        let owned = json!({
            "object": "user",
            "id": "u2",
            "name": null,
            "avatar_url": null,
            "type": "bot",
            "bot": {
                "owner": { "type": "user", "user": { "object": "user", "id": "u1", "name": "Ana", "type": "person", "person": { "email": "ana@example.com", "email_verified": true } } },
                "workspace_id": "ws1",
                "workspace_limits": { "max_file_upload_size_in_bytes": 5242880 },
                "workspace_name": null
            }
        });
        let user = UserMe::from_value(&owned).unwrap();
        assert_eq!(user.name, "");
        assert_eq!(user.owner_name.as_deref(), Some("Ana"));
        assert_eq!(user.workspace_name, None);
        assert_eq!(user.display_name(), "Notion integration");

        let person = json!({
            "object": "user",
            "id": "u3",
            "name": "Ana",
            "avatar_url": null,
            "type": "person",
            "person": { "email": "ana@example.com", "email_verified": true }
        });
        let user = UserMe::from_value(&person).unwrap();
        assert_eq!(user.user_type, "person");
        assert_eq!(user.workspace_name, None);

        assert!(UserMe::from_value(&json!({"object":"page","id":"x"})).is_err());
        assert!(UserMe::from_value(&json!({"object":"user"})).is_err());
        assert!(UserMe::from_value(&json!("nope")).is_err());
    }

    #[test]
    fn parses_page_object_and_flattens_properties() {
        let page_json = json!({
            "object": "page",
            "id": "2f9c8a7b-1d2e-4f3a-9b8c-7d6e5f4a3b2c",
            "created_time": "2026-12-20T09:00:00.000Z",
            "last_edited_time": "2026-12-29T12:15:00.000Z",
            "archived": false,
            "in_trash": false,
            "url": "https://www.notion.so/2f9c8a7b1d2e4f3a9b8c7d6e5f4a3b2c",
            "parent": {
                "type": "data_source_id",
                "data_source_id": "d9824bdc-8445-4327-be8b-5b47500af6ce",
                "database_id": "8a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9"
            },
            "properties": {
                "Name": {
                    "id": "title",
                    "type": "title",
                    "title": [
                        { "type": "text", "text": { "content": "Fix tray menu" }, "plain_text": "Fix tray menu", "href": null }
                    ]
                },
                "Status": {
                    "id": "st",
                    "type": "status",
                    "status": { "id": "s1", "name": "In Progress", "color": "blue", "description": null }
                },
                "Priority": {
                    "id": "pr",
                    "type": "select",
                    "select": { "id": "p1", "name": "High", "color": "red", "description": null }
                },
                "Due": {
                    "id": "due",
                    "type": "date",
                    "date": { "start": "2026-12-30T17:00:00.000Z", "end": null, "time_zone": null }
                },
                "Done": {
                    "id": "done",
                    "type": "checkbox",
                    "checkbox": false
                },
                "Empty": {
                    "id": "empty",
                    "type": "rich_text",
                    "rich_text": []
                }
            }
        });
        let page = Page::from_value(&page_json).unwrap();
        assert_eq!(page.id, "2f9c8a7b-1d2e-4f3a-9b8c-7d6e5f4a3b2c");
        assert_eq!(page.url, "https://www.notion.so/2f9c8a7b1d2e4f3a9b8c7d6e5f4a3b2c");
        assert_eq!(page.created_time, "2026-12-20T09:00:00.000Z");
        assert_eq!(page.last_edited_time, "2026-12-29T12:15:00.000Z");
        assert!(!page.in_trash);
        assert_eq!(
            page.parent_id.as_deref(),
            Some("d9824bdc-8445-4327-be8b-5b47500af6ce")
        );
        assert_eq!(page.title(), "Fix tray menu");
        assert_eq!(page.property("Status"), "In Progress");
        assert_eq!(page.property("Priority"), "High");
        assert_eq!(page.property("Due"), "2026-12-30 17:00 UTC");
        assert_eq!(page.property("Done"), "No");
        assert_eq!(page.property("Empty"), "");
        assert_eq!(page.property_or_dash("Empty"), "—");
        assert_eq!(page.property("Missing"), "");
        assert_eq!(page.property_or_dash("Missing"), "—");
        assert_eq!(page.flattened_properties().len(), 6);
    }

    #[test]
    fn rejects_non_page_values_and_handles_minimal_pages() {
        assert!(Page::from_value(&json!({"object":"database","id":"db"})).is_err());
        assert!(Page::from_value(&json!({"object":"page"})).is_err());
        assert!(Page::from_value(&json!("page")).is_err());

        let minimal = Page::from_value(&json!({ "id": "p1" })).unwrap();
        assert_eq!(minimal.url, "");
        assert_eq!(minimal.parent_id, None);
        assert!(!minimal.in_trash);
        assert!(minimal.properties.is_empty());
        assert_eq!(minimal.title(), "");

        let archived = Page::from_value(&json!({ "id": "p2", "archived": true })).unwrap();
        assert!(archived.in_trash);
    }
}
