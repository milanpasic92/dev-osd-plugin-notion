//! Notion API client built on the DevOsd host `http_request` function.
//!
//! All requests go to `https://api.notion.com/v1` (the only host in the manifest
//! `capabilities.http` allowlist) with a pinned `Notion-Version` header.
//!
//! Pinned API version: **2026-12-01** (latest stable Notion API version as of 2026-12-29).
//! The 2025-09-03 "data source split" is in effect: databases are containers and rows live in
//! data sources, so querying rows uses `POST /v1/data_sources/{data_source_id}/query` (a database
//! ID is not accepted there; resolve it with `GET /v1/databases/{database_id}` -> `data_sources[]`
//! or use the data source ID directly). With `2026-12-01`, a data source query returns only the
//! title property unless `filter_properties` is passed.

use crate::model::UserMe;
use devosd::{Context, Error, HttpRequest, HttpResponse};
use serde_json::Value;

/// Pinned `Notion-Version` header value (current stable version).
pub const NOTION_VERSION: &str = "2026-12-01";
/// Notion API base URL (host `api.notion.com`).
pub const NOTION_BASE_URL: &str = "https://api.notion.com/v1";
/// `User-Agent` sent with every request.
pub const USER_AGENT: &str = "DevOsd-Notion-Plugin/0.2.0";
/// Default global backoff when a `429` has no usable `Retry-After` (HTTP-date / missing).
pub const DEFAULT_RETRY_AFTER_SECONDS: u64 = 60;
/// Minimum global backoff for a `429` (in seconds).
pub const MIN_RATE_LIMIT_BACKOFF_SECONDS: u64 = 10;
/// Host clamp lower bound for `nextRefreshSeconds` / backoff values.
pub const MIN_NEXT_REFRESH_CLAMP_SECONDS: u64 = 5;
/// Host clamp upper bound for `nextRefreshSeconds` / backoff values.
pub const MAX_NEXT_REFRESH_CLAMP_SECONDS: u64 = 3600;

/// Deterministic per-fetch Notion API request budget.
///
/// The WASM sandbox has no wall clock or sleep, so the plugin cannot pace requests inside one
/// `devosd_fetch` call. Instead each cycle may make at most [`crate::MAX_API_CALLS_PER_CYCLE`]
/// HTTP requests and defers the rest with a short `nextRefreshSeconds` (10 s backlog cadence).
/// Callers explicitly [`consume`](Self::consume) one slot before each request so the budget can
/// never be exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestBudget {
    remaining: u32,
}

impl RequestBudget {
    /// Creates a budget for `limit` HTTP requests.
    pub const fn new(limit: u32) -> Self {
        Self { remaining: limit }
    }

    /// Requests left in this cycle.
    #[allow(dead_code)]
    pub const fn remaining(self) -> u32 {
        self.remaining
    }

    /// `true` when no requests may be made in this cycle.
    pub const fn exhausted(&self) -> bool {
        self.remaining == 0
    }

    /// Consumes one request slot; returns `false` (without consuming) when exhausted.
    pub fn consume(&mut self) -> bool {
        if self.remaining == 0 {
            false
        } else {
            self.remaining -= 1;
            true
        }
    }
}

/// Computes the global rate-limit backoff for a `429` response:
/// `max(retry_after.unwrap_or(60), 10)` clamped to `5..=3600` seconds. HTTP-date or missing
/// `Retry-After` values map to the 60 s default (see [`parse_retry_after`]).
pub fn rate_limit_backoff(retry_after: Option<u64>) -> u64 {
    retry_after
        .unwrap_or(DEFAULT_RETRY_AFTER_SECONDS)
        .max(MIN_RATE_LIMIT_BACKOFF_SECONDS)
        .clamp(MIN_NEXT_REFRESH_CLAMP_SECONDS, MAX_NEXT_REFRESH_CLAMP_SECONDS)
}

