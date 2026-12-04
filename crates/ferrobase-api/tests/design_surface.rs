//! A snapshot of the hook API **as `DESIGN.md` promises it**.
//!
//! Every other hook test in this repository asks "does the implemented thing
//! work?". This file asks the opposite question: **"does the promised thing
//! exist, with the promised shape?"** The distinction matters — 3310 tests were
//! green while four capabilities from the design document could not be written
//! at all, because nothing was testing against the document.
//!
//! Source of truth: `docs/hooks/parts/*.md`, corrected by
//! `.scratch/hook-alignment/DECISION.md` and
//! `docs/adr/0009-hook-declaration-decisions.md`. Where the two disagree this
//! file follows the **decision** and says so.
//!
//! # Two kinds of check
//!
//! * **Shape checks** are ordinary code that must compile: a struct that
//!   implements a trait the designed way, a closure that calls every promised
//!   method. If it compiles, the shape is right.
//! * **Presence checks** read the source and assert a symbol exists. They are
//!   used for things that are still missing, because a *missing* method cannot
//!   be written in a test without breaking compilation for the whole file —
//!   one `E0599` would hide every other check in here.
//!
//! A presence check that starts passing should be upgraded to a shape check,
//! and the work item that added the symbol should delete the entry from
//! `PENDING` below. That list is the machine-readable half of the alignment
//! audit.

use std::sync::Arc;

use ferrobase_api::hook_registry::{ErasedBuild, HookDecl, InstallReport, Selector, Slot};
use ferrobase_core::events::{MailerEvent, RecordEvent, RecordRequestEvent};
use ferrobase_core::hook_ctx::{Ctx, Hook, Middleware};
use ferrobase_core::{App, AppHooks, AsyncHook, ChainEvent, Error, SharedSettings};

// ---------------------------------------------------------------------------
// Capabilities the design promises but the code does not have yet.
// ---------------------------------------------------------------------------

/// Each entry is `(work item, symbol, file relative to the workspace root)`.
///
/// Empty as of W1/W2/W3/W4-4 landing. The W1 (`pub build:`) and W2
/// (`fn install_all(`) entries were deleted when both symbols landed: the
/// `build = ` path is executed by `build_constructs_the_handler_from_the_app`
/// and discovery by `install_all_discovers_the_declarations`, which is the
/// delete-on-done contract this list exists for. The mechanism stays because it
/// is how the next promised-but-absent capability gets tracked without breaking
/// the build for every other check in this file.
///
/// Deleting an entry is how a work item proves it is done. The list is kept in
/// one place so the audit and the tests cannot drift apart.
const PENDING: &[(&str, &str, &str)] = &[];

