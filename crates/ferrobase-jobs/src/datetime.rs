//! PocketBase timestamp helpers.
//!
//! PocketBase stores and serializes dates as UTC strings using the layout
//! `2006-01-02 15:04:05.000Z`, i.e. `YYYY-MM-DD HH:MM:SS.sssZ`
//! (`tools/types.DefaultDateLayout`). Values read from an existing `pb_data`
//! database must round-trip through that layout, so both formatting and a
//! tolerant parser live here.

use chrono::{DateTime, NaiveDateTime, Utc};

/// PocketBase's default date layout in `strftime` syntax.
pub const POCKETBASE_DATETIME_LAYOUT: &str = "%Y-%m-%d %H:%M:%S%.3fZ";

/// PocketBase's layout without the fractional seconds (`YYYY-MM-DD HH:MM:SSZ`).
pub const POCKETBASE_DATETIME_LAYOUT_SECONDS: &str = "%Y-%m-%d %H:%M:%SZ";

/// Formats a UTC instant exactly like PocketBase
/// (`2026-01-02 03:04:05.000Z`).
///
/// ```
/// use chrono::{TimeZone, Utc};
/// use ferrobase_jobs::datetime::format_datetime;
///
/// let dt = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
/// assert_eq!(format_datetime(&dt), "2026-01-02 03:04:05.000Z");
/// ```
pub fn format_datetime(value: &DateTime<Utc>) -> String {
    value.format(POCKETBASE_DATETIME_LAYOUT).to_string()
}

/// Parses a PocketBase date string.
///
/// Accepted inputs, in order:
///
/// 1. `YYYY-MM-DD HH:MM:SS.sssZ` (the canonical layout),
/// 2. `YYYY-MM-DD HH:MM:SSZ`,
/// 3. RFC 3339 (`2026-01-02T03:04:05Z`, `+02:00` offsets included),
/// 4. a bare `YYYY-MM-DD HH:MM:SS[.sss]` string, interpreted as UTC.
///
/// Returns `None` for anything else (including empty strings).
pub fn parse_datetime(value: &str) -> Option<DateTime<Utc>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, POCKETBASE_DATETIME_LAYOUT) {
        return Some(naive.and_utc());
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, POCKETBASE_DATETIME_LAYOUT_SECONDS) {
        return Some(naive.and_utc());
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(parsed.with_timezone(&Utc));
    }

    for layout in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, layout) {
            return Some(naive.and_utc());
        }
        if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, layout) {
            return Some(date.and_hms_opt(0, 0, 0)?.and_utc());
        }
    }

    None
}

/// Returns the current UTC instant with millisecond precision.
///
/// PocketBase truncates timestamps to milliseconds; normalizing here keeps
/// `created`/`modified` values stable when re-serialized.
pub fn now_millis() -> DateTime<Utc> {
    let now = Utc::now();
    DateTime::from_timestamp_millis(now.timestamp_millis()).unwrap_or(now)
}

/// Converts an instant to PocketBase's millisecond precision without changing
/// its timezone.
pub fn truncate_to_millis(value: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(value.timestamp_millis()).unwrap_or(value)
}

/// Serde adapter that (de)serializes a UTC instant with PocketBase's default
/// date layout.
///
/// `GET /api/backups` returns `"modified": "2026-01-02 03:04:05.000Z"`, not an
/// RFC 3339 string, so wire types use `#[serde(with = "...")]` to stay
/// byte-compatible.
pub mod serde_pb_datetime {
    use chrono::{DateTime, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    use super::{format_datetime, parse_datetime};

    /// Serializes the instant as `YYYY-MM-DD HH:MM:SS.sssZ`.
    pub fn serialize<S>(value: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format_datetime(value))
    }

    /// Parses any layout accepted by [`parse_datetime`].
    pub fn deserialize<'de, D>(deserializer: D) -> Result<DateTime<Utc>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        parse_datetime(&raw).ok_or_else(|| {
            serde::de::Error::custom(format!("invalid PocketBase date string {raw:?}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn formats_canonical_layout() {
        let dt =
            Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap() + chrono::Duration::milliseconds(7);
        assert_eq!(format_datetime(&dt), "2026-01-02 03:04:05.007Z");
    }

    #[test]
    fn parses_pocketbase_and_rfc3339_forms() {
        let expected = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();

        assert_eq!(parse_datetime("2026-01-02 03:04:05.000Z"), Some(expected));
        assert_eq!(parse_datetime("2026-01-02 03:04:05Z"), Some(expected));
        assert_eq!(parse_datetime("2026-01-02 03:04:05"), Some(expected));
        assert_eq!(parse_datetime("2026-01-02T03:04:05Z"), Some(expected));
        assert_eq!(
            parse_datetime("2026-01-02T05:04:05+02:00"),
            Some(expected),
            "offsets must be normalized to UTC"
        );
        assert_eq!(parse_datetime("  "), None);
        assert_eq!(parse_datetime("not a date"), None);
    }

    #[test]
    fn round_trips_with_millis() {
        let dt = Utc.with_ymd_and_hms(2026, 12, 31, 23, 59, 59).unwrap();
        let raw = format_datetime(&dt);
        assert_eq!(parse_datetime(&raw), Some(dt));
    }
}
