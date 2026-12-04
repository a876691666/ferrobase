//! Compiled-extension facade: the public record model/service are reachable
//! without importing internal module paths.

mod common;

use common::unique_dir;

use ferrobase_api::plugin_api::{Record, RecordAppExt, RecordService};
use ferrobase_core::{App, Config};
use std::sync::Arc;

fn _assert_types(app: Arc<App>) {
    let _service: RecordService = app.record_service();
    let _record: Option<Record> = None;
}

#[test]
fn plugin_facade_reexports_record_and_service() {
    let dir = unique_dir("compile");
    let app = Arc::new(App::new(Config::new(
        &dir,
        "127.0.0.1:0".parse().unwrap(),
        true,
    )));
    _assert_types(app);
}
