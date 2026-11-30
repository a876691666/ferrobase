//! Cron schedule parsing, matching and next-run computation.
//!
//! This is a faithful port of PocketBase's `tools/cron/schedule.go`.
//!
//! # Expression grammar
//!
//! Exactly **five** space separated segments: `minute hour day-of-month month
//! day-of-week`. PocketBase does *not* support a seconds field nor a year
//! field, and it requires exactly one space between segments (an empty segment
//! is a parse error). Supported per-segment tokens:
//!
//! - wildcard: `*`
//! - single value: `5`
//! - range: `1-30`
//! - step: `*/n` or `1-30/n`
//! - list: `1,2,3,10-20/n`
//!
//! Accepted value ranges: minute `0-59`, hour `0-23`, day of month `1-31`,
//! month `1-12`, day of week `0-6` (Sunday starts at `0`).
//!
//! Supported macros: `@yearly`, `@annually`, `@monthly`, `@weekly`, `@daily`,
//! `@midnight`, `@hourly`. They are expanded before parsing, and
//! [`Schedule::expression`] returns the expanded form exactly like PocketBase's
//! `Job.Expression()`.
//!
//! # Matching semantics (compatibility critical)
//!
//! Every segment is matched with **AND**, including day-of-month and
//! day-of-week. This differs from Vixie cron (which ORs the two day fields):
//! `0 0 1 * 1` runs only when the 1st of a month *is* a Monday.
//!
//! # Timezones
//!
//! A schedule is evaluated in a [`chrono_tz::Tz`] wall clock, like
//! PocketBase's `Cron.SetTimezone()`. Next-run computations resolve DST
//! transitions the same way instant-based schedulers have to:
//!
//! - wall times that do not exist (spring forward) are skipped,
//! - wall times that happen twice (fall back) select the **earliest** matching
//!   instant.

use std::collections::BTreeSet;

use chrono::{DateTime, Datelike, LocalResult, NaiveDate, TimeZone, Timelike, Utc};
use chrono_tz::Tz;

use crate::error::{JobsError, Result};

/// Maximum number of days scanned by [`Schedule::next_after`].
///
/// Nine years cover the longest possible gap between two matches of a valid
/// 5-field expression (a leap day schedule can wait up to eight years in the
/// 1900-2100 range).
pub const MAX_NEXT_RUN_SEARCH_DAYS: u32 = 366 * 9;

/// Cron macros supported by PocketBase, in the order the Go source lists them.
pub const MACROS: &[(&str, &str)] = &[
    ("@yearly", "0 0 1 1 *"),
    ("@annually", "0 0 1 1 *"),
    ("@monthly", "0 0 1 * *"),
    ("@weekly", "0 0 * * 0"),
    ("@daily", "0 0 * * *"),
    ("@midnight", "0 0 * * *"),
    ("@hourly", "0 * * * *"),
];

/// Resolves a cron macro (`@daily`, ...) to its plain expression.
///
/// Returns `None` when the value is not a known macro.
pub fn expand_macro(value: &str) -> Option<&'static str> {
    MACROS
        .iter()
        .find_map(|(name, expr)| (*name == value).then_some(*expr))
}

/// A single parsed time moment, mirroring PocketBase's `cron.Moment`.
///
/// Fields are wall-clock values in the schedule timezone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment {
    /// Minute of the hour (`0-59`).
    pub minute: u32,
    /// Hour of the day (`0-23`).
    pub hour: u32,
    /// Day of the month (`1-31`).
    pub day: u32,
    /// Month of the year (`1-12`).
    pub month: u32,
    /// Day of the week (`0-6`, Sunday = `0`, matching Go's `time.Weekday`).
    pub day_of_week: u32,
}

impl Moment {
    /// Creates a moment from raw wall-clock values.
    pub const fn new(minute: u32, hour: u32, day: u32, month: u32, day_of_week: u32) -> Self {
        Self {
            minute,
            hour,
            day,
            month,
            day_of_week,
        }
    }

    /// Creates a moment from a UTC instant (UTC wall clock).
    pub fn from_utc(value: DateTime<Utc>) -> Self {
        Self {
            minute: value.minute(),
            hour: value.hour(),
            day: value.day(),
            month: value.month(),
            day_of_week: value.weekday().num_days_from_sunday(),
        }
    }

