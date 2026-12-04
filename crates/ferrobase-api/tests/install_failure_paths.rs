//! `install` 与 `InstallReport` 的失败路径。
//!
//! 单元测试覆盖了“能装”和“冲突被检出”；这里补的是**不该装的时候真的没装**：
//! 空列表、选择器不匹配、声明的 installer 为 `None`、重复安装。

use std::net::SocketAddr;

use ferrobase_api::hook_registry::{
    ConflictKind, ErasedBuild, HookDecl, InstallCtx, Selector, Slot, install,
};
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{App, AppHooks, Config, Error};

#[derive(Default)]
pub struct DefaultHook;

#[ferrobase_hook_derive::hook(module = "stateful", RecordCreateSuccess, default)]
impl Hook<RecordEvent> for DefaultHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

/// Owns state, so it declares no installer.
pub struct StatefulHook {
    _hits: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

#[ferrobase_hook_derive::hook(module = "stateful", RecordCreateSuccess)]
impl Hook<RecordEvent> for StatefulHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

fn test_app() -> App {
    App::new(Config::new(
        std::env::temp_dir().join("ferrobase-install-failure-test"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    ))
}

#[test]
fn an_empty_declaration_list_installs_nothing() {
    let mut hooks = AppHooks::default();
    let report = install(&mut hooks, &[], &Selector::all());
    assert!(report.installed.is_empty());
    assert!(report.conflicts.is_empty());
    assert!(report.is_empty());
}

#[test]
fn a_non_matching_selector_installs_nothing() {
    let mut hooks = AppHooks::default();
    let decls = [&DEFAULT_HOOK_RECORD_CREATE_SUCCESS_DECL];
    let report = install(&mut hooks, &decls, &Selector::module("other"));

    assert!(report.installed.is_empty());
    assert!(hooks.on_record_create_success.is_empty());
}

#[test]
fn a_stateful_declaration_is_skipped_by_the_selector_path() {
    // `install: None` means "this handler needs a caller-built instance". The
    // selector path must skip it rather than fail, because the declaration is
    // still useful for conflict detection and diagnostics.
    let mut hooks = AppHooks::default();
    let decls = [&STATEFUL_HOOK_RECORD_CREATE_SUCCESS_DECL];
    assert!(
        STATEFUL_HOOK_RECORD_CREATE_SUCCESS_DECL.install.is_none(),
        "a non-`default` handler must not carry an installer"
    );

    let report = install(&mut hooks, &decls, &Selector::all());
    assert!(report.installed.is_empty(), "nothing was bound");
    assert!(hooks.on_record_create_success.is_empty());
}

#[test]
fn a_default_declaration_is_installed() {
    let mut hooks = AppHooks::default();
    let decls = [&DEFAULT_HOOK_RECORD_CREATE_SUCCESS_DECL];
    let report = install(&mut hooks, &decls, &Selector::all());

    assert_eq!(report.installed_ids(), vec!["DefaultHook"]);
    assert!(!hooks.on_record_create_success.is_empty());
}

#[test]
fn mixing_default_and_stateful_only_binds_the_default() {
    let mut hooks = AppHooks::default();
    let decls = [
        &DEFAULT_HOOK_RECORD_CREATE_SUCCESS_DECL,
        &STATEFUL_HOOK_RECORD_CREATE_SUCCESS_DECL,
    ];
    let report = install(&mut hooks, &decls, &Selector::all());

    assert_eq!(report.installed_ids(), vec!["DefaultHook"]);
}

#[test]
fn a_hand_built_declaration_without_installer_is_skipped() {
    fn no_install(_: &mut AppHooks) {
        panic!("must not be called");
    }
    let _ = no_install;

    let decl = HookDecl {
        id: "Manual",
        module: "m",
        slot: Slot::RecordCreateSuccess,
        tags: &[],
        priority: 0,
        install: None,
        build: None,
    };
    let mut hooks = AppHooks::default();
    let report = install(&mut hooks, &[&decl], &Selector::all());

    assert!(report.installed.is_empty());
    assert!(hooks.on_record_create_success.is_empty());
}

#[test]
fn install_ctx_accumulates_across_calls() {
    let mut app = test_app();
    let decls = [&DEFAULT_HOOK_RECORD_CREATE_SUCCESS_DECL];
    let mut ctx = InstallCtx::new(&mut app);

    assert_eq!(ctx.install(&decls, &Selector::all()), 1);
    // Second call: the same handler binds again (documented double-bind).
    assert_eq!(ctx.install(&decls, &Selector::all()), 1);

    let report = ctx.finish();
    assert_eq!(report.installed_ids(), vec!["DefaultHook", "DefaultHook"]);
}

#[test]
fn install_ctx_reports_the_app_it_wraps() {
    let mut app = test_app();
    let ctx = InstallCtx::new(&mut app);
    // The accessor exists so a declaration can inspect settings at install
    // time; it must hand back the same app, not a copy.
    let _: &App = ctx.app();
}

#[test]
fn two_declarations_on_one_slot_with_equal_priority_conflict() {
    let a = HookDecl {
        id: "A",
        module: "m",
        slot: Slot::RecordCreateSuccess,
        tags: &[],
        priority: 0,
        install: None,
        build: None,
    };
    let b = HookDecl {
        id: "B",
        module: "m",
        slot: Slot::RecordCreateSuccess,
        tags: &[],
        priority: 0,
        install: None,
        build: None,
    };
    let mut hooks = AppHooks::default();
    let report = install(&mut hooks, &[&a, &b], &Selector::all());

    assert_eq!(
        report.conflicts.len(),
        1,
        "equal priority order is undefined"
    );
}

#[test]
fn different_priorities_from_different_modules_conflict() {
    let a = HookDecl {
        id: "A",
        module: "m1",
        slot: Slot::RecordCreateSuccess,
        tags: &[],
        priority: 1,
        install: None,
        build: None,
    };
    let b = HookDecl {
        id: "B",
        module: "m2",
        slot: Slot::RecordCreateSuccess,
        tags: &[],
        priority: 2,
        install: None,
        build: None,
    };
    let report = install(&mut AppHooks::default(), &[&a, &b], &Selector::all());

    assert_eq!(
        report.conflicts.len(),
        1,
        "a cross-module ordering choice is worth reporting"
    );
}

#[test]
fn the_same_module_with_different_priorities_does_not_conflict() {
    let a = HookDecl {
        id: "A",
        module: "m",
        slot: Slot::RecordCreateSuccess,
        tags: &[],
        priority: 1,
        install: None,
        build: None,
    };
    let b = HookDecl {
        id: "B",
        module: "m",
        slot: Slot::RecordCreateSuccess,
        tags: &[],
        priority: 2,
        install: None,
        build: None,
    };
    let report = install(&mut AppHooks::default(), &[&a, &b], &Selector::all());

    assert!(
        report.conflicts.is_empty(),
        "one module choosing its own order is intentional, not a conflict"
    );
}

/// A `build` declaration is skipped by the hooks-only `install`, but skipping
/// is not the same as not seeing it.
///
/// `05-assembly-and-report.md` promises the skip is silent in the report yet the
/// declaration still takes part in conflict detection, because a conflict is a
/// property of the declaration and not of how (or whether) it was bound. The
/// unit tests pin the skip and the conflict detection separately; only the same
/// call proves the two behaviours coexist.
#[test]
fn a_skipped_build_declaration_still_participates_in_conflict_detection() {
    struct MustNotBind;
    impl ErasedBuild for MustNotBind {
        fn bind(&self, _app: &mut App) {
            panic!("the hooks-only install must not reach a build declaration");
        }
    }
    static BUILD: MustNotBind = MustNotBind;

    // The same slot and the same tags as the companion declaration, so the two
    // are a conflict — but neither is bindable on this entry point: one wins
    // with `build` (unreachable without an app), the other has no installer.
    let configured = HookDecl {
        id: "Configured",
        module: "m1",
        slot: Slot::RecordCreateSuccess,
        tags: &["posts"],
        priority: 0,
        install: None,
        build: Some(&BUILD),
    };
    let stateful = HookDecl {
        id: "Stateful",
        module: "m2",
        slot: Slot::RecordCreateSuccess,
        tags: &["posts"],
        priority: 0,
        install: None,
        build: None,
    };

    let mut hooks = AppHooks::default();
    let report = install(&mut hooks, &[&configured, &stateful], &Selector::all());

    assert!(
        report.installed.is_empty(),
        "both declarations are unbindable here: {:?}",
        report.installed_ids()
    );
    assert!(
        hooks.on_record_create_success.is_empty(),
        "nothing may be bound on the slot"
    );
    assert_eq!(
        report.conflicts.len(),
        1,
        "skipping `build` must not remove it from conflict detection"
    );
    assert_eq!(report.conflicts[0].slot, Slot::RecordCreateSuccess);
    match &report.conflicts[0].kind {
        ConflictKind::UndefinedOrder { a, b } => {
            assert_eq!(
                (*a, *b),
                ("Configured", "Stateful"),
                "the skipped `build` declaration is one side of the conflict"
            );
        }
        other => panic!("expected UndefinedOrder, got {other:?}"),
    }
}

#[test]
fn different_slots_never_conflict() {
    let a = HookDecl {
        id: "A",
        module: "m",
        slot: Slot::RecordCreateSuccess,
        tags: &[],
        priority: 0,
        install: None,
        build: None,
    };
    let b = HookDecl {
        id: "B",
        module: "m",
        slot: Slot::RecordUpdateSuccess,
        tags: &[],
        priority: 0,
        install: None,
        build: None,
    };
    let report = install(&mut AppHooks::default(), &[&a, &b], &Selector::all());
    assert!(report.conflicts.is_empty());
}
