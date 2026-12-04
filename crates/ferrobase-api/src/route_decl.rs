//! Route declarations: the data layer behind `#[route]` / `#[controller]`.
//!
//! A declarative route is a [`RouteEntry`]: the metadata used for conflict
//! detection plus the [`RouteSpec`] that installs it. Both declaration shapes
//! produce entries, so one selector and one installer serve them:
//!
//! ```ignore
//! #[route(module = "ops", GET, "/health")]              // single route
//! #[controller(module = "billing", prefix = "/api/billing")]  // group
//! ```
//!
//! `#[controller]` is deliberately **only a named prefix**: unlike NestJS it
//! creates no instance and holds no `self`. PocketBase registers free functions
//! (`apis/record_crud.go:36`) and reaches the app through `e.App`; Ferrobase's
//! `RouteContext` carries `app()` the same way, so a group needs nothing but a
//! prefix. Shared business state belongs in a plain module function, not in a
//! controller field.
//!
//! # Conflict detection
//!
//! Two declarations can collide before anything runs, so [`RouteReport`] reports
//! both cases:
//!
//! * [`RouteConflict::DuplicatePath`] — same method, same path.
//! * [`RouteConflict::AmbiguousMatch`] — a static segment racing a parameter
//!   segment, which is how `/charges/new` gets swallowed by `/charges/{id}`.

use std::collections::HashSet;

use crate::hook_registry::Selector;
use crate::server::{RouteSpec, ServerBuilder};

/// One declared route.
pub struct RouteEntry {
    /// Grouping name, e.g. `"billing"` or `"billing::refunds"`.
    pub module: &'static str,
    /// Upper-case method for diagnostics, e.g. `"GET"`.
    pub method: String,
    /// Full path, with the controller prefix already joined.
    pub path: String,
    /// Declaration site, e.g. `"BillingRoutes::list"`.
    pub handler: &'static str,
    /// The spec handed to the builder.
    pub spec: RouteSpec,
}

/// A route that was installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredRoute {
    /// Grouping name.
    pub module: &'static str,
    /// Upper-case method.
    pub method: String,
    /// Full path.
    pub path: String,
    /// Declaration site.
    pub handler: &'static str,
}

/// The outcome of one installation run.
#[derive(Clone, Debug, Default)]
pub struct RouteReport {
    /// Installed routes, in declaration order.
    pub registered: Vec<RegisteredRoute>,
    /// Conflicts found among the installed routes.
    pub conflicts: Vec<RouteConflict>,
}

impl RouteReport {
    /// Whether nothing was installed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.registered.is_empty()
    }
}

/// Two routes that can interfere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteConflict {
    /// Same method and same normalised path, declared twice.
    DuplicatePath {
        /// Method both routes share.
        method: String,
        /// Path both routes share.
        path: String,
        /// First declaration.
        first: &'static str,
        /// Second declaration.
        second: &'static str,
    },
    /// A static segment and a parameter segment occupy the same position, so
    /// one of the two can never be reached.
    ///
    /// Which one wins is decided by the router's matcher (axum/matchit prefers
    /// the **static** segment), not by `first`/`second`: those carry declaration
    /// order. The pair is still reported because the loser is silent — the
    /// route installs and simply never matches.
    AmbiguousMatch {
        /// Method both routes share.
        method: String,
        /// The **earlier** declaration's path.
        ///
        /// Declaration order, not role: which one is static depends on the
        /// pair, and `detect_conflicts` reports them in the order it walked
        /// them. Do not read this as "the static route".
        first: String,
        /// The **later** declaration's path.
        second: String,
    },
}

