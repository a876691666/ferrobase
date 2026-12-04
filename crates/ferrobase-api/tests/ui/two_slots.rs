//! The slot is a single idents; a second one is a typo, not a second binding.

// The attribute rejects this item before type checking, so rustc never
// sees the imports below used; allow them so `.stderr` stays about the rule.
#![allow(unused_imports)]

use ferrobase_core::error::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

#[derive(Default)]
struct Rejected;

#[ferrobase_hook_derive::hook(module = "audit", RecordCreateSuccess, RecordUpdateSuccess, default)]
impl Hook<RecordEvent> for Rejected {
    async fn call(&self, _ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        Ok(())
    }
}

fn main() {}
