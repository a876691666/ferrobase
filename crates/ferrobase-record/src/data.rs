//! A serializable wrapper around a record's field map.

use std::ops::{Deref, DerefMut};

use serde_json::{Map, Value};

/// A JSON object holding record field values.
///
/// [`crate::Record`] uses this wrapper for three maps: the schema-backed field
/// data, the custom (unknown) field data and the original snapshot. It is a
/// thin, transparent wrapper over [`serde_json::Map`] so it serializes as a
/// plain JSON object and dereferences to the map for normal inspection.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct RecordData(Map<String, Value>);

impl RecordData {
    /// Creates an empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps an existing [`serde_json::Map`].
    pub fn from_map(map: Map<String, Value>) -> Self {
        Self(map)
    }

    /// Returns the inner map.
    pub fn as_map(&self) -> &Map<String, Value> {
        &self.0
    }

    /// Returns the inner map mutably.
    pub fn as_map_mut(&mut self) -> &mut Map<String, Value> {
        &mut self.0
    }

    /// Consumes the wrapper and returns the inner map.
    pub fn into_map(self) -> Map<String, Value> {
        self.0
    }
}

impl Deref for RecordData {
    type Target = Map<String, Value>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for RecordData {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<Map<String, Value>> for RecordData {
    fn from(map: Map<String, Value>) -> Self {
        Self(map)
    }
}

impl From<RecordData> for Map<String, Value> {
    fn from(data: RecordData) -> Self {
        data.0
    }
}

impl FromIterator<(String, Value)> for RecordData {
    fn from_iter<T: IntoIterator<Item = (String, Value)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}
