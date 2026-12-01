use std::collections::BTreeMap;

use serde_json::Value;

/// Named values used by expressions.
///
/// The map is ordered so generated SQL is deterministic. Values are always
/// bound; they are never interpolated into SQL text.
pub type Params = BTreeMap<String, Value>;

/// Build a [`Params`] map from key/value pairs.
pub fn params<I, K>(pairs: I) -> Params
where
    I: IntoIterator<Item = (K, Value)>,
    K: Into<String>,
{
    pairs
        .into_iter()
        .map(|(key, value)| (key.into(), value))
        .collect()
}
