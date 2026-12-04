//! An argument the `#[route]` parser does not know must not be silently
//! ignored. This is different from `auth` / `body_limit` / `rate_limit`,
//! which are known PocketBase options rejected as "not wired yet": an
//! unknown key is a typo, so it gets the plain unknown-argument wording.

// The attribute rejects this item before type checking, so rustc never
// sees the imports below used; allow them so `.stderr` stays about the rule.
#![allow(unused_imports)]

use ferrobase_api::error::ApiError;
use ferrobase_api::server::{Response, RouteContext};

#[ferrobase_hook_derive::route(module = "api", GET, "/list", skip_activity_log = true)]
async fn list(_ctx: RouteContext) -> Result<Response, ApiError> {
    Ok(Response::empty())
}

fn main() {}