    /// Creates a moment from an instant rendered in the provided timezone.
    pub fn from_datetime(value: DateTime<Tz>) -> Self {
        Self {
            minute: value.minute(),
            hour: value.hour(),
            day: value.day(),
            month: value.month(),
            day_of_week: value.weekday().num_days_from_sunday(),
        }
    }

    /// Creates a moment from a wall-clock date/time.
    pub fn from_naive(value: chrono::NaiveDateTime) -> Self {
        Self {
            minute: value.minute(),
            hour: value.hour(),
            day: value.day(),
            month: value.month(),
            day_of_week: value.weekday().num_days_from_sunday(),
        }
    }
}

/// A parsed cron schedule.
///
/// Build with [`Schedule::parse`], then ask [`Schedule::is_due`] /
/// [`Schedule::next_after`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    minutes: BTreeSet<u32>,
    hours: BTreeSet<u32>,
    days: BTreeSet<u32>,
    months: BTreeSet<u32>,
    days_of_week: BTreeSet<u32>,
    expression: String,
}

impl Schedule {
    /// Parses a cron expression (or macro).
    ///
    /// ```
    /// use ferrobase_jobs::cron::Schedule;
    ///
    /// let schedule = Schedule::parse("0 */3 * * *").unwrap();
    /// assert_eq!(schedule.expression(), "0 */3 * * *");
    ///
    /// // Macros expand, just like PocketBase's Job.Expression().
    /// assert_eq!(Schedule::parse("@daily").unwrap().expression(), "0 0 * * *");
    ///
    /// // No seconds field.
    /// assert!(Schedule::parse("* * * * * *").is_err());
    /// ```
    pub fn parse(expression: &str) -> Result<Self> {
        let expanded = expand_macro(expression).unwrap_or(expression);

        let segments: Vec<&str> = expanded.split(' ').collect();
        if segments.len() != 5 {
            return Err(JobsError::Cron(
                "invalid cron expression - must be a valid macro or to have exactly 5 space separated segments"
                    .into(),
            ));
        }

        let minutes = parse_segment(segments[0], 0, 59)?;
        let hours = parse_segment(segments[1], 0, 23)?;
        let days = parse_segment(segments[2], 1, 31)?;
        let months = parse_segment(segments[3], 1, 12)?;
        let days_of_week = parse_segment(segments[4], 0, 6)?;

        Ok(Self {
            minutes,
            hours,
            days,
            months,
            days_of_week,
            expression: expanded.to_string(),
        })
    }

    /// The normalized expression (macros already expanded), matching
    /// PocketBase's `Job.Expression()`.
    pub fn expression(&self) -> &str {
        &self.expression
    }

    /// Allowed minutes, ascending.
    pub fn minutes(&self) -> &BTreeSet<u32> {
        &self.minutes
    }

    /// Allowed hours, ascending.
    pub fn hours(&self) -> &BTreeSet<u32> {
        &self.hours
    }

    /// Allowed days of the month, ascending.
    pub fn days(&self) -> &BTreeSet<u32> {
        &self.days
    }

    /// Allowed months, ascending.
    pub fn months(&self) -> &BTreeSet<u32> {
        &self.months
    }

    /// Allowed days of the week (`0` = Sunday), ascending.
    pub fn days_of_week(&self) -> &BTreeSet<u32> {
        &self.days_of_week
    }

    /// Returns `true` when every segment matches the provided moment.
    ///
    /// This is PocketBase's `Schedule.IsDue`: all five segments must match
    /// (day-of-month **and** day-of-week, not either).
    pub fn is_due(&self, moment: &Moment) -> bool {
        self.minutes.contains(&moment.minute)
            && self.hours.contains(&moment.hour)
            && self.days.contains(&moment.day)
            && self.months.contains(&moment.month)
            && self.days_of_week.contains(&moment.day_of_week)
    }

    /// Returns `true` when the schedule is due at the provided instant in the
    /// provided wall clock.
    pub fn is_due_at(&self, at: DateTime<Utc>, timezone: Tz) -> bool {
        self.is_due(&Moment::from_datetime(at.with_timezone(&timezone)))
    }

