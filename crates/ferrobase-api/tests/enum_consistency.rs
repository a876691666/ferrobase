//! The three hook enumerations must agree on what a hook *is*.
//!
//! `Slot` (the declarative surface), `EventKind` (the legacy declaration
//! surface) and `HookKind` (`AppHooks::is_bound`, the plugin-facing list) all
//! describe the same set of extension points, and each is a hand-written
//! exhaustive list. That makes them easy to drift apart one variant at a time,
//! and a drift is silent: nothing fails, a slot simply becomes unreachable
//! from one of the three surfaces.
//!
//! `eventkind_bridge.rs` pins `Slot` to `EventKind`. This file pins the third
//! list, which had never been compared by a test.
//!
//! Two differences remain, and both are deliberate:
//!
//! * `HookKind::Serve` has no `Slot`: `OnServe` is bound through
//!   `ServerBuilder::on_serve`, not through `AppHooks`.
//! * `HookKind::RealtimeMessageSend` is PocketBase's `OnRealtimeMessageSend`;
//!   the Rust slot dropped the `Send` suffix.
//!
//! Everything else lines up, including `FilesystemCreate`, which used to be
//! missing from `HookKind` entirely — `AppHooks::is_bound` could not be asked
//! about the slot at all.

use std::collections::BTreeSet;

use ferrobase_api::decl::EventKind;
use ferrobase_api::hook_registry::Slot;
use ferrobase_core::AppHooks;
use ferrobase_plugin_api::HookKind;

fn slot_names() -> BTreeSet<String> {
    Slot::ALL
        .iter()
        .map(|slot| slot.field().to_owned())
        .collect()
}

/// `HookKind` has no name accessor that yields the variant identifier, so the
/// comparison goes through `Debug`.
fn hook_kind_names() -> BTreeSet<String> {
    HookKind::ALL
        .iter()
        .map(|kind| format!("{kind:?}"))
        .collect()
}

/// Map a `Slot::field()` name (`on_record_auth_with_oauth2_request`) back to
/// the PascalCase variant name the enums use (`RecordAuthWithOauth2Request`).
fn field_to_variant(field: &str) -> String {
    field
        .trim_start_matches("on_")
        .split('_')
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

#[test]
fn slot_and_event_kind_both_have_eighty_eight_entries() {
    assert_eq!(Slot::ALL.len(), 88, "Slot must cover every hook");
    assert_eq!(
        EventKind::ALL.len(),
        88,
        "EventKind mirrors Slot one-to-one"
    );
}

/// `HookKind` carries every `AppHooks` slot plus `Serve`, which has none.
#[test]
fn hook_kind_has_eighty_nine_entries() {
    assert_eq!(
        HookKind::ALL.len(),
        89,
        "88 slots plus the host-only `Serve`"
    );
}

/// The two accepted spelling/shape differences.
///
/// Written as an allow-list so that adding a variant to one list and not the
/// others fails loudly, while the accepted differences stay visible instead of
/// being buried in a comment.
const REVIEWED_DIFFERENCES: &[(&str, &str)] = &[
    // PocketBase's Go name is `OnRealtimeMessageSend`; the Rust slot dropped
    // the `Send` suffix. Both refer to `on_realtime_message`.
    ("RealtimeMessage", "RealtimeMessageSend"),
    // `OnServe` is not an `AppHooks` slot: it is bound through
    // `ServerBuilder::on_serve`, so `is_bound(HookKind::Serve)` is always false.
    ("<no slot>", "Serve"),
];

#[test]
fn the_only_differences_are_the_two_reviewed_ones() {
    let slots: BTreeSet<String> = slot_names()
        .iter()
        .map(|field| field_to_variant(field))
        .collect();
    let kinds = hook_kind_names();

    let mut slot_only: Vec<String> = slots.difference(&kinds).cloned().collect();
    let mut kind_only: Vec<String> = kinds.difference(&slots).cloned().collect();

    for (slot_side, kind_side) in REVIEWED_DIFFERENCES {
        if *slot_side != "<no slot>" {
            assert!(
                slot_only.iter().any(|name| name == slot_side),
                "Slot::{slot_side} should be unmatched; the allow-list is stale"
            );
            slot_only.retain(|name| name != slot_side);
        }
        assert!(
            kind_only.iter().any(|name| name == kind_side),
            "HookKind::{kind_side} should be unmatched; the allow-list is stale"
        );
        kind_only.retain(|name| name != kind_side);
    }

    assert!(
        slot_only.is_empty() && kind_only.is_empty(),
        "the enumerations drifted apart beyond the reviewed differences: \
         only in Slot = {slot_only:?}, only in HookKind = {kind_only:?}"
    );
}

/// `FilesystemCreate` is a real `AppHooks` slot and a real `HookKind`.
///
/// It was missing from `HookKind` until now, which made
/// `is_bound(HookKind::FilesystemCreate)` unwritable. This test exists because
/// the gap was invisible: `is_bound` ends in a `_ => false` wildcard for
/// `#[non_exhaustive]`, so even a `HookKind` variant without a matching arm
/// would have compiled and lied.
#[test]
fn filesystem_create_is_queryable_through_hook_kind() {
    assert!(
        Slot::ALL
            .iter()
            .any(|slot| slot.field() == "on_filesystem_create"),
        "the slot must exist"
    );
    assert!(
        hook_kind_names().contains("FilesystemCreate"),
        "HookKind must carry the variant, or `is_bound` cannot express it"
    );

    let hooks = AppHooks::default();
    assert!(
        !hooks.is_bound(HookKind::FilesystemCreate),
        "a fresh registry has no filesystem handler"
    );
    assert_eq!(HookKind::FilesystemCreate.name(), "on_filesystem_create");
    assert_eq!(HookKind::FilesystemCreate.pb_name(), "OnFilesystemCreate");
}

/// `Serve` is the one kind with no slot, and `is_bound` says so explicitly.
#[test]
fn serve_is_never_bound() {
    assert!(!AppHooks::default().is_bound(HookKind::Serve));
}
