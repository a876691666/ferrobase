//! Built-in route manifest.
//!
//! The legacy router ([`crate::router`]) registers its built-in endpoints by
//! calling `axum::Router::route` directly. Until that construction is driven by
//! data, this module records the same list as data so:
//!
//! * [`crate::server::ServerBuilder`] can reserve the built-in paths before
//!   merging embedder routes (no silent shadowing, no axum conflict panic),
//! * tests and tooling can inspect the API surface,
//! * the eventual "manifest-driven core router" refactor has an up-to-date
//!   inventory.
//!
//! All built-in endpoints are mounted with `any(...)` dispatchers, so the
//! manifest deliberately records [`MethodSet::ANY`]. Method/auth differences
//! are handled inside each dispatcher, exactly as in PocketBase's router where
//! route handlers switch on the HTTP method. The dashboard router
//! (`/_`, `/_/*`) lives in `ferrobase-ui` and is not part of this API manifest.
//! The catch-all static/public handler is an axum fallback, not a route, and is
//! documented by [`crate::router::router`].

use crate::server::route::{MethodSet, RouteAuth, RouteTable};

/// One built-in route entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinRoute {
    /// Mounted methods. Built-in endpoints use `any(...)` in P0.
    pub methods: MethodSet,
    /// Full route path (axum syntax).
    pub path: &'static str,
    /// Route-level auth policy. Built-in auth lives in the dispatcher.
    pub auth: RouteAuth,
    /// Rust handler/dispatcher name, for diagnostics and documentation.
    pub handler: &'static str,
}

/// Built-in API routes registered by [`crate::router::router`], in registration
/// order.
pub const BUILTIN_ROUTES: &[BuiltinRoute] = &[
    builtin("/api/health", "health_dispatch"),
    builtin("/api/realtime", "realtime::dispatch"),
    builtin("/api/oauth2-redirect", "oauth2_api::redirect"),
    builtin("/api/settings", "settings_api::dispatch"),
    builtin("/api/settings/test/email", "settings_test::test_email"),
    builtin("/api/settings/test/s3", "settings_test::test_s3"),
    builtin(
        "/api/settings/apple/generate-client-secret",
        "apple_secret::generate_client_secret",
    ),
    builtin("/api/collections", "collections::root"),
    builtin("/api/collections/import", "collections::import"),
    builtin(
        "/api/collections/meta/dry-run-view",
        "collections::dry_run_view",
    ),
    builtin(
        "/api/collections/{collection}/truncate",
        "collections::truncate",
    ),
    builtin(
        "/api/collections/meta/oauth2-providers",
        "collections::oauth2_providers",
    ),
    builtin("/api/collections/meta/scaffolds", "collections::scaffolds"),
    builtin("/api/collections/{collection}", "collections::item"),
    builtin("/api/crons", "ops_api::crons"),
    builtin("/api/crons/{id}", "ops_api::cron_run"),
    builtin("/api/backups", "ops_api::backups"),
    builtin("/api/backups/upload", "ops_api::backup_upload"),
    builtin("/api/backups/{key}", "ops_api::backup_item"),
    builtin("/api/backups/{key}/restore", "ops_api::backup_restore"),
    builtin("/api/logs", "logs_api::root"),
    builtin("/api/logs/stats", "logs_api::root"),
    builtin("/api/logs/{id}", "logs_api::item"),
    builtin("/api/sql", "sql_api::dispatch"),
    builtin("/api/files/token", "files::token"),
    builtin(
        "/api/files/{collection}/{record}/{filename}",
        "files::serve",
    ),
    builtin(
        "/api/collections/{collection}/impersonate/{id}",
        "auth_api::impersonate",
    ),
    builtin(
        "/api/collections/{collection}/auth-methods",
        "auth_api::methods",
    ),
    builtin(
        "/api/collections/{collection}/auth-with-password",
        "auth_api::with_password",
    ),
    builtin(
        "/api/collections/{collection}/auth-with-oauth2",
        "oauth2_api::with_oauth2",
    ),
    builtin(
        "/api/collections/{collection}/request-otp",
        "otp_api::request_otp",
    ),
    builtin(
        "/api/collections/{collection}/auth-with-otp",
        "otp_api::with_otp",
    ),
    builtin(
        "/api/collections/{collection}/auth-refresh",
        "auth_api::refresh",
    ),
    builtin(
        "/api/collections/{collection}/request-verification",
        "email_api::request_verification",
    ),
    builtin(
        "/api/collections/{collection}/confirm-verification",
        "email_api::confirm_verification",
    ),
    builtin(
        "/api/collections/{collection}/request-password-reset",
        "email_api::request_password_reset",
    ),
    builtin(
        "/api/collections/{collection}/confirm-password-reset",
        "email_api::confirm_password_reset",
    ),
    builtin(
        "/api/collections/{collection}/request-email-change",
        "email_api::request_email_change",
    ),
    builtin(
        "/api/collections/{collection}/confirm-email-change",
        "email_api::confirm_email_change",
    ),
    builtin("/api/collections/{collection}/records", "records::root"),
    builtin(
        "/api/collections/{collection}/records/{id}",
        "records::item",
    ),
    builtin("/api/batch", "batch::dispatch"),
];

