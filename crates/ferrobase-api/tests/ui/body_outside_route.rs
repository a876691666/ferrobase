//! `#[body]` is syntax `#[controller]` consumes, not a real attribute: outside
//! a controller method rustc must reject it.

async fn not_a_controller(#[body] payload: String) -> String {
    payload
}

fn main() {}
