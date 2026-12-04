//! `#[controller]` without `prefix = "..."` is rejected at parse time: the
//! prefix is the path every method hangs off, so it cannot be inferred.

// The attribute rejects this item before type checking, so rustc never
// sees the imports below used; allow them so `.stderr` stays about the rule.
#![allow(unused_imports)]

use ferrobase_api::error::ApiError;
use ferrobase_api::server::{Response, RouteContext};

struct Rejected;

#[ferrobase_hook_derive::controller(module = "api")]
impl Rejected {
    #[get("/list")]
    async fn list(_ctx: RouteContext) -> Result<Response, ApiError> {
        Ok(Response::empty())
    }
}

fn main() {}