/// Installs every entry `selector` accepts and reports what happened.
///
/// This function itself never rejects: it registers every accepted entry and
/// describes the conflicts it found. Rejection happens later, in
/// [`RouteTable::validate`] via `BuildError::DuplicateRoute`, when two handlers
/// claim one method+path — the router refuses to guess which one wins.
///
/// The early report exists so a caller can *name* the two declarations at
/// startup, with module and handler, instead of receiving a build error that
/// only carries a method and a path. `AmbiguousMatch` especially has no
/// equivalent at build time: `/charges/new` being shadowed by `/charges/{id}`
/// is legal to register and silently wrong at runtime.
///
/// [`RouteTable::validate`]: crate::server::RouteTable
pub fn install_routes(
    builder: &mut ServerBuilder,
    entries: Vec<RouteEntry>,
    selector: &Selector,
) -> RouteReport {
    let accepted: Vec<RouteEntry> = entries
        .into_iter()
        .filter(|entry| selector_matches(selector, entry))
        .collect();

    let conflicts = detect_conflicts(&accepted);

    let mut registered = Vec::with_capacity(accepted.len());
    for entry in accepted {
        registered.push(RegisteredRoute {
            module: entry.module,
            method: entry.method.clone(),
            path: entry.path.clone(),
            handler: entry.handler,
        });
        builder.route_spec(entry.spec);
    }

    RouteReport {
        registered,
        conflicts,
    }
}

/// Whether `selector` accepts `entry`.
///
/// Reuses [`Selector`]'s module/tag/id dimensions by synthesising the matching
/// declaration shape, so hooks and routes share one filter vocabulary.
fn selector_matches(selector: &Selector, entry: &RouteEntry) -> bool {
    // `Selector` filters `HookDecl`s; a route has no slot, tags or id, so only
    // the module dimension can apply. Matching on a synthetic declaration keeps
    // the module semantics (`Exact` vs `Under`, `::` boundary) in one place.
    let decl = crate::hook_registry::HookDecl {
        id: entry.handler,
        module: entry.module,
        slot: crate::hook_registry::Slot::Bootstrap,
        tags: &[],
        priority: 0,
        install: None,
        build: None,
    };
    // A selector that constrains slot/tag/id cannot match a route, because a
    // route carries none of them; only module-only selectors apply.
    selector.matches(&decl) && selector_is_module_only(selector)
}

/// Whether `selector` only constrains the module dimension.
///
/// Routes have no slot, tag or id, so a selector that sets any of those can
/// never match one. Checking explicitly is clearer than silently ignoring the
/// extra dimensions.
fn selector_is_module_only(selector: &Selector) -> bool {
    !selector.constrains_non_module_dimensions()
}

