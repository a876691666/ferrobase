// id: spec-platform-jsvm-001
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/plugins/jsvm/jsvm.go#L129-L129
//         (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: plugins/jsvm/jsvm.go:129 (`registerHooks` → `loadHookFiles`: every
//         `pb_hooks/*.{js,ts}` file is evaluated in the loader VM at bootstrap;
//         a load/parse error aborts startup with the file name and line)
//
// scenario (manifest): Create pb_hooks/main.pb.js that sets a global; boot →
// the hook ran (a route returns its value); a syntax error in the file → boot
// fails with the file name and line; a non-JS file is ignored.
//
// boundary: JavaScript runtime (ADR 0007)
//
// Mapping (design intent): the JSVM loader is a compile-time boundary here, not
// a runtime one. `pb_hooks/*.js` evaluated at bootstrap → a Rust `Plugin`
// registered with `App::use_plugin`; `App::bootstrap` calls `Plugin::register`
// before it fires `on_bootstrap` (core/app.rs), which is exactly the slot the
// JS loader occupies. "Sets a global" → the plugin publishes a value on an
// `Arc<Mutex<..>>`; the mounted route reads it, so the assertion covers the
// observable "the hook ran before the first request". "A syntax error aborts
// startup" → a module whose registration fails makes `bootstrap()` return the
// error and leaves `App::is_bootstrapped()` false, so no route can be served.
// "A non-JS file is ignored" → the `pb_hooks` directory is inert (ADR 0002 /
// ADR 0007): this scenario drops an intentionally invalid `main.pb.js` plus a
// `notes.txt` before boot and asserts the boot still succeeds, which is the
// boundary's stronger statement (the whole directory is ignored, not just the
// non-JS entries).
//
// unsupported-equivalent: file parsing and the goja `file:line` diagnostic. A
// Rust hook is compiled, so an unparsable hook cannot reach runtime (it is a
// build error). The startup-abort half is reproduced through the module path;
// the fixture feeds the located diagnostic the JSVM loader would have produced
// (`pb_hooks/broken.pb.js:7`), and the scenario asserts it survives to the
// bootstrap error verbatim.

use std::sync::{Arc, Mutex};

use ferrobase_core::{App, Config, Error, Plugin};
use ferrobase_testkit::TempDir;

use super::*;

/// The value a `pb_hooks/main.pb.js` global would have held.
type Global = Arc<Mutex<Option<String>>>;

/// The bootstrap callbacks the loaded module bound (`on*` bindings).
type BootLog = Arc<Mutex<Vec<String>>>;

/// `pb_hooks/main.pb.js` compiled into the extension.
///
/// `register` is the loader's evaluation step: it publishes the module's global
/// and binds its bootstrap hook. `App::bootstrap` invokes it once, before
/// `on_bootstrap` fires.
struct HooksModule {
    global: Global,
    boots: BootLog,
}

impl Plugin for HooksModule {
    fn name(&self) -> &'static str {
        "corpus-pb-hooks"
    }

    fn register(&self, app: &mut App) -> ferrobase_core::Result<()> {
        *self.global.lock().expect("the hook global") = Some("from-hooks".to_owned());
        let boots = Arc::clone(&self.boots);
        app.hooks_mut().on_bootstrap.bind(move |_event| {
            boots.lock().expect("bootstrap log").push("boot".to_owned());
            Ok(())
        });
        Ok(())
    }
}

/// `pb_hooks/broken.pb.js`: the module the loader cannot evaluate.
struct BrokenHooksModule;

impl Plugin for BrokenHooksModule {
    fn name(&self) -> &'static str {
        "corpus-pb-hooks-broken"
    }

    fn register(&self, _app: &mut App) -> ferrobase_core::Result<()> {
        // The located diagnostic goja would report; the loader hands it back
        // verbatim so startup names the offending file and line.
        Err(Error::Hook(
            "pb_hooks/broken.pb.js:7: SyntaxError: unexpected token '}'".to_owned(),
        ))
    }
}

/// Builds and bootstraps an app whose extension is the plugin, like `main.go`'s
/// `app.OnBootstrap` registration followed by `app.Bootstrap()`.
async fn boot_module(temp: &TempDir, plugin: impl Plugin + 'static) -> App {
    let config = Config::new(
        temp.path().join("pb_data"),
        "127.0.0.1:0".parse().expect("a loopback address"),
        true,
    )
    .with_public_dir(temp.path().join("pb_public"));
    let mut app = App::new(config);
    app.use_plugin(plugin);
    app.bootstrap()
        .await
        .expect("bootstrap the extension module");
    app
}

#[tokio::test]
async fn spec_platform_jsvm_001_hooks_loader_contract() {
    let temp = TempDir::new("pb-corpus-jsvm-001").expect("create the temporary directory");

    // The JS source directory from the scenario. `main.pb.js` is deliberately
    // not valid JavaScript and `notes.txt` is not a hook; Ferrobase never reads
    // either (ADR 0007), so neither can influence the boot below.
    let hooks_dir = temp.path().join("pb_hooks");
    std::fs::create_dir_all(&hooks_dir).expect("create pb_hooks");
    std::fs::write(
        hooks_dir.join("main.pb.js"),
        "export default function () { this is not javascript ][",
    )
    .expect("write the invalid pb_hooks file");
    std::fs::write(hooks_dir.join("notes.txt"), "not a hook module")
        .expect("write the non-JS pb_hooks file");

    let global: Global = Arc::default();
    let boots: BootLog = Arc::default();
    let app = boot_module(
        &temp,
        HooksModule {
            global: Arc::clone(&global),
            boots: Arc::clone(&boots),
        },
    )
    .await;

    // The module was evaluated exactly once, before the bootstrap hook.
    assert!(app.is_bootstrapped());
    assert_eq!(
        global.lock().expect("the hook global").as_deref(),
        Some("from-hooks"),
        "the loaded module published its global during registration"
    );
    assert_eq!(
        boots.lock().expect("bootstrap log").as_slice(),
        ["boot"],
        "the hook the module bound ran on the real bootstrap"
    );

    // A route reads the global, exactly like the JS route a `pb_hooks` file
    // would have mounted; it exists only because the module was loaded.
    let route_global = Arc::clone(&global);
    let hello = move |_context: RouteContext| {
        let route_global = Arc::clone(&route_global);
        async move {
            let published = route_global.lock().expect("the hook global").clone();
            Ok::<_, ApiError>(Response::json(json!({ "global": published })))
        }
    };
    let server = start_server(Arc::new(app), move |builder| {
        builder.route_table().get("/api/hello", hello);
    })
    .await;

    let reply = server.get("/api/hello").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["global"], json!("from-hooks"));
    server.shutdown().await;

    // A module that cannot be loaded aborts bootstrap with the loader's
    // diagnostic; the app is never bootstrapped, so nothing can serve.
    let broken_temp =
        TempDir::new("pb-corpus-jsvm-001-broken").expect("create the broken temporary directory");
    let mut broken = App::new(
        Config::new(
            broken_temp.path().join("pb_data"),
            "127.0.0.1:0".parse().expect("a loopback address"),
            true,
        )
        .with_public_dir(broken_temp.path().join("pb_public")),
    );
    broken.use_plugin(BrokenHooksModule);

    let error = broken
        .bootstrap()
        .await
        .expect_err("a load error must abort startup");
    let text = error.to_string();
    assert!(
        text.contains("pb_hooks/broken.pb.js:7"),
        "the startup error must name the hook file and line: {text}"
    );
    assert!(
        !broken.is_bootstrapped(),
        "a failed load must leave the app unbootstrapped"
    );
    broken.shutdown();
}