fn read(relative: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Reports which promised capabilities are still missing.
///
/// Ignored by default and run explicitly by whoever is working through the
/// alignment work items: `cargo test -p ferrobase-api --test design_surface --
/// --ignored pending_capabilities`.
#[test]
#[ignore = "diagnostic: lists the work items that are still open. Run with --ignored"]
fn pending_capabilities() {
    // Positive control. `PENDING` is empty, which would make the assertion
    // below true no matter what — a scanner that had silently stopped working
    // would look identical to a clean run. Probe a symbol that must exist, and
    // a symbol that must not, so the mechanism is proven before it is trusted.
    assert!(
        read("crates/ferrobase-api/src/hook_registry.rs").contains("pub fn diagnostic_lines"),
        "the scanner cannot even find a symbol that exists; fix it before trusting the empty list"
    );
    assert!(
        !read("crates/ferrobase-api/src/hook_registry.rs")
            .contains("pub fn this_symbol_must_not_exist"),
        "the scanner reports symbols that are absent"
    );

    let mut open: Vec<String> = Vec::new();
    for (item, symbol, file) in PENDING {
        if !read(file).contains(symbol) {
            open.push(format!("{item}: `{symbol}` missing from {file}"));
        }
    }
    assert!(
        open.is_empty(),
        "{} design promise(s) not implemented yet:\n  {}",
        open.len(),
        open.join("\n  ")
    );
}

// ---------------------------------------------------------------------------
// Shape checks — these compile only if the promised shape is real.
// ---------------------------------------------------------------------------

struct ShapeProbe {
    _state: u32,
}

impl Hook<RecordEvent> for ShapeProbe {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

struct MiddlewareProbe;

impl Middleware<RecordEvent> for MiddlewareProbe {
    type Output = ();

    async fn call(&self, _ctx: &mut Ctx<'_, RecordEvent>) -> Self::Output {}
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn handler_traits_have_the_designed_shape() {
    assert_send_sync::<ShapeProbe>();
    assert_send_sync::<MiddlewareProbe>();
}

/// DESIGN.md:56-69. Event accessors here; `db`/`logger` are shape-checked in
/// `ctx_db_and_logger` below. No presence entry ever covered `db`/`logger` —
/// `PENDING` only ever tracked `build` and `install_all` — so nothing upstream
/// "proves they exist" except the compiler.
fn ctx_surface(ctx: &mut Ctx<'_, RecordEvent>) {
    let _: &RecordEvent = ctx.event();
    let _: &mut RecordEvent = ctx.event_mut();
    let _: bool = ctx.has_app();
    let _: Result<Arc<App>, Error> = ctx.app();
}

/// `docs/hooks/parts/02-writing-styles.md:179`: `ctx.settings()` is an
/// `Arc<Settings>` snapshot that may be held across an `await` for free.
///
/// The annotation is the shape check: `SharedSettings` is
/// `Arc<Settings>`, not an owned `Settings` and not `&Settings` borrowed from
/// the context. `ctx_settings_is_the_shared_snapshot` below runs the identity
/// half, because a per-call copy would satisfy this signature just as well.
fn ctx_settings(ctx: &mut Ctx<'_, MailerEvent>) -> Result<(), Error> {
    let settings: SharedSettings = ctx.settings()?;
    let _ = settings;
    Ok(())
}

/// Two calls must hand back the **same** allocation, not two equal copies.
///
/// A `Settings::clone()` per call compiles, type-checks and even compares
/// equal, but it quietly changes what "snapshot" means: a handler that reads
/// `settings.meta` twice would see two different values if the app published a
/// new snapshot in between, and holding one across an `await` would stop being
/// free. `Arc::ptr_eq` is the only assertion that separates the two.
#[test]
fn ctx_settings_is_the_shared_snapshot() {
    let app = Arc::new(App::new(ferrobase_core::Config::new(
        std::env::temp_dir().join("ferrobase-design-surface-ctx-settings"),
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    )));
    let mut event = LoggerEvent;
    let ctx = Ctx::with_app(&mut event, Some(Arc::clone(&app)));

    let first: SharedSettings = ctx.settings().expect("the ctx carries an app handle");
    let second: SharedSettings = ctx.settings().expect("the ctx carries an app handle");
    assert!(
        Arc::ptr_eq(&first, &second),
        "`ctx.settings()` must return the same `Arc<Settings>` on every call"
    );
    assert!(
        Arc::ptr_eq(&first, &app.settings()),
        "`ctx.settings()` must return the app's current snapshot, not a copy of it"
    );
}

/// DESIGN.md:63-64 promises `db()` and `logger()`.
///
/// ADR 0009 W3 kept both but adjusted the shapes: `db` inherits `App::db`'s
/// borrow (so it returns `Result` only because the app handle is optional), and
/// `logger` is a `HookLogger` rather than a `tracing` macro so the record can
/// carry the module, slot and handler. This function is only the shape check —
/// `ctx_exposes_the_designed_methods` runs the logger for real.
fn ctx_db_and_logger(ctx: &mut Ctx<'_, RecordEvent>) {
    let db: Result<&ferrobase_db::Database, Error> = ctx.db();
    let logger: ferrobase_core::hook_ctx::HookLogger = ctx.logger();

    // The four levels the design's examples use.
    logger.info("created");
    logger.warn("slow");
    logger.error("failed");
    logger.debug("detail");

    // The origin is what makes a record attributable.
    let origin: ferrobase_core::hook_ctx::HookOrigin = logger.origin();
    let _: &'static str = origin.module;
    let _: &'static str = origin.slot;
    let _: &'static str = origin.handler;
    let _ = db;
}

#[test]
fn ctx_exposes_the_designed_methods() {
    let _ = ctx_surface;
    let _ = ctx_settings;
    let _ = ctx_db_and_logger;
    // The shape checks above only prove the methods compile; this executes
    // the logger's emit path.
    assert_logger_stamps_the_origin();
}

/// Shared sink for the test subscriber: collects rendered `tracing` records.
#[derive(Clone, Default)]
struct CapturedOutput(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedOutput {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("captured output")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CapturedOutput {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().expect("captured output").clone())
            .expect("tracing emitted UTF-8")
    }
}

/// The event carrier for the logger check: `Ctx` only needs an `AppAccess`
/// event, and the logger never reads the app.
struct LoggerEvent;

impl ferrobase_core::hook_ctx::AppAccess for LoggerEvent {
    fn app_value(&self) -> Option<Arc<App>> {
        None
    }
}

/// Runs `HookLogger::info/warn/error/debug` against a capture subscriber.
///
/// `ctx_db_and_logger` only makes the calls compile. This is the half that
/// executes them: the subscriber renders what the macros emit, so the
/// assertions below fail if the logger stops stamping a field or drops a
/// record. The subscriber is installed thread-locally (`with_default`), so the
/// other tests in this binary keep the no-op global default.
fn assert_logger_stamps_the_origin() {
    let mut event = LoggerEvent;
    let ctx = Ctx::with_origin(
        &mut event,
        "snapshot::logger",
        "record_create_success",
        "LoggerProbe",
    );
    let logger = ctx.logger();

    // Public surface, reachable without a subscriber.
    let origin = logger.origin();
    assert_eq!(origin.module, "snapshot::logger");
    assert_eq!(origin.slot, "record_create_success");
    assert_eq!(origin.handler, "LoggerProbe");

    let captured = CapturedOutput::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .finish();

    tracing::subscriber::with_default(subscriber, || {
        logger.info("created");
        logger.warn("slow");
        logger.error("failed");
        logger.debug("detail");
    });

    let output = captured.text();
    for message in ["created", "slow", "failed", "detail"] {
        assert!(
            output.contains(message),
            "the `{message}` record is missing:\n{output}"
        );
    }
    // `tracing-subscriber` renders string fields with `Debug`, hence the quotes.
    for field in [
        r#"module="snapshot::logger""#,
        r#"slot="record_create_success""#,
        r#"handler="LoggerProbe""#,
    ] {
        assert!(
            output.contains(field),
            "logger must stamp `{field}`:\n{output}"
        );
    }
    // Every level is expected to carry the stamp, not just the first one.
    // All three fields are counted, not just `module`: asserting one field
    // leaves the other two free to be dropped from a single level and still
    // pass, which a reverse check caught.
    for field in ["module", "slot", "handler"] {
        assert_eq!(
            output.matches(&format!("{field}=")).count(),
            4,
            "all four levels must stamp `{field}`:\n{output}"
        );
    }
}

/// DESIGN.md:351-359. The five metadata fields, plus the stateless binding arm.
fn decl_surface(decl: &HookDecl) {
    let _: &'static str = decl.id;
    let _: &'static str = decl.module;
    let _: Slot = decl.slot;
    let _: &'static [&'static str] = decl.tags;
    let _: i32 = decl.priority;
    let _: Option<fn(&mut AppHooks)> = decl.install;
    // The two binding arms are separate fields, and this one is what a
    // `build =` declaration fills. The design renders `HookDecl` as a `text`
    // fence (it ends in `inventory::collect!`, which cannot be repeated), so
    // this line is the only thing keeping that fence honest.
    let _: Option<&'static dyn ErasedBuild> = decl.build;
}

/// `docs/hooks/parts/04-metadata-and-selector.md` renders the exact/under rule as
/// a `text` fence (it is program output, not a program). This is that output,
/// made executable: `module()` is exact, `module_under()` includes `::`
/// descendants and respects the boundary (`auditx` is not a child of `audit`).
/// The design's "why not `module_path!()`" argument, made checkable.
///
/// The doc renders it as a `text` fence (it is probe output, not a program) and
/// claims the macro expands to **different text depending on the compilation
/// target**: the crate path inside the library, just the target name inside a
/// test binary. Asserting it here keeps that argument honest — if Rust ever
/// changed the expansion, the design's reason for a required `module = "..."`
/// would quietly stop being true.
#[test]
fn module_path_differs_between_the_library_and_a_test_binary() {
    let here = module_path!();
    assert!(
        here.starts_with("design_surface"),
        "in an integration test the crate path starts with the test target, not the library: {here}"
    );
    assert!(
        !here.starts_with("ferrobase_api"),
        "if this started with the library name the design's argument would be wrong: {here}"
    );
}

#[test]
fn exact_and_under_selectors_match_the_documented_output() {
    use ferrobase_api::hook_registry::ModuleMatch;

    // The two variants the sketch lists must both exist and be distinct.
    assert_ne!(
        ModuleMatch::Exact("audit"),
        ModuleMatch::Under("audit"),
        "the sketch lists two variants"
    );

    let decl_for = |module: &'static str| HookDecl {
        id: "Probe",
        module,
        slot: Slot::RecordCreateSuccess,
        tags: &[],
        priority: 0,
        install: Some(|_| {}),
        build: None,
    };
    let audit = decl_for("audit");
    let smtp = decl_for("audit::smtp");
    let db = decl_for("audit::db");
    let audit_x = decl_for("auditx");

    // `module("audit")` → only "audit".
    let exact = Selector::module("audit");
    assert!(exact.matches(&audit));
    assert!(!exact.matches(&smtp));
    assert!(!exact.matches(&db));
    assert!(!exact.matches(&audit_x));

    // `module_under("audit")` → "audit" plus its `::` descendants, not "auditx".
    let under = Selector::module_under("audit");
    assert!(under.matches(&audit));
    assert!(under.matches(&smtp));
    assert!(under.matches(&db));
    assert!(!under.matches(&audit_x), "auditx is not a child of audit");
}

/// `HookOrigin`'s doc claims a hand-built context logs `-` for every field, and
/// that `Default` means `UNKNOWN`. Both are `text`-fence claims, so they are
/// asserted here instead: a derived `Default` would yield `("","","")` and the
/// log would say nothing at all.
#[test]
fn hook_origin_defaults_to_unknown() {
    use ferrobase_core::hook_ctx::HookOrigin;

    assert_eq!(HookOrigin::default(), HookOrigin::UNKNOWN);
    assert_eq!(HookOrigin::UNKNOWN.module, "-");
    assert_eq!(HookOrigin::UNKNOWN.slot, "-");
    assert_eq!(HookOrigin::UNKNOWN.handler, "-");

    // `Clone`/`Copy` are part of the sketch: `HookLogger` is returned by value,
    // so it cannot hold a non-Copy origin. Asserting the bounds (rather than
    // calling `.clone()`) also keeps clippy's `clone_on_copy` quiet.
    fn is_copy_clone<T: Copy + Clone + PartialEq>() {}
    is_copy_clone::<HookOrigin>();
    let origin = HookOrigin::UNKNOWN;
    let copied = origin;
    assert_eq!(copied, origin);
}

#[test]
fn hook_decl_has_the_designed_metadata_fields() {
    let _ = decl_surface;
}

/// DESIGN.md:295-327.
fn selector_surface(decl: &HookDecl) {
    let _ = Selector::all();
    let _ = Selector::module("audit");
    let _ = Selector::module_under("audit");
    let _ = Selector::id("audit_hook");
    let _ = Selector::slot(Slot::RecordCreateSuccess);
    let _ = Selector::tag("posts");
    let _ = Selector::module("audit").and(Selector::tag("posts"));
    let _ = Selector::module("audit").or(Selector::module("search"));
    let _: bool = Selector::all().matches(decl);
}

#[test]
fn selector_has_the_designed_surface() {
    let _ = selector_surface;
}

#[test]
fn install_report_exposes_conflicts() {
    fn surface(report: &InstallReport) {
        let _ = &report.conflicts;
    }
    let _ = surface;
}

/// DESIGN.md:329-345: `module` is exact and `module_under` includes `::`
/// descendants, so the two constructors must differ.
#[test]
fn module_under_is_a_distinct_constructor() {
    let exact = Selector::module("audit");
    let under = Selector::module_under("audit");
    assert!(format!("{exact:?}") != format!("{under:?}"));
}

/// The two ways of reaching the installer must agree, and the crate root must
/// keep re-exporting it.
///
/// `AppInstallExt` is implemented for both `App` and `&mut App`; only the `App`
/// receiver was exercised anywhere. The root re-export
/// (`ferrobase_api::AppInstallExt`) was likewise unused, so deleting it would
/// have broken the documented import path without a single test going red.
#[test]
fn the_mut_reference_receiver_and_the_root_reexport_both_work() {
    // Importing through the crate root is the point: if the re-export is
    // dropped this line stops compiling.
    use ferrobase_api::AppInstallExt;
    use ferrobase_core::Config;
    use std::net::SocketAddr;

    let mut app = App::new(Config::new(
        std::env::temp_dir().join("ferrobase-design-surface-mut-receiver"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    ));

    // Prove the `&mut App` impl exists, then run through it. Passing the
    // reference as the generic parameter makes the receiver type explicit:
    // `T = &mut App`, so this cannot silently fall back to the `App` impl.
    fn requires_ext<T: AppInstallExt>() {}
    requires_ext::<&mut App>();

    fn install_via<T: AppInstallExt>(mut target: T) -> InstallReport {
        target.install_module("snapshot")
    }
    let report = install_via(&mut app);
    assert!(
        report.installed_ids().contains(&"StatelessProbe"),
        "the `&mut App` receiver must install like the `App` one: {:?}",
        report.installed_ids()
    );
}

#[test]
fn route_entry_has_the_designed_fields() {
    use ferrobase_api::route_decl::{RegisteredRoute, RouteConflict, RouteEntry, RouteReport};
    use ferrobase_api::server::RouteSpec;

    fn entry(e: RouteEntry) {
        let _: &'static str = e.module;
        // `method` is a rendered string (not an `http::Method`) and `spec` is
        // the builder input kept alongside it. Both were unasserted, so the
        // design's `text`-fenced `RouteEntry` sketch had no guard at all.
        let _: String = e.method;
        let _: String = e.path;
        let _: &'static str = e.handler;
        let _: RouteSpec = e.spec;
    }
    fn report(r: RouteReport) {
        let _: Vec<RegisteredRoute> = r.registered;
        let _: Vec<RouteConflict> = r.conflicts;
    }
    let _ = (entry, report);
}

/// DESIGN.md:589-603.
#[test]
fn route_conflict_has_the_designed_variants() {
    use ferrobase_api::route_decl::RouteConflict;

    fn surface(conflict: &RouteConflict) {
        match conflict {
            // The field *types* are part of the sketch, so bind them explicitly:
            // `DuplicatePath` carries `&'static str` paths while
            // `AmbiguousMatch` carries owned `String`s.
            RouteConflict::DuplicatePath {
                method,
                path,
                first,
                second,
            } => {
                let _: &String = method;
                let _: &String = path;
                let _: &&'static str = first;
                let _: &&'static str = second;
            }
            RouteConflict::AmbiguousMatch {
                method,
                first,
                second,
            } => {
                let _: &String = method;
                let _: &String = first;
                let _: &String = second;
            }
        }
    }
    let _ = surface;
}

// ---------------------------------------------------------------------------
// Enumerations
// ---------------------------------------------------------------------------

// The three enumeration sizes (`Slot` 88, `EventKind` 88, `HookKind` 89) are
// owned by `tests/enum_consistency.rs`:
// `slot_and_event_kind_both_have_eighty_eight_entries` and
// `hook_kind_has_eighty_nine_entries`. Asserting the same three numbers here as
// well added no coverage — both copies fail together — so this file defers to
// that one instead of keeping a fourth copy of the count.

// ---------------------------------------------------------------------------
// Resolutions recorded so they cannot be silently "restored"
// ---------------------------------------------------------------------------

/// DESIGN.md:41-54 sketches a `Flow` enum, contradicting its own chain
/// decisions at `:14` and `:631` ("handlers drive the chain explicitly").
/// The implementation follows the decisions: there is no `Flow`.
///
/// AUDIT B2/B3 records this as document cleanup, not a code gap.
#[test]
fn there_is_no_flow_enum_by_design() {
    let source = read("crates/ferrobase-core/src/hook_ctx.rs");
    assert!(
        !source.contains("enum Flow"),
        "DESIGN.md:47-54 sketches a `Flow` enum, but the design's own chain \
         decisions (:14, :631) forbid automatic driving. If `Flow` reappears, \
         update DESIGN.md and this test together."
    );
}

/// DESIGN.md:471-476 says `hook!` is kept as the closure path. The corpus no
/// longer uses it, so pin that it still expands — "unused" must not quietly
/// become "removed".
/// The design says the corpus no longer uses the `hook!` closure macro.
///
/// That claim was only ever a one-off `grep` in a review. Scanning the corpus
/// here makes it a test: the macro is still available (see
/// `the_closure_macro_is_still_available`), it is simply no longer the shape the
/// examples use, and a re-introduction would re-fork the documented style.
#[test]
fn the_corpus_does_not_use_the_closure_macro() {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/pb-corpus/src");

    fn scan(
        dir: &std::path::Path,
        hits: &mut Vec<String>,
        broad: &mut Vec<String>,
        seen: &mut usize,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan(&path, hits, broad, seen);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                *seen += 1;
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                for (index, line) in text.lines().enumerate() {
                    if !line.trim_start().starts_with("//") && line.contains("hook!(") {
                        hits.push(format!("{}:{}", path.display(), index + 1));
                    }
                    // The design says the corpus installs explicitly, because
                    // every scenario shares one test binary and the argument-free
                    // entry points would drag in its neighbours' declarations.
                    if !line.trim_start().starts_with("//") && line.contains("install_all(") {
                        broad.push(format!("{}:{}", path.display(), index + 1));
                    }
                }
            }
        }
    }

    let mut hits = Vec::new();
    let mut broad = Vec::new();
    let mut seen = 0usize;
    scan(&root, &mut hits, &mut broad, &mut seen);
    // Without this the two assertions below are vacuously true whenever the
    // directory cannot be read (a moved corpus, a sandbox, a typo in the path).
    assert!(
        seen > 100,
        "the corpus scan found only {seen} .rs files — it is not looking at the corpus"
    );
    assert!(
        hits.is_empty(),
        "the corpus is meant to be declaration-only; `hook!` came back at {hits:?}"
    );
    assert!(
        broad.is_empty(),
        "the corpus must assemble explicitly (shared test binary); the argument-free \
         `install_all` appeared at {broad:?}"
    );
}

#[test]
fn the_closure_macro_is_still_available() {
    use ferrobase_core::hook;

    fn surface(event: &mut RecordEvent) -> ferrobase_core::async_hooks::BoxHookFuture<'_> {
        let handler: ferrobase_core::async_hooks::AsyncHandlerFn<RecordEvent> =
            Arc::new(hook!(|e| {
                e.mark_next_called();
                Ok(())
            }));
        handler(event)
    }
    let _ = surface;
}