    /// Returns whether the calendar date matches the day/month/week segments.
    fn matches_date(&self, date: NaiveDate) -> bool {
        self.months.contains(&date.month())
            && self.days.contains(&date.day())
            && self
                .days_of_week
                .contains(&date.weekday().num_days_from_sunday())
    }

    /// Computes the first schedule instant strictly after `after`.
    ///
    /// The result is the minute-aligned UTC instant at which the schedule
    /// fires, evaluated in `timezone` (PocketBase ticks its cron job once per
    /// minute, so only minute-aligned wall times are produced).
    ///
    /// Returns `None` when the expression can never match (for example
    /// `0 0 31 2 *`, February 31st) or when the next match lies more than
    /// [`MAX_NEXT_RUN_SEARCH_DAYS`] days away.
    ///
    /// ```
    /// use chrono::{TimeZone, Utc};
    /// use chrono_tz::UTC;
    /// use ferrobase_jobs::cron::Schedule;
    ///
    /// let schedule = Schedule::parse("0 0 * * *").unwrap();
    /// let now = Utc.with_ymd_and_hms(2026, 1, 1, 12, 34, 0).unwrap();
    /// let next = schedule.next_after(now, UTC).unwrap();
    /// assert_eq!(next, Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap());
    ///
    /// // Never matches.
    /// assert_eq!(Schedule::parse("0 0 31 2 *").unwrap().next_after(now, UTC), None);
    /// ```
    pub fn next_after(&self, after: DateTime<Utc>, timezone: Tz) -> Option<DateTime<Utc>> {
        let local_start = after.with_timezone(&timezone);
        let mut date = local_start.date_naive();

        for _ in 0..MAX_NEXT_RUN_SEARCH_DAYS {
            if self.matches_date(date)
                && let Some(candidate) = self.earliest_time_on(date, after, timezone)
            {
                return Some(candidate);
            }

            date = date.succ_opt()?;
        }

        None
    }

    /// Computes the next `count` schedule instants after `after`.
    ///
    /// Useful for `/api/crons` style previews. Stops early when the expression
    /// can no longer match.
    pub fn upcoming(&self, after: DateTime<Utc>, timezone: Tz, count: usize) -> Vec<DateTime<Utc>> {
        let mut result = Vec::with_capacity(count.min(64));
        let mut cursor = after;
        while result.len() < count {
            let Some(next) = self.next_after(cursor, timezone) else {
                break;
            };
            result.push(next);
            cursor = next;
        }
        result
    }

    /// Finds the earliest instant on `date` that is strictly after `after`.
    fn earliest_time_on(
        &self,
        date: NaiveDate,
        after: DateTime<Utc>,
        timezone: Tz,
    ) -> Option<DateTime<Utc>> {
        for hour in &self.hours {
            for minute in &self.minutes {
                let Some(naive) = date.and_hms_opt(*hour, *minute, 0) else {
                    continue;
                };

                match timezone.from_local_datetime(&naive) {
                    LocalResult::Single(value) => {
                        let value = value.with_timezone(&Utc);
                        if value > after {
                            return Some(value);
                        }
                    }
                    LocalResult::Ambiguous(first, second) => {
                        // Fall-back DST: the same wall time happens twice.
                        // PocketBase-style tickers only need one; prefer the
                        // earliest instant that is still in the future.
                        let mut candidates =
                            [first.with_timezone(&Utc), second.with_timezone(&Utc)];
                        candidates.sort_unstable();
                        for candidate in candidates {
                            if candidate > after {
                                return Some(candidate);
                            }
                        }
                    }
                    // Spring-forward DST gap: this wall time does not exist.
                    LocalResult::None => continue,
                }
            }
        }

        None
    }
}

impl std::fmt::Display for Schedule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.expression)
    }
}

impl std::str::FromStr for Schedule {
    type Err = JobsError;

    fn from_str(value: &str) -> Result<Self> {
        Self::parse(value)
    }
}

