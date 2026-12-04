//! Holding a `std::sync::MutexGuard` across `ctx.next().await` must not
//! compile.
//!
//! `parts/02-writing-styles.md` recommends a block scope around the lock for
//! exactly this reason: `Hook::call`'s future is declared `Send`
//! (`ferrobase-core/src/hook_ctx.rs`), and `MutexGuard` is not `Send`. The
//! positive form (the guard dropped before the await) is doctested; this
//! negative one is what fails if the `+ Send` bound is ever removed, so the
//! doc's advice cannot quietly stop being true.

#![allow(dead_code, unused_variables)]

use std::sync::Mutex;

use ferrobase_core::error::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

/// The `Mutex` stands in for any shared state a hook might guard.
struct HoldsTheLock {
    counter: Mutex<u32>,
}

impl Hook<RecordEvent> for HoldsTheLock {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // Alive at the `.await` below...
        let guard = self.counter.lock().unwrap();
        ctx.next().await?;
        // ...and still used after it, so it is held across the await point.
        let _value = *guard;
        Ok(())
    }
}

fn main() {}