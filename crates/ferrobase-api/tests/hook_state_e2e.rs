//! A handler that owns business state must be installable.
//!
//! `#[hook]` cannot construct such a handler from `Default` — a sink or a
//! counter has no meaningful default — so the macro also generates
//! `<type>_with_instance` for the caller-built case. This test is the guard
//! that the state story stays usable: without it, the whole "business state
//! lives in the struct's fields" claim is documentation only.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ferrobase_api::hook_registry::Slot;
use ferrobase_core::AppHooks;
use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

/// Deliberately **not** `Default`: state has to come from the caller.
pub struct CountingHook {
    hits: Arc<AtomicU64>,
}

#[ferrobase_hook_derive::hook(module = "test", RecordCreateSuccess, tags = ["posts"])]
impl Hook<RecordEvent> for CountingHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        self.hits.fetch_add(1, Ordering::Relaxed);
        ctx.next().await
    }
}

#[test]
fn declared_metadata_is_still_available() {
    assert_eq!(
        COUNTING_HOOK_RECORD_CREATE_SUCCESS_DECL.slot,
        Slot::RecordCreateSuccess
    );
    assert_eq!(COUNTING_HOOK_RECORD_CREATE_SUCCESS_DECL.module, "test");
    assert_eq!(COUNTING_HOOK_RECORD_CREATE_SUCCESS_DECL.tags, &["posts"]);
}

#[test]
fn stateful_handler_installs_with_a_caller_built_instance() {
    let hits = Arc::new(AtomicU64::new(0));
    let mut hooks = AppHooks::default();
    assert!(hooks.on_record_create_success.is_empty());

    // 这是缺口的修复点：实例由调用方构造，不需要 `Default`。
    counting_hook_with_instance_record_create_success(
        &mut hooks,
        CountingHook {
            hits: Arc::clone(&hits),
        },
    );

    assert!(
        !hooks.on_record_create_success.is_empty(),
        "a stateful handler must bind through its instance"
    );
}