/// Parses one cron segment exactly like PocketBase's `parseCronSegment`.
///
/// Error messages match Go's `strconv.Atoi`/`fmt.Errorf` text so that the
/// `PATCH /api/settings` validation envelope can be byte-identical.
fn parse_segment(segment: &str, min: u32, max: u32) -> Result<BTreeSet<u32>> {
    let mut slots = BTreeSet::new();
    let (min_i, max_i) = (i64::from(min), i64::from(max));

    for part in segment.split(',') {
        let step_parts: Vec<&str> = part.split('/').collect();

        // Go parses with `strconv.Atoi`, which accepts negative values; the
        // range checks below reject them (the integer parser does not).
        let step = match step_parts.len() {
            1 => 1,
            2 => {
                let parsed = parse_go_int(step_parts[1])?;
                if parsed < 1 || parsed > max_i {
                    return Err(JobsError::Cron(format!(
                        "invalid segment step boundary - the step must be between 1 and the {max}"
                    )));
                }
                parsed
            }
            _ => {
                return Err(JobsError::Cron(
                    "invalid segment step format - must be in the format */n or 1-30/n".into(),
                ));
            }
        };

        let (range_min, range_max) = if step_parts[0] == "*" {
            (min_i, max_i)
        } else {
            let range_parts: Vec<&str> = step_parts[0].split('-').collect();
            match range_parts.len() {
                1 => {
                    if step != 1 {
                        return Err(JobsError::Cron(
                            "invalid segment step - step > 1 could be used only with the wildcard or range format"
                                .into(),
                        ));
                    }
                    let parsed = parse_go_int(range_parts[0])?;
                    if parsed < min_i || parsed > max_i {
                        return Err(JobsError::Cron(
                            "invalid segment value - must be between the min and max of the segment"
                                .into(),
                        ));
                    }
                    (parsed, parsed)
                }
                2 => {
                    let parsed_min = parse_go_int(range_parts[0])?;
                    if parsed_min < min_i || parsed_min > max_i {
                        return Err(JobsError::Cron(format!(
                            "invalid segment range minimum - must be between {min} and {max}"
                        )));
                    }
                    let parsed_max = parse_go_int(range_parts[1])?;
                    if parsed_max < parsed_min || parsed_max > max_i {
                        return Err(JobsError::Cron(format!(
                            "invalid segment range maximum - must be between {parsed_min} and {max}"
                        )));
                    }
                    (parsed_min, parsed_max)
                }
                _ => {
                    return Err(JobsError::Cron(
                        "invalid segment range format - the range must have 1 or 2 parts".into(),
                    ));
                }
            }
        };

        let mut value = range_min;
        while value <= range_max {
            slots.insert(value as u32);
            value += step;
        }
    }

    Ok(slots)
}