const fn builtin(path: &'static str, handler: &'static str) -> BuiltinRoute {
    BuiltinRoute {
        methods: MethodSet::ANY,
        path,
        auth: RouteAuth::None,
        handler,
    }
}

/// One entry in a [`RouteManifest`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteManifestEntry {
    /// Registered methods.
    pub methods: MethodSet,
    /// Full route path.
    pub path: String,
    /// Route-level auth policy.
    pub auth: RouteAuth,
    /// Optional custom name.
    pub name: Option<String>,
    /// Whether this entry comes from the built-in API surface.
    pub builtin: bool,
}

/// Inspectable route inventory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RouteManifest {
    entries: Vec<RouteManifestEntry>,
}

impl RouteManifest {
    /// Empty manifest.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Manifest containing every built-in API route.
    #[must_use]
    pub fn builtin() -> Self {
        Self {
            entries: BUILTIN_ROUTES
                .iter()
                .map(|route| RouteManifestEntry {
                    methods: route.methods,
                    path: route.path.to_owned(),
                    auth: route.auth,
                    name: Some(route.handler.to_owned()),
                    builtin: true,
                })
                .collect(),
        }
    }

    /// Manifest for the routes registered in `table`.
    #[must_use]
    pub fn from_table(table: &RouteTable) -> Self {
        Self {
            entries: table
                .manifest_entries()
                .map(|(path, methods, auth, name)| RouteManifestEntry {
                    methods,
                    path: path.to_owned(),
                    auth,
                    name: name.map(str::to_owned),
                    builtin: false,
                })
                .collect(),
        }
    }

    /// All entries in registration order.
    #[must_use]
    pub fn entries(&self) -> &[RouteManifestEntry] {
        &self.entries
    }

    /// Number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no route is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Appends another manifest's entries.
    pub fn extend(&mut self, other: Self) {
        self.entries.extend(other.entries);
    }

    /// Finds an entry by exact path and method, if present.
    #[must_use]
    pub fn find(&self, method: &axum::http::Method, path: &str) -> Option<&RouteManifestEntry> {
        self.entries
            .iter()
            .find(|entry| entry.path == path && entry.methods.contains(method))
    }
}

/// Iterator over the exact built-in paths, used to seed reservations.
pub fn builtin_reserved_paths() -> impl Iterator<Item = &'static str> {
    BUILTIN_ROUTES.iter().map(|route| route.path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_manifest_is_non_empty_and_unique() {
        assert_eq!(BUILTIN_ROUTES.len(), 42);
        let mut paths: Vec<&str> = BUILTIN_ROUTES.iter().map(|route| route.path).collect();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!(paths.len(), BUILTIN_ROUTES.len());
    }

    #[test]
    fn builtin_manifest_entries_are_marked_builtin() {
        let manifest = RouteManifest::builtin();
        assert_eq!(manifest.len(), BUILTIN_ROUTES.len());
        assert!(manifest.entries().iter().all(|entry| entry.builtin));
        assert!(
            manifest
                .find(&axum::http::Method::GET, "/api/health")
                .is_some()
        );
    }
}
