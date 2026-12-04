//! `body_limit` is a PocketBase route option that Ferrobase has not wired
//! yet; the macro must say so instead of silently ignoring it.

// The attribute rejects this item before type checking, so rustc never
// sees the imports below used; allow them so `.stderr` stays about the rule.
#![allow(unused_imports)]

use ferrobase_api::error::ApiError;
use ferrobase_api::server::{Response, RouteContext};

#[ferrobase_hook_derive::route(module = "api", POST, "/upload", body_limit = 1024)]
async fn upload(_ctx: RouteContext) -> Result<Response, ApiError> {
    Ok(Response::empty())
}

fn main() {}