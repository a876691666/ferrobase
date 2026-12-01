//! Compiled-extension facade: the public record model/service are reachable
//! without importing internal module paths.

use ferrobase_api::plugin_api::{Record, RecordAppExt, RecordService};
use ferrobase_core::{App, Config};
use std::sync::Arc;

fn unique_dir(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-plugin-api-{label}-{}-{nanos}",
        std::process::id()
    ))
}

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
