//! PocketBase time macros.
//!
//! Expected values follow Go's `tools/search/identifier_macros.go` exactly:
//! every macro is evaluated against the current **UTC** instant and datetimes
//! are formatted like `types.DateTime.String()`
//! (`YYYY-MM-DD HH:MM:SS.sssZ`, milliseconds truncated). End-of-period macros
//! use Go's nanosecond `999999999` boundary, which the formatter renders as
//! `.999Z`.

use ferrobase_filter::{FilterError, TimeMacro};
use ferrobase_schema::filter::FilterCompiler;
use ferrobase_schema::{Collection, Field};
use serde_json::{Value, json};

fn collections() -> Vec<Collection> {
    let mut notes = Collection::new_base("time_notes");
    notes.add_field(Field::text("title"));
    notes.add_field(Field::date("when"));
    notes.prepare_for_save();
    vec![notes]
}

fn compiler<'a>(
    collections: &'a [Collection],
    base: &'a Collection,
    now: &str,
) -> FilterCompiler<'a> {
    FilterCompiler::new(collections, base).with_now(now)
}

/// Compiles `<macro> = 'x'` and returns the bound macro value.
fn macro_value(now: &str, macro_name: &str) -> Value {
    let collections = collections();
    let base = &collections[0];
    let compiled = compiler(&collections, base, now)
        .compile(&format!("{macro_name} = 'x'"))
        .unwrap_or_else(|error| panic!("compile {macro_name}: {error}"));
    compiled
        .params
        .first()
        .cloned()
        .unwrap_or_else(|| panic!("{macro_name} bound no parameter"))
}

#[test]
fn every_time_macro_matches_go_utc_values() {
    // 2026-01-02 03:04:05.678Z was a Friday.
    let now = "2026-01-02 03:04:05.678Z";

    let datetimes = [
        ("@now", "2026-01-02 03:04:05.678Z"),
        ("@yesterday", "2026-01-01 03:04:05.678Z"),
        ("@tomorrow", "2026-01-03 03:04:05.678Z"),
        ("@todayStart", "2026-01-02 00:00:00.000Z"),
        ("@todayEnd", "2026-01-02 23:59:59.999Z"),
        ("@monthStart", "2026-01-01 00:00:00.000Z"),
        ("@monthEnd", "2026-01-31 23:59:59.999Z"),
        ("@yearStart", "2026-01-01 00:00:00.000Z"),
        ("@yearEnd", "2026-12-31 23:59:59.999Z"),
    ];
    for (name, expected) in datetimes {
        assert_eq!(macro_value(now, name), json!(expected), "{name}");
    }

    let integers = [
        ("@second", 5_i64),
        ("@minute", 4),
        ("@hour", 3),
        ("@day", 2),
        ("@month", 1),
        // Go's `time.Weekday`: Sunday=0 .. Saturday=6.
        ("@weekday", 5),
        ("@year", 2026),
    ];
    for (name, expected) in integers {
        assert_eq!(macro_value(now, name), json!(expected), "{name}");
    }
}

#[test]
fn time_macros_use_utc_across_boundaries() {
    // Day arithmetic rolls over months and years.
    assert_eq!(
        macro_value("2026-01-31 23:30:00.999Z", "@yesterday"),
        json!("2026-01-30 23:30:00.999Z")
    );
    assert_eq!(
        macro_value("2026-01-31 23:30:00.999Z", "@tomorrow"),
        json!("2026-02-01 23:30:00.999Z")
    );
    assert_eq!(
        macro_value("2025-12-31 00:00:00.000Z", "@tomorrow"),
        json!("2026-01-01 00:00:00.000Z")
    );

    // Month ends honour leap years and 30/31-day months.
    assert_eq!(
        macro_value("2024-02-10 12:00:00.000Z", "@monthEnd"),
        json!("2024-02-29 23:59:59.999Z")
    );
    assert_eq!(
        macro_value("2025-02-10 12:00:00.000Z", "@monthEnd"),
        json!("2025-02-28 23:59:59.999Z")
    );
    assert_eq!(
        macro_value("2026-04-10 12:00:00.000Z", "@monthEnd"),
        json!("2026-04-30 23:59:59.999Z")
    );

    // The weekday counter starts on Sunday.
    assert_eq!(
        macro_value("2026-01-04 00:00:00.000Z", "@weekday"),
        json!(0)
    );
    assert_eq!(
        macro_value("2026-01-05 00:00:00.000Z", "@weekday"),
        json!(1)
    );
    assert_eq!(
        macro_value("2026-01-10 00:00:00.000Z", "@weekday"),
        json!(6)
    );

    // Milliseconds are truncated exactly like Go's `2006-01-02 15:04:05.000`.
    assert_eq!(
        macro_value("2026-06-07 08:09:10.999Z", "@now"),
        json!("2026-06-07 08:09:10.999Z")
    );
    assert_eq!(
        macro_value("2026-06-07 08:09:10.001Z", "@todayStart"),
        json!("2026-06-07 00:00:00.000Z")
    );
}