/// Normalises a path for comparison.
///
/// Trailing slashes are dropped except for the root, so `/api/ping/` and
/// `/api/ping` are the same route. Private: it is how conflict detection
/// compares paths, not part of the assembly API.
#[must_use]
fn normalise(path: &str) -> String {
    if path == "/" || path.is_empty() {
        return "/".to_owned();
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Whether a path segment is a parameter (`{id}` or `{*rest}`).
///
/// `:id` / `*rest` are deliberately **not** parameters: `parse_path` rejects
/// them as a build error (see `server::route::parse_segment`). They are also a
/// trap for a reader used to other routers.
fn is_parameter(segment: &str) -> bool {
    // Only `{name}` / `{*rest}` are parameters. Accepting `:id` here made the
    // conflict detector report an `AmbiguousMatch` for `/charges/new` versus
    // `/charges/:id` — but the router treats `:id` as a literal (and now rejects
    // it outright in `parse_segment`), so there was nothing to be ambiguous with.
    segment.starts_with('{') && segment.ends_with('}')
}

/// Finds pairs of accepted routes that interfere.
fn detect_conflicts(accepted: &[RouteEntry]) -> Vec<RouteConflict> {
    let mut conflicts = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    for (index, entry) in accepted.iter().enumerate() {
        let path = normalise(&entry.path);
        if !seen.insert((entry.method.clone(), path.clone())) {
            let first = accepted[..index]
                .iter()
                .find(|earlier| earlier.method == entry.method && normalise(&earlier.path) == path)
                .map_or("", |earlier| earlier.handler);
            conflicts.push(RouteConflict::DuplicatePath {
                method: entry.method.clone(),
                path,
                first,
                second: entry.handler,
            });
            continue;
        }

        for earlier in &accepted[..index] {
            if earlier.method != entry.method {
                continue;
            }
            let earlier_path = normalise(&earlier.path);
            if earlier_path == path {
                continue;
            }
            if segments_are_ambiguous(&earlier_path, &path) {
                conflicts.push(RouteConflict::AmbiguousMatch {
                    method: entry.method.clone(),
                    first: earlier_path,
                    second: path.clone(),
                });
            }
        }
    }
    conflicts
}

/// Whether `a` and `b` differ only where one side is static and the other is a
/// parameter — the shape where one route shadows the other.
fn segments_are_ambiguous(a: &str, b: &str) -> bool {
    let left: Vec<&str> = a.split('/').filter(|part| !part.is_empty()).collect();
    let right: Vec<&str> = b.split('/').filter(|part| !part.is_empty()).collect();
    if left.len() != right.len() {
        return false;
    }

    let mut differs_at = None;
    for (index, (lhs, rhs)) in left.iter().zip(right.iter()).enumerate() {
        if lhs == rhs {
            continue;
        }
        // Two parameters (`{id}` vs `{name}`) are not ambiguous: both match the
        // same set of requests. Path names are part of the build validation
        // (`BuildError::WildcardNameMismatch`), not a runtime tie-break, so
        // "later wins" is not what happens — the table simply fails to build if
        // the names disagree.
        if is_parameter(lhs) && is_parameter(rhs) {
            return false;
        }
        if !is_parameter(lhs) && !is_parameter(rhs) {
            return false;
        }
        if differs_at.is_some() {
            return false;
        }
        differs_at = Some(index);
    }
    differs_at.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds an entry without needing an installable spec.
    fn entry(module: &'static str, method: &str, path: &str, handler: &'static str) -> RouteEntry {
        RouteEntry {
            module,
            method: method.to_owned(),
            path: path.to_owned(),
            handler,
            spec: RouteSpec::get(path, || async { "" }),
        }
    }

    #[test]
    fn normalise_drops_trailing_slash_but_keeps_root() {
        assert_eq!(normalise("/api/ping/"), "/api/ping");
        assert_eq!(normalise("/api/ping"), "/api/ping");
        assert_eq!(normalise("/"), "/");
        assert_eq!(normalise(""), "/");
    }

    #[test]
    fn duplicate_path_is_reported() {
        let entries = vec![
            entry("a", "GET", "/x", "first"),
            entry("b", "GET", "/x/", "second"),
        ];
        let conflicts = detect_conflicts(&entries);
        assert_eq!(conflicts.len(), 1);
        match &conflicts[0] {
            RouteConflict::DuplicatePath { first, second, .. } => {
                assert_eq!(*first, "first");
                assert_eq!(*second, "second");
            }
            other => panic!("expected DuplicatePath, got {other:?}"),
        }
    }

    // The `AmbiguousMatch` matrix, pinned row by row. The doc promise
    // (`docs/hooks/parts/07-routes-and-api.md`, "冲突检测") is "判定比重叠窄":
    // same method, same segment count, and exactly one position where one route
    // is static and the other is a parameter. Every other shape stays silent —
    // a report that fires on genuinely distinct routes is noise the embedder
    // learns to ignore, which is worse than no report.
    //
    // | different method, same path             | not a conflict   |
    // | same method, different segment count    | not a conflict   |
    // | same method, exactly one static/param   | `AmbiguousMatch` |
    // | same method, two static/param positions | not a conflict   |
    // | same method, two parameters             | not a conflict   |
    //
    // `DuplicatePath` (same method + same normalised path) is the orthogonal
    // check and is pinned separately by `duplicate_path_is_reported` below.
    #[test]
    fn same_path_different_method_is_not_a_conflict() {
        // Different methods never compete: handlers are stored per method and
        // both conflict checks key on a matching method first. `GET /x` +
        // `POST /x` is the normal REST pair, not a duplicate.
        let entries = vec![
            entry("a", "GET", "/x", "read"),
            entry("a", "POST", "/x", "write"),
        ];
        assert!(detect_conflicts(&entries).is_empty());
    }

    #[test]
    fn static_against_parameter_is_ambiguous() {
        // The one shape that is a conflict: same method, same segment count,
        // and exactly one position where the static `new` races the parameter
        // `{id}`. The matcher prefers the static branch, so `/charges/{id}`
        // can never see the literal `new` — that is the accident being
        // reported.
        let entries = vec![
            entry("a", "GET", "/charges/new", "new_form"),
            entry("a", "GET", "/charges/{id}", "show"),
        ];
        let conflicts = detect_conflicts(&entries);
        assert_eq!(conflicts.len(), 1);
        assert!(matches!(conflicts[0], RouteConflict::AmbiguousMatch { .. }));
    }

    #[test]
    fn static_parameter_misalignment_is_order_independent() {
        // Same matrix row with the declarations reversed. The conflict is a
        // property of the two route shapes (one static, one parameter at one
        // position), not of registration order: matchit's static preference
        // applies whichever handler was installed first, so the report must
        // fire in both orders.
        let entries = vec![
            entry("a", "GET", "/charges/{id}", "show"),
            entry("a", "GET", "/charges/new", "new_form"),
        ];
        let conflicts = detect_conflicts(&entries);
        assert_eq!(conflicts.len(), 1);
        assert!(matches!(conflicts[0], RouteConflict::AmbiguousMatch { .. }));
    }

    #[test]
    fn two_parameters_are_not_ambiguous() {
        // Two parameters at the same position match the same set of requests:
        // neither shadows the other, so this is not `AmbiguousMatch`. The names
        // are not a runtime tie-break — `insert_trie` rejects differing names
        // with `BuildError::WildcardNameMismatch`, a separate build check.
        let entries = vec![
            entry("a", "GET", "/charges/{id}", "show"),
            entry("a", "GET", "/charges/{name}", "by_name"),
        ];
        assert!(detect_conflicts(&entries).is_empty());
    }

    #[test]
    fn different_static_segments_are_not_ambiguous() {
        // Both routes already differ at the first position, and both sides are
        // static (`a` vs `b`). Two literals are two distinct shapes, so the
        // detector stops there — it never reaches the `new` vs `{id}` position,
        // which would otherwise look like a single misalignment.
        let entries = vec![
            entry("a", "GET", "/a/new", "a_new"),
            entry("b", "GET", "/b/{id}", "b_show"),
        ];
        assert!(detect_conflicts(&entries).is_empty());
    }

    #[test]
    fn different_segment_counts_are_not_ambiguous() {
        // A longer path is a refinement, not a race: `/charges/{id}/history`
        // lives below `/charges/{id}` in the trie, so both stay reachable. The
        // segment count is compared before any position, and a mismatch ends
        // the check without looking at the shared prefix.
        let entries = vec![
            entry("a", "GET", "/charges/{id}", "show"),
            entry("a", "GET", "/charges/{id}/history", "history"),
        ];
        assert!(detect_conflicts(&entries).is_empty());
    }

    #[test]
    fn colon_style_parameter_is_not_a_parameter() {
        // `:id` is not this router's syntax: `parse_segment` rejects it, and
        // `axum` 0.8 panics on it inside `route_service`. Treating it as a
        // parameter here used to invent an `AmbiguousMatch` against
        // `/charges/new` for a route that can never be built.
        let entries = vec![
            entry("a", "GET", "/charges/new", "new_form"),
            entry("a", "GET", "/charges/:id", "show"),
        ];
        assert_eq!(
            detect_conflicts(&entries).len(),
            0,
            "a path the router rejects is not a conflicting route"
        );
    }

    #[test]
    fn two_differing_positions_are_not_ambiguous() {
        // The doc's own negative example (`/a/{x}/c` vs `/{y}/b/c`): two
        // independent static/parameter misalignments. Neither route shadows the
        // other as a whole, so this is two distinct shapes, not one collision —
        // only the *exactly one* misalignment shape is reported.
        let entries = vec![
            entry("a", "GET", "/a/{x}/c", "one"),
            entry("a", "GET", "/{y}/b/c", "two"),
        ];
        assert!(detect_conflicts(&entries).is_empty());
    }

    #[test]
    fn module_only_selector_matches_and_restricted_does_not() {
        let only = Selector::module("billing");
        assert!(selector_is_module_only(&only));

        let with_tag = Selector::tag("posts");
        assert!(!selector_is_module_only(&with_tag));
        assert!(!selector_is_module_only(&Selector::slot(
            crate::hook_registry::Slot::Bootstrap
        )));
        assert!(!selector_is_module_only(&Selector::id("x")));
    }
}