/// Errors produced by the Notion API client. Never contains the integration token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// HTTP 401 or 403 (invalid token / rejected credentials).
    Auth {
        status: u16,
        code: String,
        message: String,
    },
    /// HTTP 404 (object not found or not shared with the integration).
    NotFound { code: String, message: String },
    /// HTTP 429 (rate limited). `retry_after` is the parsed `Retry-After` header when it is a
    /// decimal number of seconds (the form Notion sends); RFC 7231 HTTP-date values are not
    /// converted (no clock access in the WASM sandbox) and yield `None`.
    RateLimited {
        retry_after: Option<u64>,
        code: String,
        message: String,
    },
    /// Any other non-2xx HTTP status.
    Http {
        status: u16,
        code: String,
        message: String,
    },
    /// The host `http_request` call failed (timeout, network, not_allowed, too_large, ...).
    Transport { code: String, message: String },
    /// The response could not be parsed as JSON or did not have the expected shape.
    Parse(String),
}

impl ApiError {
    /// `true` for 401/403 responses (invalid token / credentials rejected).
    pub fn is_auth(&self) -> bool {
        matches!(self, ApiError::Auth { .. })
    }

    /// `true` for 429 responses.
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, ApiError::RateLimited { .. })
    }

    /// Backoff seconds to apply for a `429` response (`None` for any other error).
    pub fn rate_limit_backoff_seconds(&self) -> Option<u64> {
        match self {
            ApiError::RateLimited { retry_after, .. } => Some(rate_limit_backoff(*retry_after)),
            _ => None,
        }
    }

    /// HTTP status for error variants that came from an HTTP response.
    pub fn status(&self) -> Option<u16> {
        match self {
            ApiError::Auth { status, .. } | ApiError::Http { status, .. } => Some(*status),
            ApiError::NotFound { .. } => Some(404),
            ApiError::RateLimited { .. } => Some(429),
            ApiError::Transport { .. } | ApiError::Parse(_) => None,
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Auth {
                status,
                code,
                message,
            } => write_auth_error(f, *status, code, message),
            ApiError::NotFound { code, message } => {
                write!(f, "Notion resource not found (HTTP 404, {code})")?;
                write_message(f, message)
            }
            ApiError::RateLimited {
                retry_after,
                code,
                message,
            } => {
                write!(f, "Notion API rate limited (HTTP 429, {code})")?;
                if let Some(seconds) = retry_after {
                    write!(f, ", retry after {seconds}s")?;
                }
                write_message(f, message)
            }
            ApiError::Http {
                status,
                code,
                message,
            } => {
                write!(f, "Notion API error (HTTP {status}, {code})")?;
                write_message(f, message)
            }
            ApiError::Transport { code, message } => {
                write!(f, "Notion request failed ({code})")?;
                write_message(f, message)
            }
            ApiError::Parse(message) => write!(f, "Invalid Notion API response: {message}"),
        }
    }
}

impl std::error::Error for ApiError {}

fn write_auth_error(
    f: &mut std::fmt::Formatter<'_>,
    status: u16,
    code: &str,
    message: &str,
) -> std::fmt::Result {
    write!(f, "Notion authentication failed (HTTP {status}, {code})")?;
    write_message(f, message)
}

fn write_message(f: &mut std::fmt::Formatter<'_>, message: &str) -> std::fmt::Result {
    if message.is_empty() {
        Ok(())
    } else {
        write!(f, ": {message}")
    }
}

/// Transport abstraction around the host `http_request` call (mockable in unit tests).
pub trait HttpTransport {
    /// Sends one request through the host and returns the raw response.
    fn send(&self, request: &HttpRequest) -> devosd::Result<HttpResponse>;
}

impl HttpTransport for Context {
    fn send(&self, request: &HttpRequest) -> devosd::Result<HttpResponse> {
        self.http_request(request)
    }
}

/// Notion API client bound to one integration token and a transport.
pub struct NotionClient<'a, T: HttpTransport> {
    token: &'a str,
    transport: &'a T,
}

impl<'a, T: HttpTransport> NotionClient<'a, T> {
    /// Creates a client for the given integration token.
    pub fn new(token: &'a str, transport: &'a T) -> Self {
        Self { token, transport }
    }

