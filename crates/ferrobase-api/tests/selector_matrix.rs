//! `Selector` 的每一维匹配与不匹配，逐条钉死。
//!
//! 单元测试在 `hook_registry.rs` 里已经覆盖了主要组合；这个文件补的是
//! **失败路径**：每个维度都要证明它真的会排除，而不只是证明它会接受。
//! 一个只会接受的选择器等于 `all()`，那是最容易漏的 bug。

use ferrobase_api::hook_registry::{HookDecl, Selector, Slot};

fn decl(
    module: &'static str,
    id: &'static str,
    slot: Slot,
    tags: &'static [&'static str],
) -> HookDecl {
    HookDecl {
        id,
        module,
        slot,
        tags,
        priority: 0,
        install: None,
        build: None,
    }
}

const BASE: Slot = Slot::RecordCreateSuccess;

#[test]
fn all_matches_everything_and_none_matches_nothing() {
    let wanted = decl("audit", "H", BASE, &[]);
    assert!(Selector::all().matches(&wanted));
    assert!(!Selector::none().matches(&wanted));
}

#[test]
fn module_is_exact_not_a_prefix() {
    let selector = Selector::module("audit");
    assert!(selector.matches(&decl("audit", "H", BASE, &[])));
    // The whole point of `module_under` existing is that `module` does not do
    // this — if it did, subset install would be indistinguishable from exact.
    assert!(!selector.matches(&decl("audit::smtp", "H", BASE, &[])));
    assert!(!selector.matches(&decl("auditx", "H", BASE, &[])));
}

#[test]
fn module_under_respects_the_separator_boundary() {
    let selector = Selector::module_under("audit");
    assert!(selector.matches(&decl("audit", "H", BASE, &[])));
    assert!(selector.matches(&decl("audit::smtp", "H", BASE, &[])));
    assert!(selector.matches(&decl("audit::smtp::greylist", "H", BASE, &[])));
    // `auditx` shares a string prefix but is a different module.
    assert!(!selector.matches(&decl("auditx", "H", BASE, &[])));
    assert!(!selector.matches(&decl("audit_x", "H", BASE, &[])));
}

#[test]
fn id_rejects_every_other_id() {
    let selector = Selector::id("Wanted");
    assert!(selector.matches(&decl("m", "Wanted", BASE, &[])));
    assert!(!selector.matches(&decl("m", "Other", BASE, &[])));
}

#[test]
fn slot_rejects_every_other_slot() {
    let selector = Selector::slot(Slot::RecordCreateSuccess);
    assert!(selector.matches(&decl("m", "H", Slot::RecordCreateSuccess, &[])));
    assert!(!selector.matches(&decl("m", "H", Slot::RecordCreate, &[])));
}

#[test]
fn tag_rejects_declarations_without_it() {
    let selector = Selector::tag("posts");
    assert!(selector.matches(&decl("m", "H", BASE, &["posts"])));
    assert!(selector.matches(&decl("m", "H", BASE, &["posts", "docs"])));
    assert!(!selector.matches(&decl("m", "H", BASE, &["docs"])));
    // A declaration with no tags at all can satisfy no tag selector.
    assert!(!selector.matches(&decl("m", "H", BASE, &[])));
}

#[test]
fn two_dimensions_are_conjunctive() {
    let selector = Selector::module("audit").and(Selector::tag("posts"));
    assert!(selector.matches(&decl("audit", "H", BASE, &["posts"])));
    assert!(!selector.matches(&decl("audit", "H", BASE, &["docs"])));
    assert!(!selector.matches(&decl("other", "H", BASE, &["posts"])));
}

#[test]
fn one_dimension_holding_two_values_is_a_disjunction() {
    let selector = Selector::module("audit").or_module("billing");
    assert!(selector.matches(&decl("audit", "H", BASE, &[])));
    assert!(selector.matches(&decl("billing", "H", BASE, &[])));
    assert!(!selector.matches(&decl("ops", "H", BASE, &[])));
}

#[test]
fn constrains_non_module_dimensions_reports_what_routes_can_use() {
    // Routes carry no slot, tag or id, so the route installer refuses a
    // selector that sets one instead of silently ignoring it.
    assert!(!Selector::all().constrains_non_module_dimensions());
    assert!(!Selector::module("a").constrains_non_module_dimensions());
    assert!(Selector::id("H").constrains_non_module_dimensions());
    assert!(Selector::slot(BASE).constrains_non_module_dimensions());
    assert!(Selector::tag("posts").constrains_non_module_dimensions());
}

#[test]
fn and_against_all_changes_nothing() {
    let wanted = decl("audit", "H", BASE, &["posts"]);
    let selector = Selector::module("audit").and(Selector::all());
    assert!(selector.matches(&wanted));
    assert!(!selector.matches(&decl("other", "H", BASE, &["posts"])));
}

#[test]
fn none_poisoned_by_and_matches_nothing() {
    // `none()` is the identity of `or` and annihilates `and`; it is not a
    // generic "empty seed" (an empty dimension would close that dimension
    // instead of opening it).
    let wanted = decl("audit", "H", BASE, &[]);
    assert!(!Selector::none().and(Selector::all()).matches(&wanted));
    assert!(
        Selector::none()
            .or(Selector::module("audit"))
            .matches(&wanted),
        "`none()` must be the identity of `or`"
    );
}
