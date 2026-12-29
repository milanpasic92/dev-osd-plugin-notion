//! Shared mock HTTP transport and small helpers for native unit tests.

use crate::api::HttpTransport;
use devosd::{Error, HttpRequest, HttpResponse};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum MockReply {
    Json(u16, Value),
    Status(u16, String),
    /// HTTP response with one extra header (for example `Retry-After` on a 429).
    JsonWithHeader(u16, Value, &'static str, &'static str),
    HostError(String, String),
}

pub struct ScriptedTransport {
    replies: RefCell<VecDeque<MockReply>>,
    requests: RefCell<Vec<HttpRequest>>,
}

impl ScriptedTransport {
    pub fn new(replies: Vec<MockReply>) -> Self {
        Self {
            replies: RefCell::new(replies.into_iter().collect()),
            requests: RefCell::new(Vec::new()),
        }
    }

    pub fn requests(&self) -> Vec<HttpRequest> {
        self.requests.borrow().clone()
    }
}

impl HttpTransport for ScriptedTransport {
    fn send(&self, request: &HttpRequest) -> devosd::Result<HttpResponse> {
        self.requests.borrow_mut().push(request.clone());
        let reply = self
            .replies
            .borrow_mut()
            .pop_front()
            .expect("unexpected HTTP request (no scripted reply left)");
        match reply {
            MockReply::Json(status, value) => Ok(HttpResponse {
                status,
                headers: BTreeMap::new(),
                body: value.to_string(),
            }),
            MockReply::Status(status, body) => Ok(HttpResponse {
                status,
                headers: BTreeMap::new(),
                body,
            }),
            MockReply::JsonWithHeader(status, value, name, header_value) => {
                let mut headers = BTreeMap::new();
                headers.insert(name.to_string(), header_value.to_string());
                Ok(HttpResponse {
                    status,
                    headers,
                    body: value.to_string(),
                })
            }
            MockReply::HostError(code, message) => Err(Error::Host { code, message }),
        }
    }
}

pub fn request_json(request: &HttpRequest) -> Value {
    serde_json::from_str(request.body.as_deref().unwrap_or("{}"))
        .expect("request body is not valid JSON")
}
