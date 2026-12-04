//! `EventKind` 与 `Slot` 是同一套词汇的两个名字，必须严格一一对应。
//!
//! 仓库里存在三份 88 项穷举（`AppHooks::is_bound` 走 `HookKind`、`Slot::field()`、
//! `hook_slot_coverage.rs`）。这个文件把 `EventKind` 和 `Slot` 钉在一起：长度相等、
//! 顺序相同、双向转换往返恒等。任何一边加了变体而另一边没跟上，这里就会红。

use ferrobase_api::decl::EventKind;
use ferrobase_api::hook_registry::Slot;

#[test]
fn both_enums_have_the_same_length() {
    assert_eq!(EventKind::ALL.len(), 88, "EventKind must cover every slot");
    assert_eq!(Slot::ALL.len(), 88, "Slot is the other half of the pair");
    assert_eq!(EventKind::ALL.len(), Slot::ALL.len());
}

#[test]
fn declaration_order_is_the_same() {
    // Order matters because both enums are generated from the same PocketBase
    // list; a reordering means one of them was edited by hand.
    for (index, (event, slot)) in EventKind::ALL.iter().zip(Slot::ALL).enumerate() {
        assert_eq!(
            Slot::from(*event),
            *slot,
            "position {index} disagrees: {event:?} maps elsewhere"
        );
    }
}

#[test]
fn slot_to_event_and_back_is_the_identity() {
    for slot in Slot::ALL {
        let event = EventKind::from(*slot);
        assert_eq!(
            Slot::from(event),
            *slot,
            "{slot:?} did not survive the round trip"
        );
    }
}

#[test]
fn event_to_slot_and_back_is_the_identity() {
    for event in EventKind::ALL {
        let slot = Slot::from(*event);
        assert_eq!(
            EventKind::from(slot),
            *event,
            "{event:?} did not survive the round trip"
        );
    }
}

#[test]
fn hook_name_delegates_to_the_slot_field() {
    // One mapping, not two: `EventKind::hook_name` must never disagree with the
    // slot's own field name.
    for event in EventKind::ALL {
        assert_eq!(
            event.hook_name(),
            Slot::from(*event).field(),
            "{event:?} produced two different field names"
        );
    }
}

#[test]
fn hook_name_is_the_on_prefixed_form() {
    for event in EventKind::ALL {
        let name = event.hook_name();
        assert!(
            name.starts_with("on_"),
            "{event:?} produced {name}, which is not an AppHooks field"
        );
    }
}

#[test]
fn the_original_six_variants_keep_their_names() {
    // `decl.rs` had these before the expansion and callers use them by name.
    let originals = [
        (EventKind::RecordCreate, "on_record_create"),
        (EventKind::RecordUpdate, "on_record_update"),
        (EventKind::RecordDelete, "on_record_delete"),
        (EventKind::RecordsListQuery, "on_records_list_query"),
        (EventKind::RecordViewQuery, "on_record_view_query"),
        (EventKind::MailerSend, "on_mailer_send"),
    ];
    for (event, expected) in originals {
        assert_eq!(event.hook_name(), expected);
    }
}
