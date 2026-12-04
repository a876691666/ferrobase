//! `auth` is a PocketBase route option, but on `#[controller]` it is not a
//! known key at all, so the macro reports an unknown argument. On `#[route]`
//! the same key is a known option rejected as "not wired yet" — the two
//! wordings are deliberately different, and this fixture pins the controller
//! one.

// The attribute rejects this item before type checking, so rustc never
// sees the imports below used; allow them so `.stderr` stays about the rule.
#![allow(unused_imports)]

use ferrobase_api::error::ApiError;
use ferrobase_api::server::{Response, RouteContext};

struct Rejected;

#[ferrobase_hook_derive::controller(module = "api", prefix = "/api", auth = "required")]
impl Rejected {
    #[get("/list")]
    async fn list(_ctx: RouteContext) -> Result<Response, ApiError> {
        Ok(Response::empty())
    }
}

fn main() {}