    /// Sends one request to `https://api.notion.com/v1{path_and_query}`.
    ///
    /// `path_and_query` must start with `/`. Adds `Authorization`, `Notion-Version`,
    /// `User-Agent` and (when a body is present) `Content-Type: application/json`.
    fn request(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&Value>,
    ) -> Result<Value, ApiError> {
        let url = format!("{NOTION_BASE_URL}{path_and_query}");
        let mut request = HttpRequest::new(method, url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Notion-Version", NOTION_VERSION)
            .header("User-Agent", USER_AGENT);
        if let Some(body) = body {
            let encoded = serde_json::to_string(body)
                .map_err(|e| ApiError::Parse(format!("failed to encode request body: {e}")))?;
            request = request
                .header("Content-Type", "application/json")
                .body(encoded);
        }

        let response = self.transport.send(&request).map_err(map_transport_error)?;
        if !response.is_success() {
            let retry_after = response.headers.get("retry-after").map(String::as_str);
            return Err(map_http_error(response.status, &response.body, retry_after));
        }
        if response.body.trim().is_empty() {
            return Err(ApiError::Parse(format!(
                "empty response body (HTTP {})",
                response.status
            )));
        }
        serde_json::from_str(&response.body)
            .map_err(|e| ApiError::Parse(format!("response is not valid JSON: {e}")))
    }

    /// `GET /v1/users/me` — validates the token and returns the token's bot user.
    pub fn get_self(&self) -> Result<UserMe, ApiError> {
        let value = self.request("GET", &users_me_path(), None)?;
        UserMe::from_value(&value)
    }

    /// `POST /v1/search` — searches pages and data sources by title (pinned API version).
    pub fn search(&self, body: &Value) -> Result<Value, ApiError> {
        self.request("POST", &search_path(), Some(body))
    }

    /// `GET /v1/databases/{database_id}` — retrieves the database container (lists `data_sources`).
    pub fn retrieve_database(&self, database_id: &str) -> Result<Value, ApiError> {
        self.request("GET", &database_path(database_id), None)
    }

    /// `GET /v1/data_sources/{data_source_id}` — retrieves a data source schema.
    pub fn retrieve_data_source(&self, data_source_id: &str) -> Result<Value, ApiError> {
        self.request("GET", &data_source_path(data_source_id), None)
    }

    /// `POST /v1/data_sources/{data_source_id}/query` — queries rows of a data source.
    ///
    /// `body` is the JSON query body (for example `{"page_size": 10}`); pass `{}` for defaults.
    pub fn query_data_source(
        &self,
        data_source_id: &str,
        body: &Value,
    ) -> Result<Value, ApiError> {
        self.query_data_source_with_params(data_source_id, body, &[])
    }

    /// Same as [`Self::query_data_source`] with extra query string parameters
    /// (for example `filter_properties=Name`).
    pub fn query_data_source_with_params(
        &self,
        data_source_id: &str,
        body: &Value,
        params: &[(&str, &str)],
    ) -> Result<Value, ApiError> {
        let path = data_source_query_path(data_source_id, params);
        self.request("POST", &path, Some(body))
    }
}

/// Path of `GET /v1/users/me`.
pub fn users_me_path() -> String {
    "/users/me".to_string()
}

/// Path of `POST /v1/search`.
pub fn search_path() -> String {
    "/search".to_string()
}

/// Path of `GET /v1/databases/{database_id}`.
pub fn database_path(database_id: &str) -> String {
    format!("/databases/{}", encode_path_segment(database_id))
}

/// Path of `GET /v1/data_sources/{data_source_id}`.
pub fn data_source_path(data_source_id: &str) -> String {
    format!("/data_sources/{}", encode_path_segment(data_source_id))
}

/// Path of `POST /v1/data_sources/{data_source_id}/query` with optional query parameters.
pub fn data_source_query_path(data_source_id: &str, params: &[(&str, &str)]) -> String {
    format!(
        "/data_sources/{}/query{}",
        encode_path_segment(data_source_id),
        build_query(params)
    )
}

/// Builds a query string from key/value pairs (`""` when empty, otherwise `?k=v&...`).
pub fn build_query(params: &[(&str, &str)]) -> String {
    if params.is_empty() {
        return String::new();
    }
    let mut out = String::from("?");
    for (index, (key, value)) in params.iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        out.push_str(&encode_query_value(key));
        out.push('=');
        out.push_str(&encode_query_value(value));
    }
    out
}

/// Percent-encodes a value for use in a URL query component (RFC 3986 unreserved characters kept).
pub fn encode_query_value(value: &str) -> String {
    percent_encode(value)
}

/// Percent-encodes a value for use as a single URL path segment.
pub fn encode_path_segment(value: &str) -> String {
    percent_encode(value)
}

