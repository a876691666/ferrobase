//! Realtime wire messages and SSE framing.
//!
//! A PocketBase realtime message is a `{name, data}` pair. Over the wire it is
//! encoded as an SSE frame by `subscriptions.Message.WriteSSE`:
//!
//! ```text
//! id:<clientId>\nevent:<name>\ndata:<json>\n\n
//! ```
//!
//! Notes on the exact bytes (all verified against Go):
//!
//! - there is **no space** after `id:`, `event:` or `data:`;
//! - the `id:` field carries the **client id** (PocketBase passes
//!   `client.Id()` as the event id), not a message sequence number;
//! - no `retry:` field is written;
//! - the frame ends with two newlines.

use std::io::{self, Write};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Event name of the first message sent on a new connection.
///
/// Its data is `{"clientId":"<id>"}`; see [`Message::pb_connect`].
pub const PB_CONNECT: &str = "PB_CONNECT";

/// Topic used by the OAuth2 "all in one" redirect flow (`apis/realtime.go`).
pub const OAUTH2_TOPIC: &str = "@oauth2";

/// A realtime message: an event name plus an opaque JSON payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// SSE event name.
    ///
    /// For record broadcasts PocketBase uses the client's **full subscription
    /// string** (including `?options=...`), not the bare topic.
    pub name: String,

    /// JSON payload written verbatim after `data:`.
    pub data: Bytes,
}

impl Message {
    /// Creates a message from a name and any byte payload.
    pub fn new(name: impl Into<String>, data: impl Into<Bytes>) -> Self {
        Self {
            name: name.into(),
            data: data.into(),
        }
    }

    /// Creates a message whose payload is the compact JSON encoding of
    /// `value`.
    pub fn json(
        name: impl Into<String>,
        value: &impl Serialize,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::new(name, serde_json::to_vec(value)?))
    }

    /// Creates the `PB_CONNECT` message for a freshly connected client.
    ///
    /// The payload is exactly `{"clientId":"<client_id>"}`, matching
    /// `apis/realtime.go`.
    pub fn pb_connect(client_id: &str) -> Self {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct PbConnectPayload<'a> {
            client_id: &'a str,
        }

        let payload = serde_json::to_vec(&PbConnectPayload { client_id })
            .unwrap_or_else(|_| b"{\"clientId\":\"\"}".to_vec());

        Self::new(PB_CONNECT, payload)
    }

    /// Creates a record change broadcast (`{"record":...,"action":...}`).
    ///
    /// This is the `recordData` shape used by `realtimeBroadcastRecord` in
    /// `apis/realtime.go`.
    pub fn record(
        name: impl Into<String>,
        action: RecordAction,
        record: Value,
    ) -> Result<Self, serde_json::Error> {
        #[derive(Serialize)]
        struct RecordData<'a> {
            record: &'a Value,
            action: &'a str,
        }

        let data = serde_json::to_vec(&RecordData {
            record: &record,
            action: action.as_str(),
        })?;

        Ok(Self::new(name, data))
    }

    /// Creates an `@oauth2` message carrying the redirect payload.
    pub fn oauth2(payload: &impl Serialize) -> Result<Self, serde_json::Error> {
        Self::json(OAUTH2_TOPIC, payload)
    }

    /// Encodes the message as SSE bytes.
    ///
    /// `event_id` is the client id (PocketBase semantics).
    pub fn to_sse_bytes(&self, event_id: &str) -> Bytes {
        let mut out = Vec::with_capacity(
            event_id.len() + self.name.len() + self.data.len() + b"id:\nevent:\ndata:\n\n".len(),
        );
        out.extend_from_slice(b"id:");
        out.extend_from_slice(event_id.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(b"event:");
        out.extend_from_slice(self.name.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(b"data:");
        out.extend_from_slice(&self.data);
        out.extend_from_slice(b"\n\n");
        Bytes::from(out)
    }

    /// Writes the message as SSE into `writer`, mirroring Go's
    /// `Message.WriteSSE(w, eventId)`.
    ///
    /// The bytes are identical to [`Message::to_sse_bytes`].
    pub fn write_sse<W: Write>(&self, writer: &mut W, event_id: &str) -> io::Result<()> {
        writer.write_all(&self.to_sse_bytes(event_id))
    }
}

/// Record mutation action carried by a record broadcast payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecordAction {
    /// A record was created.
    Create,
    /// A record was updated.
    Update,
    /// A record was deleted.
    Delete,
}

impl RecordAction {
    /// Lowercase action name used on the wire (`create`, `update`, `delete`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_framing_matches_go() {
        let message = Message::new("test_name", "test_data");

        let mut out = Vec::new();
        message.write_sse(&mut out, "test_id").expect("write sse");

        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "id:test_id\nevent:test_name\ndata:test_data\n\n"
        );
    }

    #[test]
    fn sse_framing_has_no_spaces_and_no_retry() {
        let frame = Message::new("users/1", br#"{"a":1}"#.to_vec()).to_sse_bytes("client-1");

        assert_eq!(
            frame.as_ref(),
            &b"id:client-1\nevent:users/1\ndata:{\"a\":1}\n\n"[..]
        );
        assert!(!frame.windows(6).any(|window| window == &b"retry:"[..]));
    }

    #[test]
    fn pb_connect_payload_matches_go() {
        let message = Message::pb_connect("abc123");

        assert_eq!(message.name, PB_CONNECT);
        assert_eq!(message.data.as_ref(), &br#"{"clientId":"abc123"}"#[..]);
    }

    #[test]
    fn record_payload_shape_matches_go() {
        let record = serde_json::json!({"id": "r1", "title": "hello"});
        let message = Message::record("users/*", RecordAction::Create, record).expect("record msg");

        assert_eq!(message.name, "users/*");
        let decoded: Value = serde_json::from_slice(&message.data).expect("json");
        assert_eq!(decoded["action"], "create");
        assert_eq!(decoded["record"]["id"], "r1");
        // Go marshals `record` before `action` (struct field order).
        assert!(message.data.starts_with(br#"{"record":{"#));
    }

    #[test]
    fn record_actions_serialize_lowercase() {
        let encoded = serde_json::to_string(&RecordAction::Delete).expect("serialize");
        assert_eq!(encoded, "\"delete\"");
        assert_eq!(RecordAction::Update.as_str(), "update");
    }

    #[test]
    fn oauth2_message_uses_topic_as_name() {
        let payload = serde_json::json!({"state": "s", "code": "c"});
        let message = Message::oauth2(&payload).expect("oauth2");

        assert_eq!(message.name, OAUTH2_TOPIC);
        let decoded: Value = serde_json::from_slice(&message.data).expect("json");
        assert_eq!(decoded, payload);
    }
}
