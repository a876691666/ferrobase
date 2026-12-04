//! A `#[controller]` method must not take `self`: a controller is a named
//! route group, not an instance, so a receiver is rejected rather than
//! silently ignored.

// The attribute rejects this item before type checking, so rustc never
// sees the imports below used; allow them so `.stderr` stays about the rule.
#![allow(unused_imports)]

use ferrobase_api::error::ApiError;
use ferrobase_api::server::{Response, RouteContext};

struct Rejected;

#[ferrobase_hook_derive::controller(module = "api", prefix = "/api")]
impl Rejected {
    #[get("/list")]
    async fn list(&self, _ctx: RouteContext) -> Result<Response, ApiError> {
        Ok(Response::empty())
    }
}

fn main() {}