fn percent_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }
    encoded
}

fn map_transport_error(error: Error) -> ApiError {
    match error {
        Error::Host { code, message } => ApiError::Transport { code, message },
        other => ApiError::Transport {
            code: "host".to_string(),
            message: other.to_string(),
        },
    }
}

/// Maps a non-2xx Notion HTTP response to an [`ApiError`], extracting the Notion error
/// `code`/`message` when the body is a Notion error object.
pub fn map_http_error(status: u16, body: &str, retry_after: Option<&str>) -> ApiError {
    let (body_code, message) = parse_error_payload(body);
    let code = if body_code.is_empty() {
        default_code_for_status(status).to_string()
    } else {
        body_code
    };
    match status {
        401 | 403 => ApiError::Auth {
            status,
            code,
            message,
        },
        404 => ApiError::NotFound { code, message },
        429 => ApiError::RateLimited {
            retry_after: retry_after.and_then(parse_retry_after),
            code,
            message,
        },
        _ => ApiError::Http {
            status,
            code,
            message,
        },
    }
}

fn parse_error_payload(body: &str) -> (String, String) {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        let code = value
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !code.is_empty() || !message.is_empty() {
            return (code, truncate_message(&message));
        }
    }
    let fallback = body.trim();
    let message = if fallback.is_empty() {
        String::new()
    } else {
        truncate_message(fallback)
    };
    (String::new(), message)
}

fn truncate_message(message: &str) -> String {
    const MAX_CHARS: usize = 200;
    let mut out: String = message.chars().take(MAX_CHARS).collect();
    if message.chars().count() > MAX_CHARS {
        out.push_str("...");
    }
    out
}

/// Parses a `Retry-After` header value.
///
/// Only the decimal-seconds form (for example `Retry-After: 17`) is supported. RFC 7231 also
/// allows an HTTP-date (`Retry-After: Wed, 21 Oct 2026 07:28:00 GMT`); converting that to a
/// relative delay needs the current wall clock, which the WASM sandbox does not provide, so
/// HTTP-date values are deliberately ignored (`None`).
fn parse_retry_after(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok()
}