// ---------------------------------------------------------------------------
// Declaration and stacking (DESIGN.md:113-172, 226-246)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StatelessProbe;

#[ferrobase_hook_derive::hook(module = "snapshot", RecordCreateSuccess, tags = ["snapshot"], default)]
impl Hook<RecordEvent> for StatelessProbe {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

struct StatefulProbe {
    _sink: Arc<std::sync::Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(module = "snapshot", RecordUpdateSuccess, tags = ["snapshot"])]
impl Hook<RecordEvent> for StatefulProbe {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

#[test]
fn stateless_and_stateful_handlers_both_declare() {
    let _ = STATELESS_PROBE_RECORD_CREATE_SUCCESS_DECL;
    let _ = STATEFUL_PROBE_RECORD_UPDATE_SUCCESS_DECL;
    let _ = stateful_probe_with_instance_record_update_success;
}

/// DESIGN.md:226-246: one `impl` may carry several `#[hook]` attributes when
/// the slots share an event type. The corpus drifted away from this (AUDIT B1)
/// — pinned here so it cannot drift again.
#[derive(Default)]
struct StackedProbe;

#[ferrobase_hook_derive::hook(module = "snapshot", RecordCreateSuccess, tags = ["stacked"], default)]
#[ferrobase_hook_derive::hook(module = "snapshot", RecordDeleteSuccess, tags = ["stacked"], default)]
impl Hook<RecordEvent> for StackedProbe {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

/// DESIGN.md:198-224's configured handler: the instance comes from the app.
///
/// The design writes this as `#[hook(..., build = Self::from_app)]`. The point
/// is that a handler whose fields come from `settings()` stays installable by
/// selector — without `build =` the only route is `*_with_instance`, which
/// bypasses `Selector` and therefore cannot be installed by module.
struct ConfiguredProbe {
    /// Read from the app at install time.
    enabled: bool,
}

impl ConfiguredProbe {
    fn from_app(app: &App) -> Self {
        // Really touch the app, so the two-phase borrow is exercised: this
        // reads `&App`, and the generated code later takes `&mut App`.
        let settings = app.settings();
        let _ = settings;
        Self { enabled: true }
    }
}

/// A **generic** handler with `build = Self::from_app`.
///
/// The macro rewrites the leading `Self` into the real self type, and the
/// rewrite must keep the type arguments: emitting `Configured::<...>`-less
/// `Configured::from_app` would leave `T` uninferable and fail to compile.
/// This fixture exists so that regression is a compile error, not a surprise.
struct GenericProbe<T> {
    marker: std::marker::PhantomData<T>,
}

impl<T> GenericProbe<T> {
    fn from_app(_app: &App) -> Self {
        Self {
            marker: std::marker::PhantomData,
        }
    }
}

#[ferrobase_hook_derive::hook(
    module = "snapshot::generic",
    RecordCreateSuccess,
    tags = ["generic"],
    build = Self::from_app
)]
impl Hook<RecordEvent> for GenericProbe<u8> {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // The phantom keeps the generated build impl's type arguments applied.
        let _: &std::marker::PhantomData<u8> = &self.marker;
        ctx.next().await
    }
}

