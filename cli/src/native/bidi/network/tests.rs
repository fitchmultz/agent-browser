use serde_json::{json, Value};

use super::RouteEntry;
use crate::native::actions::RouteResponse;

mod dispatcher;
mod downloads;
mod recording;
mod routing;

fn mock_route(pattern: &str, body: &str, status: u16) -> RouteEntry {
    RouteEntry {
        url_pattern: pattern.to_string(),
        response: Some(RouteResponse {
            status: Some(status),
            body: Some(body.to_string()),
            content_type: None,
            headers: None,
            allow_origin: None,
        }),
        abort: false,
        resource_types: Vec::new(),
    }
}

fn request_event(method: &str, id: &str, url: &str, blocked: bool) -> Value {
    json!({
        "type": "event",
        "method": method,
        "params": {
            "isBlocked": blocked,
            "context": "ctx-active",
            "timestamp": 1000,
            "request": {"request": id, "url": url, "method": "GET", "headers": []},
            "response": {"status": 200, "headers": []},
        },
    })
}
