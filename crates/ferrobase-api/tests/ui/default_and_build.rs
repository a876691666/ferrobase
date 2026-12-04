//! `default` and `build = ...` construct the handler in two different ways and
//! cannot be combined.

// The attribute rejects this item before type checking, so rustc never
// sees the imports below used; allow them so `.stderr` stays about the rule.
#![allow(unused_imports)]

use ferrobase_core::error::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

#[derive(Default)]
struct Rejected;

// Present so the fixture is otherwise well-formed: without the rule the
// declaration would compile, which is exactly what this test must catch.
impl Rejected {
    fn from_app(_app: &mut ferrobase_core::App) -> Self {
        Self
    }
}

#[ferrobase_hook_derive::hook(
    module = "audit",
    RecordCreateSuccess,
    default,
    build = Self::from_app
)]
impl Hook<RecordEvent> for Rejected {
    async fn call(&self, _ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        Ok(())
    }
}

fn main() {}
