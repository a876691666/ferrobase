//! `auth` / `body_limit` / `rate_limit` are accepted by PocketBase terms but
//! not wired in Ferrobase yet; the macro must say so instead of ignoring them.

// The attribute rejects this item before type checking, so rustc never
// sees the imports below used; allow them so `.stderr` stays about the rule.
#![allow(unused_imports)]

use ferrobase_api::error::ApiError;
use ferrobase_api::server::{Response, RouteContext};

#[ferrobase_hook_derive::route(module = "api", GET, "/restricted", auth = "required")]
async fn restricted(_ctx: RouteContext) -> Result<Response, ApiError> {
    Ok(Response::empty())
}

fn main() {}
