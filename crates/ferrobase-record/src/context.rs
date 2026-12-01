//! Request-side metadata carried by the future record service pipeline.

use std::collections::BTreeMap;

use serde_json::Value;

/// The authenticated identity that triggered a record operation.
///
/// This is deliberately a plain struct instead of a trait object: the record
/// crate must not depend on `ferrobase-auth` or `ferrobase-core`. The service
/// layer can construct it from either a superuser token or an auth record.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Actor {
    /// Auth record id, empty for an anonymous caller.
    pub id: String,
    /// Auth collection name, empty for an anonymous caller.
    pub collection: String,
    /// Whether the actor authenticated as a PocketBase superuser.
    pub is_superuser: bool,
}

impl Actor {
    /// An anonymous (unauthenticated) caller.
    pub fn anonymous() -> Self {
        Self::default()
    }

    /// A PocketBase superuser.
    pub fn superuser() -> Self {
        Self {
            is_superuser: true,
            ..Self::default()
        }
    }

    /// An auth record of `collection` with the given record id.
    pub fn record(collection: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            collection: collection.into(),
            is_superuser: false,
        }
    }

    /// Whether this actor is the anonymous caller.
    pub fn is_anonymous(&self) -> bool {
        !self.is_superuser && self.id.is_empty()
    }
}

/// The minimal request metadata a record operation may need.
///
/// W23's save pipeline will expose `@request.*` filter macros and rule
/// evaluation. This struct is the seam for that work: it carries the method,
/// path, PocketBase request context, parsed body, headers and actor without
/// depending on `axum` or `ferrobase-api`. The record model itself does not
/// interpret these values yet.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestContext {
    /// HTTP method (`GET`, `POST`, ...).
    pub method: String,
    /// Request path, for example `/api/collections/posts/records`.
    pub path: String,
    /// PocketBase `@request.context` value (`default`, `expand`, `batch`, ...).
    pub context: String,
    /// Parsed request body, when the request has one.
    pub body: Option<Value>,
    /// Request headers keyed by their lowercased name.
    pub headers: BTreeMap<String, String>,
    /// Authenticated actor, if any.
    pub actor: Option<Actor>,
}

/// PocketBase's `@request.context` value for a normal API request.
pub const REQUEST_CONTEXT_DEFAULT: &str = "default";

impl Default for RequestContext {
    fn default() -> Self {
        Self {
            method: "GET".to_owned(),
            path: "/".to_owned(),
            context: REQUEST_CONTEXT_DEFAULT.to_owned(),
            body: None,
            headers: BTreeMap::new(),
            actor: None,
        }
    }
}

impl RequestContext {
    /// Creates a context for `method` + `path` with the default PocketBase
    /// request context.
    pub fn new(method: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            path: path.into(),
            ..Self::default()
        }
    }

    /// Sets the PocketBase `@request.context` value.
    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = context.into();
        self
    }

    /// Sets the parsed request body.
    pub fn with_body(mut self, body: impl Into<Value>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// Adds a header. The name is stored lowercased; a later value for the
    /// same header replaces the earlier one.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers
            .insert(name.into().to_ascii_lowercase(), value.into());
        self
    }

    /// Sets the authenticated actor.
    pub fn with_actor(mut self, actor: Actor) -> Self {
        self.actor = Some(actor);
        self
    }

    /// Looks up a header case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}