#[test]
fn time_macros_are_resolved_inside_larger_expressions() {
    let collections = collections();
    let base = &collections[0];
    let compiled = compiler(&collections, base, "2026-01-02 03:04:05.000Z")
        .compile(
            "when >= @todayStart && when <= @todayEnd \
             && @now > @yesterday && @now < @tomorrow \
             && @monthEnd > @monthStart && @yearEnd > @yearStart \
             && @weekday >= 0 && @weekday <= 6",
        )
        .expect("compile time macros in expressions");
    for expected in [
        json!("2026-01-02 00:00:00.000Z"),
        json!("2026-01-02 23:59:59.999Z"),
        json!("2026-01-02 03:04:05.000Z"),
        json!("2026-01-01 03:04:05.000Z"),
        json!("2026-01-03 03:04:05.000Z"),
        json!("2026-01-31 23:59:59.999Z"),
        json!("2026-01-01 00:00:00.000Z"),
        json!("2026-12-31 23:59:59.999Z"),
        json!("2026-01-01 00:00:00.000Z"),
        json!(5),
        json!(0),
        json!(6),
    ] {
        assert!(
            compiled.params.contains(&expected),
            "missing {expected} in {:?}",
            compiled.params
        );
    }
}

#[test]
fn time_macros_reject_modifiers_like_go() {
    let collections = collections();
    let base = &collections[0];
    for expression in [
        "@now:upper = 'X'",
        "@now:lower = 'X'",
        "@now:isset = true",
        "@now:each = 'X'",
        "@yesterday:lower = 'X'",
        "@todayStart:excerpt(1) = 'X'",
    ] {
        let error = compiler(&collections, base, "2026-01-02 03:04:05.000Z")
            .compile(expression)
            .expect_err(expression);
        assert!(
            matches!(error, FilterError::InvalidOperand { .. }),
            "{expression}: {error:?}"
        );
    }
}

#[test]
fn macros_that_pocketbase_does_not_define_are_rejected() {
    let collections = collections();
    let base = &collections[0];
    // `@today` and `@week` are not PocketBase macros (only `@todayStart`/
    // `@todayEnd` and `@weekday` exist); Go rejects them as unknown fields.
    for expression in ["@today = 'x'", "@week = 1", "@today = @now"] {
        let error = compiler(&collections, base, "2026-01-02 03:04:05.000Z")
            .compile(expression)
            .expect_err(expression);
        assert!(
            matches!(error, FilterError::InvalidOperand { .. }),
            "{expression}: {error:?}"
        );
    }
}

#[test]
fn every_parser_time_macro_is_resolved() {
    // Guard against a newly added `TimeMacro` variant silently falling back to
    // an "unresolved macro" error in the schema resolver.
    let all = [
        TimeMacro::Now,
        TimeMacro::Yesterday,
        TimeMacro::Tomorrow,
        TimeMacro::Second,
        TimeMacro::Minute,
        TimeMacro::Hour,
        TimeMacro::Day,
        TimeMacro::Month,
        TimeMacro::Weekday,
        TimeMacro::Year,
        TimeMacro::TodayStart,
        TimeMacro::TodayEnd,
        TimeMacro::MonthStart,
        TimeMacro::MonthEnd,
        TimeMacro::YearStart,
        TimeMacro::YearEnd,
    ];
    let collections = collections();
    let base = &collections[0];
    for macro_ in all {
        let expression = format!("{} = 1", macro_.as_str());
        compiler(&collections, base, "2026-01-02 03:04:05.000Z")
            .compile(&expression)
            .unwrap_or_else(|error| panic!("{expression}: {error}"));
    }
}
