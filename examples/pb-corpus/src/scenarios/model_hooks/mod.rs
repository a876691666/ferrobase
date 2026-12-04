//! model-hooks scenarios: the generic `OnModel*` lifecycle.
//!
//! PocketBase drives record writes through a model layer in addition to the
//! record layer (`OnModelCreate`/`OnModelValidate`/`OnModel*Execute`/
//! `OnModelAfter*Success`/`OnModelAfter*Error`). Ferrobase fires the same slots
//! from its shared record pipeline, tagged with both the collection **name**
//! and its **id** (`[name, id]`, PocketBase's `Record.HookTags()`), so a
//! handler bound with either tag observes the event. The scenarios below keep
//! that contract observable end to end: a hook may read the committed row
//! through `e.App`, react to a delete of the built-in `_superusers` collection,
//! observe every model write (and skip collection/system models), broadcast
//! after a create, dry the realtime cache before a delete, compare the stored
//! and original values on an update, and write a follow-up record from the
//! after-success slot.
//!
//! A collection save fires the same model slots with a `ModelValue::Collection`
//! payload, so the handlers here filter on `ModelValue::Record` exactly like the
//! Go sources filter `e.Model.(*core.Record)`.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrobase_schema::{Collection, Field};
use ferrobase_testkit::{Reply, TestApp};
use http::{HeaderMap, Method};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::post_json;

pub mod mod_001;
pub mod mod_002;
#[path = "mod-003.rs"]
pub mod mod_003;
#[path = "mod-004.rs"]
pub mod mod_004;
#[path = "mod-005.rs"]
pub mod mod_005;
#[path = "mod-006.rs"]
pub mod mod_006;

#[path = "spec_model_001.rs"]
pub mod spec_model_001;
#[path = "spec_model_002.rs"]
pub mod spec_model_002;
#[path = "spec_model_003.rs"]
pub mod spec_model_003;
#[path = "spec_model_004.rs"]
pub mod spec_model_004;
#[path = "spec_model_005.rs"]
pub mod spec_model_005;
#[path = "spec_model_006.rs"]
pub mod spec_model_006;
#[path = "spec_model_007.rs"]
pub mod spec_model_007;
#[path = "spec_model_008.rs"]
pub mod spec_model_008;
#[path = "spec_model_009.rs"]
pub mod spec_model_009;
#[path = "spec_model_010.rs"]
pub mod spec_model_010;
#[path = "spec_model_011.rs"]
pub mod spec_model_011;
#[path = "spec_model_012.rs"]
pub mod spec_model_012;
#[path = "spec_model_013.rs"]
pub mod spec_model_013;
#[path = "spec_model_014.rs"]
pub mod spec_model_014;

/// Sends a JSON `PATCH` through the real router.
async fn patch_json(app: &TestApp, path: &str, body: Value) -> Reply {
    app.oneshot(Method::PATCH, path, Some(body), HeaderMap::new())
        .await
}

/// Sends a body-less `DELETE` through the real router.
async fn delete(app: &TestApp, path: &str) -> Reply {
    app.oneshot(Method::DELETE, path, None, HeaderMap::new())
        .await
}

/// Returns the deterministic id a base collection will get.
///
/// `Collection::new_base` derives the id from the type and name, so a test can
/// know the id before the collection exists and bind a hook by it inside
/// `boot_with` (the dual-tag half of the contract).
fn base_collection_id(name: &str) -> String {
    Collection::new_base(name).id
}

/// Posts one record and returns its id, asserting the create succeeded.
async fn seed(app: &TestApp, collection: &str, body: Value) -> String {
    let reply = post_json(app, &format!("/api/collections/{collection}/records"), body).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "seed {collection}: {}",
        reply.text()
    );
    reply.json()["id"]
        .as_str()
        .expect("seeded record id")
        .to_owned()
}

/// A shared observation log used by the model-hook scenarios.
pub(crate) type Log = Arc<Mutex<Vec<String>>>;

/// Pushes one line onto a shared observation log.
pub(crate) fn push(log: &Log, line: impl Into<String>) {
    log.lock().expect("observation log").push(line.into());
}

/// Clones the current contents of a shared observation log.
pub(crate) fn snapshot(log: &Log) -> Vec<String> {
    log.lock().expect("observation log").clone()
}

/// Creates a public base collection with one text field and an index on it.
///
/// A `unique` index is the schema declaration behind PocketBase's
/// `validation_not_unique`, so the error scenarios can provoke a conflict with
/// ordinary field values instead of hand-writing SQL.
async fn create_indexed_base(
    app: &TestApp,
    name: &str,
    field: &str,
    unique: bool,
) -> Arc<Collection> {
    let mut collection = Collection::new_base(name);
    collection.add_field(Field::text(field));
    collection.add_index(
        &format!("idx_{name}_{field}"),
        unique,
        &format!("`{field}`"),
        "",
    );
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    app.app()
        .save_collection(&mut collection, None)
        .await
        .expect("save the pb-corpus indexed collection");
    app.app()
        .collection(name)
        .expect("the saved indexed collection is cached")
}

/// First column of the first row of `sql`, or `None` when the query matches
/// nothing.
async fn stored_text(app: &TestApp, sql: &str) -> Option<String> {
    let sql = sql.to_owned();
    app.app()
        .db()
        .with_conn(move |conn| Ok(conn.query_row(&sql, [], |row| row.get::<_, String>(0)).ok()))
        .await
        .expect("read a stored value")
}

