//! `#[hook]` without a slot idents is rejected: the slot names the
//! `AppHooks` field, so it cannot be inferred.

// The attribute rejects this item before type checking, so rustc never
// sees the imports below used; allow them so `.stderr` stays about the rule.
#![allow(unused_imports)]

use ferrobase_core::error::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

struct Rejected;

#[ferrobase_hook_derive::hook(module = "audit", default)]
impl Hook<RecordEvent> for Rejected {
    async fn call(&self, _ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        Ok(())
    }
}

fn main() {}