/// Parses an integer with Go's `strconv.Atoi` semantics and error text.
fn parse_go_int(raw: &str) -> Result<i64> {
    raw.parse::<i64>()
        .map_err(|_| JobsError::Cron(format!("strconv.Atoi: parsing {raw:?}: invalid syntax")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    #[test]
    fn parses_supported_segment_forms() {
        let schedule = Schedule::parse("1,2,5,7,40-50/2 * * * *").unwrap();
        assert_eq!(
            schedule.minutes().iter().copied().collect::<Vec<_>>(),
            vec![1, 2, 5, 7, 40, 42, 44, 46, 48, 50]
        );

        let schedule = Schedule::parse("*/2 */3 */5 */4 */2").unwrap();
        assert_eq!(
            schedule.hours(),
            &BTreeSet::from([0, 3, 6, 9, 12, 15, 18, 21])
        );
        assert_eq!(schedule.days(), &BTreeSet::from([1, 6, 11, 16, 21, 26, 31]));
        assert_eq!(schedule.months(), &BTreeSet::from([1, 5, 9]));
        assert_eq!(schedule.days_of_week(), &BTreeSet::from([0, 2, 4, 6]));
    }

    #[test]
    fn expands_macros_like_pocketbase() {
        let cases = [
            ("@yearly", "0 0 1 1 *"),
            ("@annually", "0 0 1 1 *"),
            ("@monthly", "0 0 1 * *"),
            ("@weekly", "0 0 * * 0"),
            ("@daily", "0 0 * * *"),
            ("@midnight", "0 0 * * *"),
            ("@hourly", "0 * * * *"),
        ];

        for (macro_name, expected) in cases {
            assert_eq!(
                Schedule::parse(macro_name).unwrap().expression(),
                expected,
                "macro {macro_name}"
            );
        }
    }

    #[test]
    fn rejects_invalid_expressions() {
        for invalid in [
            "invalid",
            "* * * *",
            "* * * * * *",
            "2/3 * * * *", // step > 1 requires wildcard or range
            "-1 * * * *",  // out of range
            "60 * * * *",  // minute out of range
            "* 24 * * *",  // hour out of range
            "* * 0 * *",   // day out of range
            "* * 32 * *",
            "* * * 0 *",
            "* * * 13 *",
            "* * * * -1",
            "* * * * 7",
            "1-2-3 * * * *",
            "*/0 * * * *",
            "1/2 * * * *",
            "** * * * *",
            "*  * * * *", // double space -> empty segment
            "*/ * * * *",
            "",
        ] {
            assert!(
                Schedule::parse(invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
    }

    fn cron_message(expression: &str) -> String {
        match Schedule::parse(expression) {
            Err(JobsError::Cron(message)) => message,
            other => panic!("expected a cron error for {expression:?}, got {other:?}"),
        }
    }

    #[test]
    fn parse_error_messages_match_go() {
        // PocketBase's `cron.NewSchedule` texts, used verbatim by the
        // `PATCH /api/settings` validation envelope (after `Sentenize`).
        assert_eq!(
            cron_message("invalid"),
            "invalid cron expression - must be a valid macro or to have exactly 5 space separated segments"
        );
        assert_eq!(
            cron_message("* * * * * *"),
            "invalid cron expression - must be a valid macro or to have exactly 5 space separated segments"
        );
        assert_eq!(
            cron_message("60 * * * *"),
            "invalid segment value - must be between the min and max of the segment"
        );
        assert_eq!(
            cron_message("0 0 1-40 * *"),
            "invalid segment range maximum - must be between 1 and 31"
        );
        assert_eq!(
            cron_message("0 0 0-30 * *"),
            "invalid segment range minimum - must be between 1 and 31"
        );
        assert_eq!(
            cron_message("*/0 * * * *"),
            "invalid segment step boundary - the step must be between 1 and the 59"
        );
        assert_eq!(
            cron_message("1/2 * * * *"),
            "invalid segment step - step > 1 could be used only with the wildcard or range format"
        );
        assert_eq!(
            cron_message("1-2-3 * * * *"),
            "invalid segment range format - the range must have 1 or 2 parts"
        );
        assert_eq!(
            cron_message("a * * * *"),
            "strconv.Atoi: parsing \"a\": invalid syntax"
        );
    }

    #[test]
    fn is_due_requires_all_segments_to_match() {
        let schedule = Schedule::parse("30 14 1 6 1").unwrap();
        // 2026-06-01 is a Monday.
        assert!(schedule.is_due(&Moment::new(30, 14, 1, 6, 1)));
        assert!(
            !schedule.is_due(&Moment::new(30, 14, 1, 6, 0)),
            "wrong weekday"
        );
        assert!(
            !schedule.is_due(&Moment::new(30, 14, 1, 5, 1)),
            "wrong month"
        );
        assert!(
            !schedule.is_due(&Moment::new(30, 13, 1, 6, 1)),
            "wrong hour"
        );

        // Go/PocketBase semantics: day-of-month AND day-of-week, not OR.
        let monday_only = Schedule::parse("0 0 1 * 1").unwrap();
        assert!(!monday_only.is_due(&Moment::new(0, 0, 1, 9, 2)));
        assert!(monday_only.is_due(&Moment::new(0, 0, 1, 9, 1)));
    }

    #[test]
    fn next_run_within_day_scans_forward() {
        let schedule = Schedule::parse("*/15 * * * *").unwrap();
        let after = utc(2026, 1, 1, 12, 34);
        assert_eq!(
            schedule.next_after(after, chrono_tz::UTC),
            Some(utc(2026, 1, 1, 12, 45))
        );

        let schedule = Schedule::parse("0 0 * * *").unwrap();
        assert_eq!(
            schedule.next_after(after, chrono_tz::UTC),
            Some(utc(2026, 1, 2, 0, 0))
        );
    }

    #[test]
    fn next_run_is_strictly_after_the_provided_instant() {
        let schedule = Schedule::parse("0 * * * *").unwrap();
        let on_the_hour = utc(2026, 1, 1, 12, 0);
        assert_eq!(
            schedule.next_after(on_the_hour, chrono_tz::UTC),
            Some(utc(2026, 1, 1, 13, 0))
        );
        assert_eq!(
            schedule.next_after(on_the_hour - chrono::Duration::seconds(1), chrono_tz::UTC),
            Some(utc(2026, 1, 1, 12, 0))
        );
    }

    #[test]
    fn next_run_respects_month_boundaries() {
        let schedule = Schedule::parse("0 0 1 * *").unwrap();
        assert_eq!(
            schedule.next_after(utc(2026, 1, 15, 0, 0), chrono_tz::UTC),
            Some(utc(2026, 2, 1, 0, 0))
        );
        // Day-of-week AND day-of-month: next Jan 1st that is a Thursday.
        let schedule = Schedule::parse("0 0 1 1 4").unwrap();
        assert_eq!(
            schedule.next_after(utc(2026, 1, 2, 0, 0), chrono_tz::UTC),
            Some(utc(2032, 1, 1, 0, 0))
        );
    }

    #[test]
    fn never_matching_expression_returns_none() {
        let schedule = Schedule::parse("0 0 31 2 *").unwrap();
        assert_eq!(
            schedule.next_after(utc(2026, 1, 1, 0, 0), chrono_tz::UTC),
            None
        );
    }

    #[test]
    fn next_run_handles_dst_gap() {
        // US DST 2026: clocks jump from 02:00 to 03:00 on March 8th.
        let tz: Tz = "America/New_York".parse().unwrap();
        let schedule = Schedule::parse("0 2 * * *").unwrap();

        let after = tz
            .with_ymd_and_hms(2026, 3, 8, 0, 0, 0)
            .single()
            .unwrap()
            .with_timezone(&Utc);
        let next = schedule.next_after(after, tz).unwrap();

        // 02:00 does not exist that day, so the next 02:00 is March 9th 02:00 EDT (06:00Z).
        assert_eq!(next, utc(2026, 3, 9, 6, 0));
    }

    #[test]
    fn next_run_handles_dst_overlap_by_picking_the_earliest_instant() {
        // US DST ends 2026-11-01: 01:00-01:59 happens twice (EDT then EST).
        let tz: Tz = "America/New_York".parse().unwrap();
        let schedule = Schedule::parse("30 1 * * *").unwrap();

        let midnight = tz
            .with_ymd_and_hms(2026, 11, 1, 0, 0, 0)
            .single()
            .unwrap()
            .with_timezone(&Utc);
        let next = schedule.next_after(midnight, tz).unwrap();

        // First occurrence is 01:30 EDT == 05:30Z.
        assert_eq!(next, utc(2026, 11, 1, 5, 30));
        // And the second occurrence is the next match after that.
        assert_eq!(schedule.next_after(next, tz), Some(utc(2026, 11, 1, 6, 30)));
    }

    #[test]
    fn next_run_uses_the_configured_timezone_wall_clock() {
        let tz: Tz = "Asia/Tokyo".parse().unwrap();
        let schedule = Schedule::parse("0 9 * * *").unwrap();

        // 09:00 JST == 00:00Z, so the Jan 1st run is at 2026-01-01T00:00Z.
        assert_eq!(
            schedule.next_after(utc(2025, 12, 31, 23, 59), tz),
            Some(utc(2026, 1, 1, 0, 0))
        );
        // The same instant is not "after" itself.
        assert_eq!(
            schedule.next_after(utc(2026, 1, 1, 0, 1), tz),
            Some(utc(2026, 1, 2, 0, 0))
        );
    }

    #[test]
    fn upcoming_returns_consecutive_matches() {
        let schedule = Schedule::parse("@hourly").unwrap();
        let upcoming = schedule.upcoming(utc(2026, 1, 1, 12, 30), chrono_tz::UTC, 3);
        assert_eq!(
            upcoming,
            vec![
                utc(2026, 1, 1, 13, 0),
                utc(2026, 1, 1, 14, 0),
                utc(2026, 1, 1, 15, 0),
            ]
        );
    }
}
