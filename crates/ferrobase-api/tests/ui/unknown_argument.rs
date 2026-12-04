//! An argument the macro does not know must not be silently ignored.

// The attribute rejects this item before type checking, so rustc never
// sees the imports below used; allow them so `.stderr` stays about the rule.
#![allow(unused_imports)]

use ferrobase_core::error::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

struct Rejected;

#[ferrobase_hook_derive::hook(module = "audit", RecordCreateSuccess, unknown = "x")]
impl Hook<RecordEvent> for Rejected {
    async fn call(&self, _ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        Ok(())
    }
}

fn main() {}
