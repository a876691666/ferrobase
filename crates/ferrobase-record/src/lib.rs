//! # Ferrobase record
//!
//! The authoritative record model and dynamic proxy foundation for W23.
//!
//! PocketBase records are self-describing: a collection's field definitions
//! decide how a JSON object is stored, validated and serialized. This crate
//! owns that in-memory record state in Rust:
//!
//! - [`Record`] holds the collection (shared through `Arc`), the primary key,
//!   schema-backed values, custom (unknown) values, expand data, the original
//!   snapshot and staged files.
//! - [`RecordData`] wraps the JSON field maps.
//! - [`RecordError`] reports unknown fields, typed-setter mismatches and bad
//!   values.
//! - [`TableName`], [`RecordProxy`] and [`ProxyRecord`] provide the dynamic
//!   proxy seam for typed projections.
//! - [`Actor`] and [`RequestContext`] carry the request metadata that the
//!   future save pipeline needs for `@request.*`.
//!
//! ## W23 semantics: Rust-native, not Go reflection
//!
//! W23 was originally listed as an intentional non-goal because the frozen
//! extension ABI did not expose a dynamic record pipeline. The approved
//! foundation implemented here is deliberately **not** a port of Go's
//! reflection-based `core.RecordProxy`:
//!
//! - Field names are resolved against [`ferrobase_schema::Collection`] at
//!   runtime, but accessors remain explicit Rust methods (`get_str`,
//!   `set_relation`, ...). There is no reflection and no generated field
//!   table.
//! - Typed projections implement [`RecordProxy`] explicitly. [`ProxyRecord`]
//!   is the generic dynamic implementation; a proc macro can be added later
//!   without changing the record model.
//! - [`Record`] only owns state. It does **not** validate, persist, resolve
//!   relations, evaluate rules, hash passwords, store files, expand
//!   back-relations or publish realtime events. Those steps join the save
//!   pipeline later; that is why this crate has no `ferrobase-core`,
//!   `ferrobase-files`, `ferrobase-realtime` or `axum` dependency.
//!
//! `ferrobase-dbx` and `ferrobase-filter` are part of the approved dependency
//! set for that later pipeline. This crate only wires their error types into
//! [`RecordError`]; it does not execute queries or compile filters yet.
//!
//! ## Field semantics
//!
//! Known schema fields follow the collection's field kind:
//!
//! - `text`, `email`, `url`, `editor`, `password` → string
//! - `number` → JSON number (whole values stay integers)
//! - `bool` → JSON bool
//! - `date`, `autodate` → canonical `YYYY-MM-DD HH:MM:SS.sssZ` string
//! - `select`, `file`, `relation` → string for `maxSelect <= 1`, unique JSON
//!   array for `maxSelect > 1`
//! - `json` → any JSON value
//! - `geoPoint` → `{"lon": ..., "lat": ...}`
//!
//! [`Record::set`] coerces like Go's `Record.Set` and stores unknown fields in
//! the custom map. [`Record::try_set`] and the typed setters reject unknown
//! fields and wrong field kinds. Full validation (required, min/max, select
//! membership, relation existence, file limits) is the save pipeline's job and
//! is intentionally not faked here.
//!
//! ## Serialization
//!
//! [`Record::json`] (and the [`serde::Serialize`] implementation) emit `id`,
//! the schema-backed values and `expand` when present. Custom data is omitted,
//! matching PocketBase's default `WithCustomData(false)`; inspect it through
//! [`Record::custom`].
//!
//! ## Example
//!
//! ```
//! use std::sync::Arc;
//!
//! use ferrobase_record::{ProxyRecord, Record, RecordProxy, TableName};
//! use ferrobase_schema::{Collection, Field};
//!
//! let mut collection = Collection::new_base("posts");
//! collection.add_field(Field::text("title"));
//! collection.add_field(Field::relation("author", "pbc_users", 1));
//! let collection = Arc::new(collection);
//!
//! let mut record = Record::with_id(collection, "post1");
//! record.set("title", "Hello");
//! record.set_relation("author", ["user1"]).unwrap();
//!
//! assert_eq!(record.get_str("title"), "Hello");
//! assert_eq!(record.get_relation_ids("author"), vec!["user1"]);
//!
//! let mut proxy = ProxyRecord::new(record);
//! assert_eq!(proxy.table_name(), "posts");
//! proxy.set("title", serde_json::json!("Bye"));
//! assert_eq!(proxy.get_str("title"), "Bye");
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod context;
mod data;
mod error;
mod proxy;
mod record;
mod value;

#[cfg(test)]
mod tests;

pub use context::{Actor, REQUEST_CONTEXT_DEFAULT, RequestContext};
pub use data::RecordData;
pub use error::{ProxyError, RecordError};
pub use ferrobase_schema::FieldType;
pub use proxy::{ProxyRecord, RecordProxy, TableName};
pub use record::{Record, StagedFile};

/// Derive a typed [`RecordProxy`] projection.
pub use ferrobase_record_derive::RecordProxy;

/// Re-exported for derive-generated code and typed projections.
pub use serde_json;