/// Number of rows the `SELECT COUNT(*)` statement `sql` matches.
async fn stored_count(app: &TestApp, sql: &str) -> i64 {
    let sql = sql.to_owned();
    app.app()
        .db()
        .with_conn(move |conn| conn.query_row(&sql, [], |row| row.get::<_, i64>(0)))
        .await
        .expect("count stored rows")
}

/// Enables OTP authentication on the built-in `users` collection.
async fn enable_users_otp(app: &TestApp) {
    let mut collection = (*app
        .app()
        .collection("users")
        .expect("the bootstrap ships the built-in `users` collection"))
    .clone();
    let old = collection.clone();
    collection
        .options
        .as_auth_mut()
        .expect("users is an auth collection")
        .otp
        .enabled = true;
    app.app()
        .save_collection(&mut collection, Some(&old))
        .await
        .expect("enable OTP on the users collection");
}

/// One open `GET /api/realtime` SSE response.
///
/// The model-hook scenarios need a real broker client to observe the broadcast
/// side effect, and `ferrobase-realtime`'s `Client` is not a dependency of this
/// package. The scenario therefore opens the production realtime endpoint on a
/// loopback [`ferrobase_testkit::TestServer`] (which registers a client), then
/// subscribes that client through `App::realtime_broker()` and reads the wire
/// frames. This is the same shape the `realtime` group uses; the reader is
/// duplicated here because helpers do not cross group boundaries.
pub(crate) struct RealtimeStream {
    stream: TcpStream,
    raw: Vec<u8>,
    decoded: Vec<u8>,
    chunked: bool,
    eof: bool,
}

impl RealtimeStream {
    /// Opens `GET /api/realtime` and reads the response head.
    pub(crate) async fn open(addr: SocketAddr) -> Self {
        let mut stream = TcpStream::connect(addr)
            .await
            .expect("connect the pb-corpus test server");
        let request = format!(
            "GET /api/realtime HTTP/1.0\r\nHost: {addr}\r\nAccept: text/event-stream\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("send the realtime connect request");

        let mut raw = Vec::new();
        let head_end = loop {
            let mut chunk = [0_u8; 4096];
            let read = stream
                .read(&mut chunk)
                .await
                .expect("read the realtime response head");
            assert!(
                read > 0,
                "the server closed the connection before the response head"
            );
            let scanned_from = raw.len().saturating_sub(3);
            raw.extend_from_slice(&chunk[..read]);
            if let Some(index) = find_subslice(&raw[scanned_from..], b"\r\n\r\n") {
                break scanned_from + index + 4;
            }
        };

        let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
        let body = raw.split_off(head_end);
        let lower = head.to_ascii_lowercase();
        let chunked = lower
            .lines()
            .any(|line| line.starts_with("transfer-encoding:") && line.contains("chunked"));

        let mut connection = Self {
            stream,
            raw: Vec::new(),
            decoded: Vec::new(),
            chunked,
            eof: false,
        };
        if chunked {
            connection.raw = body;
            connection.decode_available();
        } else {
            connection.decoded = body;
        }
        connection
    }

    /// Reads frames until the one whose SSE `event:` is `name`.
    pub(crate) async fn next_event(&mut self, name: &str) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            while let Some(frame) = self.take_frame() {
                let matches = frame.lines().any(|line| {
                    line.strip_prefix("event:")
                        .is_some_and(|event| event == name)
                });
                if matches {
                    return frame;
                }
            }
            if self.eof {
                panic!("the realtime stream closed before event {name:?}");
            }
            let remaining = deadline
                .checked_duration_since(tokio::time::Instant::now())
                .unwrap_or_default();
            if remaining.is_zero() {
                panic!("no {name:?} realtime event within the timeout");
            }
            let mut chunk = [0_u8; 4096];
            match tokio::time::timeout(remaining, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) => self.eof = true,
                Ok(Ok(read)) => {
                    if self.chunked {
                        self.raw.extend_from_slice(&chunk[..read]);
                        self.decode_available();
                    } else {
                        self.decoded.extend_from_slice(&chunk[..read]);
                    }
                }
                Ok(Err(error)) => panic!("read a realtime frame: {error}"),
                Err(_) => panic!("no {name:?} realtime event within the timeout"),
            }
        }
    }

    /// Removes one `\n\n`-terminated frame from the decoded buffer.
    fn take_frame(&mut self) -> Option<String> {
        let end = find_subslice(&self.decoded, b"\n\n")? + 2;
        let frame: Vec<u8> = self.decoded.drain(..end).collect();
        Some(String::from_utf8_lossy(&frame).into_owned())
    }

    /// Decodes every complete chunk in `raw` into `decoded`.
    fn decode_available(&mut self) {
        loop {
            let Some(line_end) = find_subslice(&self.raw, b"\r\n") else {
                return;
            };
            let size_text = String::from_utf8_lossy(&self.raw[..line_end]).into_owned();
            let Ok(size) = usize::from_str_radix(size_text.trim(), 16) else {
                return;
            };
            let body_start = line_end + 2;
            if self.raw.len() < body_start + size + 2 {
                return;
            }
            self.decoded
                .extend_from_slice(&self.raw[body_start..body_start + size]);
            self.raw.drain(..body_start + size + 2);
            if size == 0 {
                self.eof = true;
                return;
            }
        }
    }
}

/// Position of `needle` in `haystack`.
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
