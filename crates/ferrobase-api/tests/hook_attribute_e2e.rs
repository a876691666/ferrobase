//! `#[hook]` end to end: declaration, install through a `Selector`, handler runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ferrobase_api::hook_registry::{Selector, Slot};
use ferrobase_core::error::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

/// Business state lives in the struct's own fields.
#[derive(Default)]
pub struct CountingHook {
    hits: Arc<AtomicU64>,
}

#[ferrobase_hook_derive::hook(module = "test", RecordCreateSuccess, tags = ["posts"], default)]
impl Hook<RecordEvent> for CountingHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        self.hits.fetch_add(1, Ordering::Relaxed);
        ctx.next().await
    }
}

#[test]
fn declaration_carries_module_slot_and_tags() {
    let decl = &COUNTING_HOOK_RECORD_CREATE_SUCCESS_DECL;
    assert_eq!(decl.module, "test");
    assert_eq!(decl.slot, Slot::RecordCreateSuccess);
    assert_eq!(decl.tags, &["posts"]);
    assert_eq!(decl.priority, 0);
    assert_eq!(decl.id, "CountingHook");
}

#[test]
fn selector_matches_the_declaration() {
    let decl = &COUNTING_HOOK_RECORD_CREATE_SUCCESS_DECL;
    assert!(Selector::module("test").matches(decl));
    assert!(Selector::module_under("test").matches(decl));
    assert!(!Selector::module("other").matches(decl));
    assert!(Selector::tag("posts").matches(decl));
    assert!(!Selector::tag("docs").matches(decl));
    assert!(Selector::slot(Slot::RecordCreateSuccess).matches(decl));
}

#[test]
fn install_binds_the_handler() {
    use ferrobase_core::AppHooks;
    let mut hooks = AppHooks::default();
    assert!(hooks.on_record_create_success.is_empty());

    // `default` opts into the selector path; without it the declaration has no
    // installer and the instance has to come from the caller.
    let install = COUNTING_HOOK_RECORD_CREATE_SUCCESS_DECL
        .install
        .expect("a `default` handler is installable by selector");
    install(&mut hooks);

    assert!(
        !hooks.on_record_create_success.is_empty(),
        "the generated install must bind onto the declared slot"
    );
}
