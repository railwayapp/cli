//! One answer of the engine: a status and a JSON reply, and the shape almost every reply has (`{ where, ...fields }`).

use serde_json::{Map, Value, json};

/// One answer: a status and a JSON reply.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

impl Reply {
    pub fn new(status: u16, body: Value) -> Self {
        Self { status, body }
    }

    pub fn ok(body: Value) -> Self {
        Self::new(200, body)
    }

    /// `{ where, ...fields }` with `status`: the shape of almost every reply. `where_` is the workspace's `where`.
    pub fn with_where(where_: Value, status: u16, fields: Value) -> Self {
        let mut body = Map::new();
        body.insert("where".into(), where_);
        spread(&mut body, fields);
        Self::new(status, Value::Object(body))
    }

    /// A route the engine does not serve yet: 501, never kept.
    pub fn not_implemented(where_: Value, route: &str) -> Self {
        Self::with_where(
            where_,
            501,
            json!({
                "error": format!("{route} is not implemented by this engine yet (railway stack serve)"),
                "route": route,
                "notImplemented": true,
            }),
        )
    }
}

/// `{ ...a, ...b }`: the fields of `fields` (an object) laid over `into`.
pub fn spread(into: &mut Map<String, Value>, fields: Value) {
    if let Value::Object(map) = fields {
        for (key, value) in map {
            into.insert(key, value);
        }
    }
}
