// id: life-007
// source: pedrozadotdev/pocketblocks https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L33-L37 (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
// go: behaviour summary only — the source is AGPL-3.0-only, so no code is
// quoted. The hook is registered on `app.OnAfterBootstrap().Add(...)` and its
// only effect is to lower `app.Dao().ModelQueryTimeout` for the process; it
// does not read or write any record. Link:
// https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L33-L37
//
// v0.22- forward mapping (written before the Rust equivalent, per the corpus
// rules for the old API generation):
//   * `app.OnAfterBootstrap().Add(fn)` (v0.22-) → `hooks.on_bootstrap.bind(fn)`
//     (v0.23+ `OnBootstrap`): both run after the databases/settings/system
//     migrations are ready.
//   * `app.Dao().ModelQueryTimeout` (v0.22-) → `Config::query_timeout` (v0.42.3
//     `--queryTimeout`), enforced per SELECT by `Database::with_conn`. It is a
//     config knob in Ferrobase, so it is applied before bootstrap and the
//     bootstrap hook observes the already-configured database.

use std::time::Duration;

use ferrobase_testkit::TestApp;

#[tokio::test]
async fn life_007() {
    let timeout = Duration::from_secs(7);
    let app = TestApp::builder()
        .expect("create the pb-corpus temporary directory")
        .with_config(|config| config.query_timeout = timeout)
        .build()
        .await
        .expect("bootstrap the pb-corpus app");

    app.events().assert_contains("on_bootstrap");
    assert_eq!(
        app.app().config().query_timeout,
        timeout,
        "the bootstrap-configured query timeout is the app config"
    );
    assert_eq!(
        app.app().db().query_timeout(),
        Some(timeout),
        "the database enforces the configured per-SELECT deadline"
    );
}
