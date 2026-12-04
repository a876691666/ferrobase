//! `#[body]` / `#[param(..)]` / `#[query(..)]` on controller method parameters.
//!
//! Without these, every controller method has to accept the whole
//! `RouteContext` and unpack it by hand — the most common thing a route body
//! does, and the thing the design promised the outer macro would strip.
//!
//! The macro turns such a method into a wrapper that pulls each value from the
//! context, so the method body only ever sees already-parsed arguments.

use ferrobase_api::server::{Response, RouteContext};
use ferrobase_api::{ApiError, route_decl::RouteEntry};

struct Charges;

#[ferrobase_hook_derive::controller(module = "billing", prefix = "/api/billing")]
impl Charges {
    /// Parsed body, path parameter and query parameter side by side.
    #[post("/{record}/lines")]
    async fn create(
        #[param("record")] record: String,
        #[query("page")] page: Option<u32>,
        #[body] payload: String,
    ) -> Result<Response, ApiError> {
        let _ = (record, page, payload);
        Ok(Response::empty())
    }

    /// No attributes: the method keeps the `RouteContext` shape untouched.
    #[get("/plain")]
    async fn plain(_ctx: RouteContext) -> Result<Response, ApiError> {
        Ok(Response::empty())
    }
}

#[test]
fn a_sourced_method_still_declares_its_route() {
    let entries: Vec<RouteEntry> = Charges::routes();
    assert_eq!(entries.len(), 2);

    let created = entries
        .iter()
        .find(|entry| entry.method == "POST")
        .expect("the sourced method keeps its route");
    assert_eq!(created.path, "/api/billing/{record}/lines");
    assert_eq!(created.handler, "Charges::create");
}

#[test]
fn an_unsourced_method_is_untouched() {
    let entries = Charges::routes();
    let plain = entries
        .iter()
        .find(|entry| entry.method == "GET")
        .expect("the plain method keeps its route");
    assert_eq!(plain.handler, "Charges::plain");
    // The method is still directly callable with a context, exactly as before
    // the parameter-attribute support existed.
    let _: fn(RouteContext) -> _ = Charges::plain;
}
