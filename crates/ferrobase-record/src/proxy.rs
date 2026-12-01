//! The dynamic proxy seam for typed record projections.

use std::ops::{Deref, DerefMut};

use serde_json::Value;

use crate::error::{ProxyError, RecordError};
use crate::record::Record;

/// A type that exposes a PocketBase table name.
///
/// The record model answers with its collection's table name. Typed
/// projections implement this trait so generic record helpers can identify
/// their target table without knowing the concrete struct.
pub trait TableName {
    /// Returns the physical table name of the underlying record/collection.
    fn table_name(&self) -> &str;
}

/// A typed projection acting on behalf of a [`Record`].
///
/// This is the Rust-native counterpart of PocketBase's `RecordProxy`
/// interface. It deliberately has no reflection: a projection implements this
/// trait explicitly (or derives it with
/// [`ferrobase_record_derive::RecordProxy`]), and the defaults delegate to the
/// authoritative record model.
///
/// Implementors usually store a [`Record`] and delegate
/// [`RecordProxy::proxy_record`] / [`RecordProxy::proxy_record_mut`]. The
/// dynamic [`ProxyRecord`] wrapper is the generic implementation used until
/// typed projections exist.
pub trait RecordProxy: TableName {
    /// Returns the proxied record.
    fn proxy_record(&self) -> &Record;

    /// Returns the proxied record mutably.
    fn proxy_record_mut(&mut self) -> &mut Record;

    /// Replaces the proxied record.
    ///
    /// Implementations should verify that the new record belongs to
    /// [`TableName::table_name`] and return [`ProxyError::TableMismatch`]
    /// otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`ProxyError::TableMismatch`] when the record's table does not
    /// match the proxy.
    fn set_proxy_record(&mut self, record: Record) -> Result<(), ProxyError>;

    /// Returns the proxied record's primary key.
    fn id(&self) -> &str {
        self.proxy_record().id()
    }

    /// Returns a field value with [`Record::get`] semantics.
    fn get(&self, field: &str) -> Value {
        self.proxy_record().get(field)
    }

    /// Returns a field value with [`Record::get_raw`] semantics.
    fn get_raw(&self, field: &str) -> Value {
        self.proxy_record().get_raw(field)
    }

    /// Returns a field value with [`Record::get_str`] semantics.
    fn get_str(&self, field: &str) -> String {
        self.proxy_record().get_str(field)
    }

    /// Returns a field value with [`Record::get_bool`] semantics.
    fn get_bool(&self, field: &str) -> bool {
        self.proxy_record().get_bool(field)
    }

    /// Returns a field value with [`Record::get_i64`] semantics.
    fn get_i64(&self, field: &str) -> i64 {
        self.proxy_record().get_i64(field)
    }

    /// Returns a field value with [`Record::get_f64`] semantics.
    fn get_f64(&self, field: &str) -> f64 {
        self.proxy_record().get_f64(field)
    }

    /// Returns a field value with [`Record::get_relation_ids`] semantics.
    fn get_relation_ids(&self, field: &str) -> Vec<String> {
        self.proxy_record().get_relation_ids(field)
    }

    /// Returns a field value with [`Record::get_datetime`] semantics.
    fn get_datetime(&self, field: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        self.proxy_record().get_datetime(field)
    }

    /// Returns a field value with [`Record::get_files`] semantics.
    fn get_files(&self, field: &str) -> Vec<String> {
        self.proxy_record().get_files(field)
    }

    /// Returns one expand value with [`Record::expanded_one`] semantics.
    fn expanded_one(&self, field: &str) -> Option<&Value> {
        self.proxy_record().expanded_one(field)
    }

    /// Returns all expand values with [`Record::expanded_many`] semantics.
    fn expanded_many(&self, field: &str) -> Vec<&Value> {
        self.proxy_record().expanded_many(field)
    }

    /// Mutates the proxied record through [`Record::set`].
    ///
    /// The parameter is a concrete [`Value`] so this trait stays object safe
    /// (`Box<dyn RecordProxy>`). Use [`RecordProxy::proxy_record_mut`] when the
    /// generic `impl Into<Value>` setter is more convenient.
    fn set(&mut self, field: &str, value: Value) {
        self.proxy_record_mut().set(field, value);
    }

    /// Mutates the proxied record through [`Record::try_set`].
    ///
    /// # Errors
    ///
    /// Propagates [`RecordError::UnknownField`].
    fn try_set(&mut self, field: &str, value: Value) -> Result<(), RecordError> {
        self.proxy_record_mut().try_set(field, value)
    }

    /// Mutates the proxied record through [`Record::set_relation`].
    ///
    /// # Errors
    ///
    /// Propagates [`RecordError::UnknownField`] and
    /// [`RecordError::TypeMismatch`].
    fn set_relation(&mut self, field: &str, ids: &[&str]) -> Result<(), RecordError> {
        let ids: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
        self.proxy_record_mut().set_relation(field, ids)
    }
}

/// The generic, dynamic proxy around a [`Record`].
///
/// It implements [`RecordProxy`] for every record without generating a typed
/// struct. Use [`ProxyRecord::for_table`] when the projection must reject
/// records from a different collection. Typed projections can wrap this
/// pattern later (or hold their own `Record`) without changing the trait.
#[derive(Debug, Clone)]
pub struct ProxyRecord {
    record: Record,
    table_name: String,
}

impl ProxyRecord {
    /// Wraps `record`; the proxy table is the record's current table.
    pub fn new(record: Record) -> Self {
        let table_name = record.collection().table_name().to_owned();
        Self { record, table_name }
    }

    /// Wraps `record` and verifies that it belongs to `table_name`.
    ///
    /// # Errors
    ///
    /// Returns [`ProxyError::TableMismatch`] when the record belongs to a
    /// different table.
    pub fn for_table(record: Record, table_name: impl Into<String>) -> Result<Self, ProxyError> {
        let table_name = table_name.into();
        let actual = record.collection().table_name();
        if actual != table_name {
            return Err(ProxyError::TableMismatch {
                expected: table_name,
                actual: actual.to_owned(),
            });
        }
        Ok(Self { record, table_name })
    }

    /// Returns the proxied record.
    pub fn record(&self) -> &Record {
        &self.record
    }

    /// Returns the proxied record mutably.
    pub fn record_mut(&mut self) -> &mut Record {
        &mut self.record
    }

    /// Consumes the proxy and returns the record.
    pub fn into_record(self) -> Record {
        self.record
    }
}

impl TableName for ProxyRecord {
    fn table_name(&self) -> &str {
        &self.table_name
    }
}

impl RecordProxy for ProxyRecord {
    fn proxy_record(&self) -> &Record {
        &self.record
    }

    fn proxy_record_mut(&mut self) -> &mut Record {
        &mut self.record
    }

    fn set_proxy_record(&mut self, record: Record) -> Result<(), ProxyError> {
        let actual = record.collection().table_name();
        if actual != self.table_name {
            return Err(ProxyError::TableMismatch {
                expected: self.table_name.clone(),
                actual: actual.to_owned(),
            });
        }
        self.record = record;
        Ok(())
    }
}

impl Deref for ProxyRecord {
    type Target = Record;

    fn deref(&self) -> &Self::Target {
        &self.record
    }
}

impl DerefMut for ProxyRecord {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.record
    }
}