fn default_code_for_status(status: u16) -> &'static str {
    match status {
        400 => "bad_request",
        401 => "unauthorized",
        403 => "forbidden",
        404 => "object_not_found",
        406 => "row_limit_exceeded",
        409 => "conflict_error",
        429 => "rate_limited",
        500 => "internal_server_error",
        502 => "bad_gateway",
        503 => "service_unavailable",
        504 => "gateway_timeout",
        529 => "service_overload",
        _ => "http_error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    struct MockTransport {
        status: u16,
        body: String,
        headers: BTreeMap<String, String>,
        failure: Option<(String, String)>,
        last_request: RefCell<Option<HttpRequest>>,
    }

    impl MockTransport {
        fn ok(body: &str) -> Self {
            Self {
                status: 200,
                body: body.to_string(),
                headers: BTreeMap::new(),
                failure: None,
                last_request: RefCell::new(None),
            }
        }

        fn status(status: u16, body: &str) -> Self {
            Self {
                status,
                body: body.to_string(),
                headers: BTreeMap::new(),
                failure: None,
                last_request: RefCell::new(None),
            }
        }

        fn with_header(mut self, name: &str, value: &str) -> Self {
            self.headers.insert(name.to_string(), value.to_string());
            self
        }

        fn failing(code: &str, message: &str) -> Self {
            Self {
                status: 0,
                body: String::new(),
                headers: BTreeMap::new(),
                failure: Some((code.to_string(), message.to_string())),
                last_request: RefCell::new(None),
            }
        }

        fn request(&self) -> HttpRequest {
            self.last_request.borrow().clone().expect("request was not sent")
        }
    }

    impl HttpTransport for MockTransport {
        fn send(&self, request: &HttpRequest) -> devosd::Result<HttpResponse> {
            *self.last_request.borrow_mut() = Some(request.clone());
            if let Some((code, message)) = &self.failure {
                return Err(Error::Host {
                    code: code.clone(),
                    message: message.clone(),
                });
            }
            Ok(HttpResponse {
                status: self.status,
                headers: self.headers.clone(),
                body: self.body.clone(),
            })
        }
    }

    const BOT_USER_FIXTURE: &str = r#"{
        "object": "user",
        "id": "16f3e1c2-9b6a-4f5e-8f1a-7c2d3e4f5a6b",
        "name": "DevOsd Integration",
        "avatar_url": null,
        "type": "bot",
        "bot": {
            "owner": { "type": "workspace", "workspace": true },
            "workspace_id": "0d1e2f3a-4b5c-6d7e-8f90-a1b2c3d4e5f6",
            "workspace_limits": { "max_file_upload_size_in_bytes": 5242880 },
            "workspace_name": "Personal Workspace"
        }
    }"#;

    #[test]
    fn urls_and_query_encoding() {
        assert_eq!(users_me_path(), "/users/me");
        assert_eq!(
            database_path("d9824bdc-8445-4327-be8b-5b47500af6ce"),
            "/databases/d9824bdc-8445-4327-be8b-5b47500af6ce"
        );
        assert_eq!(
            data_source_path("a b/c?d"),
            "/data_sources/a%20b%2Fc%3Fd"
        );
        assert_eq!(data_source_query_path("abc", &[]), "/data_sources/abc/query");
        assert_eq!(
            data_source_query_path(
                "abc",
                &[("filter_properties", "Name"), ("filter_properties", "Due Date")]
            ),
            "/data_sources/abc/query?filter_properties=Name&filter_properties=Due%20Date"
        );
        assert_eq!(
            build_query(&[("a&b", "x=y/z")]),
            "?a%26b=x%3Dy%2Fz"
        );
        assert_eq!(encode_path_segment("é"), "%C3%A9");
        assert_eq!(encode_query_value("a-._~b"), "a-._~b");
    }

    #[test]
    fn get_self_sends_pinned_headers_and_parses_bot_user() {
        let transport = MockTransport::ok(BOT_USER_FIXTURE);
        let client = NotionClient::new("secret-test-token", &transport);
        let user = client.get_self().unwrap();

        let request = transport.request();
        assert_eq!(request.method, "GET");
        assert_eq!(request.url, "https://api.notion.com/v1/users/me");
        assert_eq!(
            request
                .headers
                .iter()
                .find(|(name, _)| name == "Authorization")
                .map(|(_, value)| value.as_str()),
            Some("Bearer secret-test-token")
        );
        assert_eq!(
            request
                .headers
                .iter()
                .find(|(name, _)| name == "Notion-Version")
                .map(|(_, value)| value.as_str()),
            Some(NOTION_VERSION)
        );
        assert_eq!(
            request
                .headers
                .iter()
                .find(|(name, _)| name == "User-Agent")
                .map(|(_, value)| value.as_str()),
            Some(USER_AGENT)
        );
        assert_eq!(request.body, None);
        assert_eq!(NOTION_VERSION, "2026-12-01");

        assert_eq!(user.id, "16f3e1c2-9b6a-4f5e-8f1a-7c2d3e4f5a6b");
        assert_eq!(user.name, "DevOsd Integration");
        assert_eq!(user.user_type, "bot");
        assert_eq!(user.workspace_name.as_deref(), Some("Personal Workspace"));
        assert_eq!(
            user.workspace_id.as_deref(),
            Some("0d1e2f3a-4b5c-6d7e-8f90-a1b2c3d4e5f6")
        );
    }

    #[test]
    fn search_sends_pinned_headers_and_body() {
        let transport = MockTransport::ok(r#"{"object":"list","results":[],"has_more":false,"next_cursor":null}"#);
        let client = NotionClient::new("secret-test-token", &transport);
        let body = serde_json::json!({
            "filter": { "property": "object", "value": "data_source" },
            "page_size": 100
        });
        let response = client.search(&body).unwrap();
        assert_eq!(response["object"], "list");

        let request = transport.request();
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, "https://api.notion.com/v1/search");
        assert_eq!(
            request
                .headers
                .iter()
                .find(|(name, _)| name == "Notion-Version")
                .map(|(_, value)| value.as_str()),
            Some(NOTION_VERSION)
        );
        assert_eq!(
            request
                .headers
                .iter()
                .find(|(name, _)| name == "Content-Type")
                .map(|(_, value)| value.as_str()),
            Some("application/json")
        );
        let sent: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(sent, body);
        assert_eq!(search_path(), "/search");
    }

    #[test]
    fn retrieve_and_query_endpoints_build_expected_requests() {
        let transport = MockTransport::ok(r#"{"object":"database","id":"db1","data_sources":[]}"#);
        let client = NotionClient::new("tok", &transport);
        let _ = client.retrieve_database("db1").unwrap();
        assert_eq!(
            transport.request().url,
            "https://api.notion.com/v1/databases/db1"
        );
        assert_eq!(transport.request().method, "GET");

        let transport = MockTransport::ok(r#"{"object":"data_source","id":"ds1"}"#);
        let client = NotionClient::new("tok", &transport);
        let _ = client.retrieve_data_source("ds1").unwrap();
        assert_eq!(
            transport.request().url,
            "https://api.notion.com/v1/data_sources/ds1"
        );

        let transport = MockTransport::ok(r#"{"object":"list","results":[]}"#);
        let client = NotionClient::new("tok", &transport);
        // `filter_properties` is a query parameter only (the POST body schema forbids it).
        let body = serde_json::json!({"page_size": 10});
        let _ = client
            .query_data_source_with_params("ds1", &body, &[("filter_properties", "Name")])
            .unwrap();
        let request = transport.request();
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.url,
            "https://api.notion.com/v1/data_sources/ds1/query?filter_properties=Name"
        );
        assert_eq!(
            request
                .headers
                .iter()
                .find(|(name, _)| name == "Content-Type")
                .map(|(_, value)| value.as_str()),
            Some("application/json")
        );
        assert!(request.body.is_some());
        let sent: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(sent, body);
        assert!(sent.get("filter_properties").is_none());
        assert!(!request.url.contains("filter_properties%5B%5D"));
    }

    #[test]
    fn maps_auth_errors_for_401_and_403() {
        let body = r#"{"object":"error","status":401,"code":"unauthorized","message":"API token is invalid."}"#;
        let transport = MockTransport::status(401, body);
        let client = NotionClient::new("secret-test-token", &transport);
        let error = client.get_self().unwrap_err();
        assert!(error.is_auth());
        match &error {
            ApiError::Auth {
                status,
                code,
                message,
            } => {
                assert_eq!(*status, 401);
                assert_eq!(code, "unauthorized");
                assert_eq!(message, "API token is invalid.");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(error.to_string().contains("HTTP 401"));
        assert!(!error.to_string().contains("secret-test-token"));

        let transport = MockTransport::status(
            403,
            r#"{"object":"error","status":403,"code":"restricted_resource","message":"Insufficient permissions."}"#,
        );
        let client = NotionClient::new("tok", &transport);
        let error = client.get_self().unwrap_err();
        assert!(error.is_auth());
        assert_eq!(error.status(), Some(403));
        assert!(error.to_string().contains("restricted_resource"));
    }

    #[test]
    fn maps_not_found_rate_limit_and_generic_http_errors() {
        let not_found = map_http_error(
            404,
            r#"{"object":"error","status":404,"code":"object_not_found","message":"Could not find data_source with ID: abc."}"#,
            None,
        );
        assert!(matches!(not_found, ApiError::NotFound { .. }));
        assert!(not_found.to_string().contains("HTTP 404"));
        assert!(not_found.to_string().contains("object_not_found"));
        assert!(not_found.to_string().contains("Could not find data_source"));

        let limited = map_http_error(
            429,
            r#"{"object":"error","status":429,"code":"rate_limited","message":"Rate limited"}"#,
            Some("17"),
        );
        assert!(limited.is_rate_limited());
        match &limited {
            ApiError::RateLimited { retry_after, .. } => assert_eq!(*retry_after, Some(17)),
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(limited.to_string().contains("retry after 17s"));

        let limited_no_header = map_http_error(
            429,
            r#"{"object":"error","status":429,"code":"rate_limited","message":"Rate limited"}"#,
            Some("not-a-number"),
        );
        match &limited_no_header {
            ApiError::RateLimited { retry_after, .. } => assert_eq!(*retry_after, None),
            other => panic!("unexpected error: {other:?}"),
        }

        let server = map_http_error(500, "not json", None);
        assert!(matches!(server, ApiError::Http { status: 500, .. }));
        assert!(server.to_string().contains("internal_server_error"));
        assert!(server.to_string().contains("not json"));

        let empty = map_http_error(502, "", None);
        assert!(matches!(empty, ApiError::Http { status: 502, .. }));
        assert!(empty.to_string().contains("bad_gateway"));
    }

    #[test]
    fn http_date_retry_after_is_ignored_by_design() {
        // Documented limitation: only decimal-seconds Retry-After is converted.
        let error = map_http_error(
            429,
            r#"{"object":"error","status":429,"code":"rate_limited","message":"Rate limited"}"#,
            Some("Wed, 21 Oct 2026 07:28:00 GMT"),
        );
        match &error {
            ApiError::RateLimited { retry_after, .. } => assert_eq!(*retry_after, None),
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(!error.to_string().contains("retry after"));
    }

    #[test]
    fn client_maps_rate_limit_header_on_429() {
        let transport = MockTransport::status(
            429,
            r#"{"object":"error","status":429,"code":"rate_limited","message":"Rate limited"}"#,
        )
        .with_header("retry-after", "30");
        let client = NotionClient::new("tok", &transport);
        let error = client.get_self().unwrap_err();
        match &error {
            ApiError::RateLimited { retry_after, code, .. } => {
                assert_eq!(*retry_after, Some(30));
                assert_eq!(code, "rate_limited");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn request_budget_consumes_slots_and_never_goes_negative() {
        let mut budget = RequestBudget::new(3);
        assert_eq!(budget.remaining(), 3);
        assert!(!budget.exhausted());
        assert!(budget.consume());
        assert!(budget.consume());
        assert_eq!(budget.remaining(), 1);
        assert!(budget.consume());
        assert!(budget.exhausted());
        assert_eq!(budget.remaining(), 0);
        assert!(!budget.consume());
        assert_eq!(budget.remaining(), 0);

        let empty = RequestBudget::new(0);
        assert!(empty.exhausted());
    }

    #[test]
    fn rate_limit_backoff_defaults_minimum_and_clamps() {
        // Missing / HTTP-date Retry-After -> default 60 s.
        assert_eq!(rate_limit_backoff(None), 60);
        // Small Retry-After values are raised to the 10 s minimum.
        assert_eq!(rate_limit_backoff(Some(0)), 10);
        assert_eq!(rate_limit_backoff(Some(5)), 10);
        assert_eq!(rate_limit_backoff(Some(9)), 10);
        // Values in range are honored exactly.
        assert_eq!(rate_limit_backoff(Some(10)), 10);
        assert_eq!(rate_limit_backoff(Some(17)), 17);
        assert_eq!(rate_limit_backoff(Some(3600)), 3600);
        // Values above 3600 are clamped to the 3600 s maximum.
        assert_eq!(rate_limit_backoff(Some(3601)), 3600);
        assert_eq!(rate_limit_backoff(Some(u64::MAX)), 3600);

        let limited = map_http_error(429, "{}", Some("17"));
        assert_eq!(limited.rate_limit_backoff_seconds(), Some(17));
        let http_date = map_http_error(
            429,
            "{}",
            Some("Wed, 21 Oct 2026 07:28:00 GMT"),
        );
        assert_eq!(http_date.rate_limit_backoff_seconds(), Some(60));
        let server = map_http_error(500, "{}", None);
        assert_eq!(server.rate_limit_backoff_seconds(), None);
    }

    #[test]
    fn maps_transport_and_parse_failures() {
        let transport = MockTransport::failing("timeout", "request timed out after 15s");
        let client = NotionClient::new("tok", &transport);
        let error = client.get_self().unwrap_err();
        match &error {
            ApiError::Transport { code, .. } => assert_eq!(code, "timeout"),
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(error.to_string().contains("request timed out"));

        let transport = MockTransport::ok("not json");
        let client = NotionClient::new("tok", &transport);
        assert!(matches!(client.get_self(), Err(ApiError::Parse(_))));

        let transport = MockTransport::ok("");
        let client = NotionClient::new("tok", &transport);
        assert!(matches!(client.get_self(), Err(ApiError::Parse(_))));

        let transport = MockTransport::ok(r#"{"object":"page","id":"x"}"#);
        let client = NotionClient::new("tok", &transport);
        assert!(matches!(client.get_self(), Err(ApiError::Parse(_))));
    }
}