#[ferrobase_hook_derive::hook(
    module = "snapshot::configured",
    RecordCreateSuccess,
    tags = ["configured"],
    build = Self::from_app
)]
impl Hook<RecordEvent> for ConfiguredProbe {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // The field came from the app, so a bound handler carries it.
        assert!(self.enabled, "config read at install time must survive");
        ctx.next().await
    }
}

thread_local! {
    /// Constructions recorded by [`BuildProbe`], on the thread that installed it.
    ///
    /// Thread-local rather than a global counter: `install_with_app` runs the
    /// `build =` constructor synchronously on the installing thread, so a
    /// sibling test's `install_all` — which also discovers every declaration in
    /// this binary — can construct this probe without touching the log this
    /// test reads. A shared counter cannot tell "my install ran" from "another
    /// test installed it for me", which is exactly how the previous assertion
    /// could pass vacuously.
    static BUILD_PROBE_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The build test's own probe: no other test hands this declaration to an app.
///
/// `ConfiguredProbe` is shared with the module-filter tests, so it cannot
/// witness "this test's install ran". This probe is passed to
/// `install_hooks` explicitly and the test resets its counter immediately
/// before that call, making the assertion non-vacuous.
struct BuildProbe;

impl BuildProbe {
    fn from_app(app: &App) -> Self {
        // Same two-phase borrow as `ConfiguredProbe`: read through `&App`
        // here, bind later through `&mut App`.
        let _ = app.settings();
        BUILD_PROBE_RUNS.with(|runs| runs.set(runs.get() + 1));
        Self
    }
}

#[ferrobase_hook_derive::hook(
    module = "snapshot::build_probe",
    RecordCreateSuccess,
    build = Self::from_app
)]
impl Hook<RecordEvent> for BuildProbe {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

#[test]
fn build_constructs_the_handler_from_the_app() {
    use ferrobase_api::hook_registry::AppInstallExt;
    use ferrobase_core::Config;
    use std::net::SocketAddr;

    // Reset only this thread's log; other tests cannot append to it.
    BUILD_PROBE_RUNS.with(|runs| runs.set(0));

    let mut app = App::new(Config::new(
        std::env::temp_dir().join("ferrobase-design-surface-build"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    ));
    assert!(
        app.hooks().on_record_create_success.is_empty(),
        "nothing is bound before install"
    );

    // Install the dedicated declaration only. `install_all` used to pull in
    // every other probe in this binary, which is the cross-test contamination
    // this test must not depend on.
    let report = app.install_hooks(&[&BUILD_PROBE_RECORD_CREATE_SUCCESS_DECL], &Selector::all());

    // Assert the constructor ran before reading the report: if `build =` were
    // skipped, `installed_ids` could still list the declaration, but a counter
    // that only this test can increment cannot be non-zero by accident.
    BUILD_PROBE_RUNS.with(|runs| {
        assert_eq!(
            runs.get(),
            1,
            "`build = Self::from_app` must run exactly once for this install"
        )
    });
    assert!(
        report.installed_ids().contains(&"BuildProbe"),
        "the build declaration must be installed: {:?}",
        report.installed
    );
    assert!(
        !app.hooks().on_record_create_success.is_empty(),
        "the built handler must be bound"
    );
}

/// The two declarations stacking produces must target different slots but the
/// same handler.
///
/// The shared `id` is correct, not a bug: `id` names the *handler*, and a
/// stacked `impl` is one handler bound twice. `Selector::id` therefore selects
/// both slots, which is exactly what "install this handler" means.
///
/// This is the behavioural half of the (now deleted) W2 presence entry:
/// `install_all()` must discover the declarations through `inventory`, not only
/// the ones a caller hands it. The declarations it should find are this file's
/// own probes.
#[test]
fn install_all_discovers_the_declarations() {
    use ferrobase_api::hook_registry::AppInstallExt;
    use ferrobase_core::Config;
    use std::net::SocketAddr;

    let mut app = App::new(Config::new(
        std::env::temp_dir().join("ferrobase-design-surface-install-all"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    ));

    let report = app.install_all();

    // The stateless probe opted into `default`, so the selector path binds it.
    assert!(
        report.installed_ids().contains(&"StatelessProbe"),
        "install_all missed the stateless probe: {:?}",
        report.installed
    );
    // The stacked probe contributes one declaration per attribute, so the same
    // id appears twice — it is one handler bound to two slots.
    assert_eq!(
        report
            .installed_ids()
            .iter()
            .filter(|id| **id == "StackedProbe")
            .count(),
        2,
        "the stacked impl must yield two declarations: {:?}",
        report.installed
    );
    // The stateful probe has no `default`, so it is declared but not installed.
    assert!(
        !report.installed_ids().contains(&"StatefulProbe"),
        "a declaration without `default` has no installer: {:?}",
        report.installed
    );

    // Discovery is only useful if the slots actually filled up.
    assert!(!app.hooks().on_record_create_success.is_empty());
    assert!(!app.hooks().on_record_delete_success.is_empty());
}

/// The argument-free entries must filter by module, exact vs `::` descendants.
///
/// This is the behavioural counterpart to `install_all_discovers…`: discovery
/// is global, so the selector is the only thing keeping two modules apart.
#[test]
fn argument_free_entries_filter_by_module() {
    use ferrobase_api::hook_registry::AppInstallExt;
    use ferrobase_core::Config;
    use std::net::SocketAddr;

    let build_app = |name: &str| {
        App::new(Config::new(
            std::env::temp_dir().join(name),
            SocketAddr::from(([127, 0, 0, 1], 0)),
            true,
        ))
    };

    // Exact: `snapshot` only. `snapshot::configured` is a child, not a match.
    let mut exact = build_app("ferrobase-design-surface-exact");
    let report = exact.install_module("snapshot");
    assert!(
        report.installed_ids().contains(&"StatelessProbe"),
        "{:?}",
        report.installed_ids()
    );
    assert!(
        !report.installed_ids().contains(&"ConfiguredProbe"),
        "`module` is exact, not a prefix: {:?}",
        report.installed_ids()
    );

    // Under: descendants come along.
    let mut under = build_app("ferrobase-design-surface-under");
    let report = under.install_module_under("snapshot");
    assert!(
        report.installed_ids().contains(&"StatelessProbe"),
        "{:?}",
        report.installed_ids()
    );
    assert!(
        report.installed_ids().contains(&"ConfiguredProbe"),
        "`module_under` includes `snapshot::configured`: {:?}",
        report.installed_ids()
    );
}

#[test]
fn one_impl_can_declare_several_slots() {
    let create = &STACKED_PROBE_RECORD_CREATE_SUCCESS_DECL;
    let delete = &STACKED_PROBE_RECORD_DELETE_SUCCESS_DECL;

    assert_ne!(create.slot, delete.slot, "each attribute targets a slot");
    assert_eq!(create.id, delete.id, "both name the same handler");
    assert_eq!(
        create.module, delete.module,
        "one `module` shapes the group"
    );
}

// ---------------------------------------------------------------------------
// The assembly entry points
// (`docs/hooks/parts/05-assembly-and-report.md`, `04-metadata-and-selector.md`)
//
// These six guards pin claims the document makes about *assembly* — a stage the
// rest of this file only ever exercises through one path at a time. Each claim
// is true today and nothing would notice it quietly becoming false: an
// auto-install in `App::new`, a module entry point that lists a `build`
// declaration without constructing it, an entry point that never gets the
// `build` arm at all, a report that reorders its input, or the two independent
// `inventory` collectors bleeding into one another. A guard is here because the
// failure is invisible from the report alone — the report is produced next to
// the binding, so listing and binding have to be witnessed separately.
// ---------------------------------------------------------------------------

/// An app for the assembly guards. `App::new` touches no directory, so these
/// names only matter for diagnostics.
fn test_app(name: &str) -> App {
    App::new(ferrobase_core::Config::new(
        std::env::temp_dir().join(name),
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    ))
}

/// `App::new` binds nothing — in **every** slot, not just the one the previous
/// check happened to inspect.
///
/// The document (`05-assembly-and-report.md:26-27`) makes construction and
/// assembly two separate steps: "`App::new` 不自动装 —— 现有契约是「装两次会绑两
/// 次」，自动装加显式调用会重复绑定." Nothing enforced the "不自动装" half
/// across slots: the old assertion read `on_record_create_success` only, so an
/// auto-install into `on_bootstrap` — the obvious temptation, since a plugin
/// lifecycle hook feels structural — would have slipped through every test in
/// the repository.
#[test]
fn app_new_binds_no_hook_at_all() {
    use ferrobase_plugin_api::HookKind;

    let app = test_app("ferrobase-design-surface-new");

    // Per kind: `is_bound` is the stable ABI view over every `AppHooks` slot,
    // so a slot that fills up during construction is named, not just counted.
    for kind in HookKind::ALL {
        assert!(
            !app.hooks().is_bound(*kind),
            "`App::new` bound {kind:?}. Construction must not install anything: \
             the contract is \"install twice binds twice\", so an automatic \
             install plus the composition root's `install_all()` would bind \
             every handler twice."
        );
    }

    // The same claim through the aggregate: this is what a startup diagnostic
    // would print, and it must be empty.
    assert!(
        app.hooks().bound_kinds().is_empty(),
        "`App::new` must start with an empty `bound_kinds()`: {:?}",
        app.hooks().bound_kinds()
    );
}

/// `install_module` / `install_module_under` really **construct** a `build`
/// declaration, not merely list it in the report.
///
/// `installed_ids` was the only assertion before, and it cannot tell the two
/// apart: the report row is pushed next to the binding, so an entry point that
/// skipped the constructor could still look correct. `BuildProbe`'s
/// thread-local counter is the observable that separates "listed" from "built",
/// and it is reset immediately before each call so a stray construction on this
/// thread from another test cannot make the assertion pass vacuously.
#[test]
fn module_entries_construct_build_declarations_they_report() {
    use ferrobase_api::hook_registry::AppInstallExt;

    // Exact module: `snapshot::build_probe` is BuildProbe's own module, so
    // discovery has exactly one candidate.
    BUILD_PROBE_RUNS.with(|runs| runs.set(0));
    let mut exact = test_app("ferrobase-design-surface-module-build-exact");
    let report = exact.install_module("snapshot::build_probe");
    BUILD_PROBE_RUNS.with(|runs| {
        assert_eq!(
            runs.get(),
            1,
            "`install_module` must call `build = Self::from_app` for BuildProbe; \
             a report row without a constructor call is a silently unbound hook"
        )
    });
    assert!(
        report.installed_ids().contains(&"BuildProbe"),
        "`install_module` must report what it built: {:?}",
        report.installed
    );
    assert!(
        !exact.hooks().on_record_create_success.is_empty(),
        "`install_module` reported BuildProbe but bound nothing"
    );

    // `_under` reaches it as a `::` descendant of `snapshot`, through the same
    // inventory discovery.
    BUILD_PROBE_RUNS.with(|runs| runs.set(0));
    let mut under = test_app("ferrobase-design-surface-module-build-under");
    let report = under.install_module_under("snapshot");
    BUILD_PROBE_RUNS.with(|runs| {
        assert_eq!(
            runs.get(),
            1,
            "`install_module_under` must call `build = Self::from_app` for BuildProbe"
        )
    });
    assert!(
        report.installed_ids().contains(&"BuildProbe"),
        "`install_module_under` must report what it built: {:?}",
        report.installed
    );
    assert!(
        !under.hooks().on_record_create_success.is_empty(),
        "`install_module_under` reported BuildProbe but bound nothing"
    );
}

/// "Only the free `install` skips `build`" is a claim about **all** entry
/// points, so every entry point is run against a `build` declaration.
///
/// The document states the exception in the singular
/// (`05-assembly-and-report.md:77-78`,
/// `02-writing-styles.md:29-32`): `App`'s six methods all go through
/// `install_with_app`, and the hooks-only free function is the only path that
/// cannot host `build`. Nothing checked the six together, so a future
/// hooks-only entry point added to `AppInstallExt` — the exact shape that would
/// silently drop configured handlers, because it compiles and returns a report
/// — would have gone unnoticed. This loop is the checklist that makes such an
/// entry point visible.
#[test]
fn every_entry_point_but_the_free_install_runs_build() {
    use ferrobase_api::hook_registry::AppInstallExt;

    // Function pointers, not closures: each entry point is named and the list
    // is exhaustive by construction. A seventh `AppInstallExt` method has to
    // be added here, which is the reminder the ticket asks for.
    /// One named install entry point, callable with just an app.
    type EntryPoint = (&'static str, fn(&mut App) -> InstallReport);
    let entry_points: [EntryPoint; 6] = [
        ("install_hooks", |app| {
            app.install_hooks(&[&BUILD_PROBE_RECORD_CREATE_SUCCESS_DECL], &Selector::all())
        }),
        ("install_hooks_module", |app| {
            app.install_hooks_module(
                "snapshot::build_probe",
                &[&BUILD_PROBE_RECORD_CREATE_SUCCESS_DECL],
            )
        }),
        ("install_hooks_module_under", |app| {
            app.install_hooks_module_under("snapshot", &[&BUILD_PROBE_RECORD_CREATE_SUCCESS_DECL])
        }),
        ("install_all", |app| app.install_all()),
        ("install_module", |app| {
            app.install_module("snapshot::build_probe")
        }),
        ("install_module_under", |app| {
            app.install_module_under("snapshot")
        }),
    ];

    for (label, install) in entry_points {
        // Reset on this thread only, immediately before the call: the counter
        // is thread-local precisely so a sibling test's `install_all` cannot
        // contribute to this measurement.
        BUILD_PROBE_RUNS.with(|runs| runs.set(0));

        let mut app = test_app("ferrobase-design-surface-entry-points");
        let report = install(&mut app);

        BUILD_PROBE_RUNS.with(|runs| {
            assert_eq!(
                runs.get(),
                1,
                "`{label}` skipped the `build =` constructor. Only the free \
                 function `install(&mut AppHooks, ...)` may skip it; every \
                 entry point holding an `&mut App` must go through \
                 `install_with_app`."
            )
        });
        assert!(
            report.installed_ids().contains(&"BuildProbe"),
            "`{label}` did not report BuildProbe: {:?}",
            report.installed
        );
        assert!(
            !app.hooks().on_record_create_success.is_empty(),
            "`{label}` reported BuildProbe but bound nothing: the report alone \
             is not evidence that the handler is live"
        );
    }
}

/// `installed` follows the **input** declaration order — including
/// `install_all`'s inventory order.
///
/// `05-assembly-and-report.md:85-86` says the report is "按输入声明顺序", with the
/// parenthetical that `install_all`'s input is the linker's inventory order
/// rather than the source order. Before this test only a single-handler report
/// was ever asserted, and a single row cannot tell "input order" from "sorted
/// by slot" or from "linker order by luck". Both halves are checked here, and
/// the explicit half is checked in both directions so an implementation that
/// happened to sort would fail even without knowing the sort key.
#[test]
fn installed_follows_the_input_declaration_order() {
    use ferrobase_api::hook_registry::AppInstallExt;

    // Three declarations with three distinct ids. The stacked probe appears
    // once here — its one-id-two-slots property is asserted elsewhere.
    let forward = [
        &BUILD_PROBE_RECORD_CREATE_SUCCESS_DECL,
        &STATELESS_PROBE_RECORD_CREATE_SUCCESS_DECL,
        &STACKED_PROBE_RECORD_CREATE_SUCCESS_DECL,
    ];
    let mut app = test_app("ferrobase-design-surface-order-forward");
    let report = app.install_hooks(&forward, &Selector::all());
    assert_eq!(
        report.installed_ids(),
        vec!["BuildProbe", "StatelessProbe", "StackedProbe"],
        "the report must follow the `&[&HookDecl]` order it was given"
    );

    // Reversing the input must reverse the report. Without this direction a
    // sorted implementation passes the forward case and only looks wrong in
    // the field.
    let reversed = [forward[2], forward[1], forward[0]];
    let mut app = test_app("ferrobase-design-surface-order-reversed");
    let report = app.install_hooks(&reversed, &Selector::all());
    assert_eq!(
        report.installed_ids(),
        vec!["StackedProbe", "StatelessProbe", "BuildProbe"],
        "reversing the input declarations must reverse `installed`; an order \
         that does not move with the input is not the input order"
    );

    // `install_all` has no slice: its input is the inventory. Recompute the
    // exact list the implementation should walk — inventory order, keeping the
    // declarations that carry a binder — and require the report to reproduce
    // it. This is the documented "inventory 的链接顺序，不是源码顺序".
    let expected: Vec<&'static str> = {
        use ferrobase_api::decl::inventory;
        inventory::iter::<HookDecl>()
            .filter(|decl| decl.build.is_some() || decl.install.is_some())
            .map(|decl| decl.id)
            .collect()
    };
    assert!(
        expected.len() > 1,
        "the inventory is too small for the order check to mean anything: {expected:?}"
    );

    let mut app = test_app("ferrobase-design-surface-order-install-all");
    let report = app.install_all();
    assert_eq!(
        report.installed_ids(),
        expected,
        "`install_all` must report the collected declarations in inventory \
         order, not sorted or grouped"
    );
}

/// The legacy `#[on_record_create]` form, kept in this binary **only** for the
/// cross-inventory guard below.
///
/// `#[hook]` submissions land in `HookDecl`'s inventory; the older attribute
/// submits a `HookRegistration` to a second, independent collector. To observe
/// that the two never cross, each side has to have an entry in this binary —
/// otherwise "`AppInstallExt::install_all` does not bind the old inventory" is
/// vacuously true because there is nothing to bind.
#[ferrobase_api::decl::on_record_create(collection = "snapshot_legacy")]
async fn legacy_registration_probe(event: &mut RecordEvent) -> Result<(), Error> {
    event.next().await
}

/// The two inventories do not cross: `AppInstallExt::install_all` must not bind
/// the older `decl::HookRegistration` entries.
///
/// `hook_registry.rs`'s module doc and `05-assembly-and-report.md:36-41` both
/// say the collectors are separate and "neither implies the other". A binary
/// that mixes both styles must call both installers — a claim that only fails
/// visibly in production, where the legacy handlers would simply never run.
#[test]
fn the_two_inventories_do_not_cross() {
    use ferrobase_api::decl::{self, EventKind, HookRegistration, inventory};
    use ferrobase_api::hook_registry::AppInstallExt;

    // Non-vacuity, side 1: the legacy collector really has a RecordCreate
    // entry in this binary.
    let legacy_present = inventory::iter::<HookRegistration>()
        .any(|registration| registration.event == EventKind::RecordCreate);
    assert!(
        legacy_present,
        "the legacy `#[on_record_create]` probe is not collected, so the rest \
         of this guard would be vacuous"
    );

    // Non-vacuity, side 2: no `#[hook]` declaration claims the slot either.
    // Otherwise `on_record_create` could fill up from the new inventory and an
    // empty slot would no longer be attributable to the legacy one.
    assert!(
        inventory::iter::<HookDecl>().all(|decl| decl.slot != Slot::RecordCreate),
        "a `#[hook]` declaration now targets RecordCreate; move the legacy \
         probe to a slot only the legacy inventory uses, or this guard stops \
         being attributable"
    );

    let mut app = test_app("ferrobase-design-surface-inventories");
    app.install_all();
    assert!(
        app.hooks().on_record_create.is_empty(),
        "`AppInstallExt::install_all` bound the legacy `HookRegistration` \
         inventory. The two collectors are separate: a binary that mixes both \
         styles must call both installers, and the new `install_all` must not \
         silently do the old one's job."
    );

    // The other direction, so the empty slot above is a *separation* and not a
    // dead registration: the legacy entry point still binds its own inventory.
    let mut hooks = AppHooks::default();
    decl::install_all(&mut hooks);
    assert!(
        !hooks.on_record_create.is_empty(),
        "`decl::install_all` must still bind the legacy inventory; if this \
         fails the probe above is dead and the guard proves nothing"
    );
}

/// `02-writing-styles.md:149-152`: the five **record** request slots all carry
/// `RecordRequestEvent`, not `RecordEvent` and not a per-slot event type.
///
/// `hook_slot_coverage.rs` pins the field *names*; this pins the event types.
/// A reader copying the document writes
/// `impl Hook<RecordRequestEvent> for RateLimit`, and this function is the
/// compile-time proof that such an impl is installable on each of the five
/// slots. The auth/confirm request slots deliberately have their own types, so
/// widening one of these five "for consistency" would be the quiet regression.
#[test]
fn record_request_slots_carry_the_record_request_event() {
    fn shape(hooks: &AppHooks) {
        let _: &AsyncHook<RecordRequestEvent> = &hooks.on_record_create_request;
        let _: &AsyncHook<RecordRequestEvent> = &hooks.on_record_update_request;
        let _: &AsyncHook<RecordRequestEvent> = &hooks.on_record_delete_request;
        let _: &AsyncHook<RecordRequestEvent> = &hooks.on_records_list_request;
        let _: &AsyncHook<RecordRequestEvent> = &hooks.on_record_view_request;
    }

    // The check is the signature above; calling it keeps the function from
    // being dead code (and therefore from being deleted as such).
    shape(&AppHooks::default());
}
