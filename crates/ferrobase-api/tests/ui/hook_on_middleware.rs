//! `#[hook]` is the declarative form of `impl Hook<Event>`, not of
//! `impl Middleware<Event>`.
//!
//! `parts/03-middleware-config-slots.md` says `Middleware<E>` exists as a
//! sibling trait but no declared slot uses it. The macro only checks that the
//! item is an `impl` block, so the rule is enforced by the generated binder
//! naming `Hook::call`: a `Middleware` impl has no `Hook` impl to call, and the
//! declaration therefore fails to compile instead of silently registering a
//! handler whose `call` returns the wrong type.

// The generated binder is what rejects this item, so the imports used only by
// the (unreached) marker code are allowed to stay unused.
#![allow(unused_imports, dead_code)]

use ferrobase_core::error::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook, Middleware};

#[derive(Default)]
struct Rejected;

// A well-formed `Middleware` impl: without the rule this block is valid Rust,
// which is exactly what makes "the macro accepts it" a silent failure.
#[ferrobase_hook_derive::hook(module = "audit", RecordCreateSuccess, default)]
impl Middleware<RecordEvent> for Rejected {
    type Output = Result<(), Error>;

    async fn call(&self, _ctx: &mut Ctx<'_, RecordEvent>) -> Self::Output {
        Ok(())
    }
}

fn main() {}