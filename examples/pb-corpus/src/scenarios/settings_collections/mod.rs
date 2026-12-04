//! settings-collections scenarios: PocketBase's settings and collection hooks.
//!
//! PocketBase exposes two hook families here and the corpus exercises both:
//!
//! * **Settings request hooks** — `OnSettingsListRequest`,
//!   `OnSettingsUpdateRequest` (plus the older `OnSettingsBeforeUpdateRequest` /
//!   `OnSettingsAfterUpdateRequest` pair, mapped forward) and
//!   `OnSettingsReload`, the after-save signal a plugin uses to refresh its own
//!   copy of the snapshot.
//! * **Collection request / lifecycle hooks** — `OnCollectionsListRequest`,
//!   `OnCollectionsImportRequest`, `OnCollectionCreate/Update/DeleteRequest`
//!   (the guardrails every admin extension adds), `OnCollectionCreate/Update
//!   Execute` (the write-back stage) and the three
//!   `OnCollectionAfter*Success` slots.
//!
//! Every endpoint in this family is superuser-only, so the harness seeds one
//! `_superusers` row and logs in through the real
//! `POST /api/collections/_superusers/auth-with-password` route, exactly like
//! the admin UI: the scenarios authenticate with the token the server issued,
//! not with a hand-fabricated JWT. The row is inserted directly because creating
//! the *first* superuser is a CLI/bootstrap operation (PocketBase's own tests do
//! the same); the password hash is a bcrypt `$2a$`/cost-10 value, the format
//! PocketBase stores and verifies.
//!
//! Helpers live here; each scenario is its own file named after the manifest
//! `id` (`set-001.rs`), which is what `tests/corpus_meta.rs` matches.

use std::sync::{Arc, Mutex};

use ferrobase_core::{App, AppHooks};
use ferrobase_testkit::{Reply, TestApp};
use http::header::AUTHORIZATION;
use http::{HeaderMap, HeaderValue, Method};
use serde_json::Value;

use crate::{boot_with, boot_with_app};

/// Id of the seeded superuser (`_superusers.id`).
const SUPERUSER_ID: &str = "corpus_superuser";
/// Login identity of the seeded superuser.
const SUPERUSER_EMAIL: &str = "corpus-admin@example.com";
/// Plain-text password the harness logs in with.
const SUPERUSER_PASSWORD: &str = "corpus-password-123";
/// `bcrypt(SUPERUSER_PASSWORD)`, cost 10, `$2a$` prefix — the Go-compatible
/// format PocketBase writes. Generated with `htpasswd -bnBC 10 '' <password>`.
const SUPERUSER_HASH: &str = "$2a$10$5XCHCqG8AByGvpoD35C2GeFXoLLC2fl64frsNkG6eeaG6mXy85/Xa";

/// A booted app plus the superuser token it issued.
pub(crate) struct Corpus {
    /// The bootstrapped application.
    pub(crate) app: TestApp,
    /// `Authorization` token returned by the login route.
    token: String,
}

impl Corpus {
    /// Boots the app with `setup` bound before bootstrap (like a `main.go`
    /// registration) and authenticates the seeded superuser.
    pub(crate) async fn boot(setup: impl FnOnce(&mut AppHooks) + 'static) -> Self {
        let app = boot_with(setup).await;
        seed_superuser(&app).await;
        let token = login(&app).await;
        Self { app, token }
    }

    /// Like [`Corpus::boot`], but the setup step receives the whole app.
    ///
    /// Declarative installation (`AppInstallExt::install_hooks`) needs
    /// `&mut App`, and a stateful declaration is bound through its generated
    /// `*_with_instance` function — neither is reachable from the bare
    /// `&mut AppHooks` that [`Corpus::boot`] hands out.
    pub(crate) async fn boot_app(setup: impl FnOnce(&mut App) + 'static) -> Self {
        let app = boot_with_app(setup).await;
        seed_superuser(&app).await;
        let token = login(&app).await;
        Self { app, token }
    }

    /// The superuser token the real login route issued.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// Sends an authenticated `GET`.
    pub(crate) async fn get(&self, path: &str) -> Reply {
        self.send(Method::GET, path, None).await
    }

    /// Sends an authenticated JSON `POST`.
    pub(crate) async fn post(&self, path: &str, body: Value) -> Reply {
        self.send(Method::POST, path, Some(body)).await
    }

    /// Sends an authenticated JSON `PATCH`.
    pub(crate) async fn patch(&self, path: &str, body: Value) -> Reply {
        self.send(Method::PATCH, path, Some(body)).await
    }

    /// Sends an authenticated `DELETE`.
    pub(crate) async fn delete(&self, path: &str) -> Reply {
        self.send(Method::DELETE, path, None).await
    }

    /// Sends an authenticated JSON `PUT`.
    pub(crate) async fn put(&self, path: &str, body: Value) -> Reply {
        self.send(Method::PUT, path, Some(body)).await
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> Reply {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&self.token).expect("the login token is a valid header value"),
        );
        self.app.oneshot(method, path, body, headers).await
    }
}

/// One entry recorded by a hook handler.
pub(crate) type Log<T> = Arc<Mutex<Vec<T>>>;

/// Takes a snapshot of everything a hook handler recorded.
pub(crate) fn take<T: Clone>(log: &Log<T>) -> Vec<T> {
    log.lock().expect("hook log").clone()
}

/// Seeds the single superuser the scenarios log in as.
///
/// PocketBase's own tests insert the row directly; the first superuser normally
/// comes from `pocketbase superuser create`, which is a CLI command the corpus
/// harness cannot shell out to. Every later step goes through the API.
async fn seed_superuser(app: &TestApp) {
    app.app()
        .db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES (?1, ?2, 'corpus_token_key_00000000000000000000000000', ?3, 0, 1,
                         '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                [SUPERUSER_ID, SUPERUSER_HASH, SUPERUSER_EMAIL],
            )
            .map(|_| ())
        })
        .await
        .expect("seed the corpus superuser");
}

/// Logs the seeded superuser in and returns the issued token.
async fn login(app: &TestApp) -> String {
    let reply = crate::post_json(
        app,
        "/api/collections/_superusers/auth-with-password",
        serde_json::json!({
            "identity": SUPERUSER_EMAIL,
            "password": SUPERUSER_PASSWORD,
        }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "the seeded superuser must be able to log in: {}",
        reply.text()
    );
    let token = reply.json()["token"]
        .as_str()
        .expect("the login response carries a token")
        .to_owned();
    assert!(!token.is_empty(), "the login token must not be empty");
    token
}

/// Reads one persisted collection through the API (superuser view).
pub(crate) async fn read_collection(corpus: &Corpus, name: &str) -> Value {
    let reply = corpus.get(&format!("/api/collections/{name}")).await;
    assert_eq!(
        reply.status,
        200,
        "read collection {name}: {}",
        reply.text()
    );
    reply.json()
}

#[path = "set-001.rs"]
mod set_001;
#[path = "set-002.rs"]
mod set_002;
#[path = "set-003.rs"]
mod set_003;
#[path = "set-004.rs"]
mod set_004;
#[path = "set-005.rs"]
mod set_005;
#[path = "set-007.rs"]
mod set_007;
#[path = "set-008.rs"]
mod set_008;
#[path = "set-009.rs"]
mod set_009;
#[path = "set-010.rs"]
mod set_010;
#[path = "set-012.rs"]
mod set_012;
#[path = "set-013.rs"]
mod set_013;

// Settings / logs / backups spec scenarios (issue 13a). Each file carries the
// manifest id in its header; helpers shared by the group live in
// `spec_settings_support.rs`.
// Implemented-API scenarios (`spec_api_` prefix): rows whose Ferrobase API
// landed after the original corpus pass.
#[path = "spec_api_set_006.rs"]
pub mod spec_api_set_006;
#[path = "spec_api_set_011.rs"]
pub mod spec_api_set_011;

#[path = "spec_settings_support.rs"]
mod spec_settings_support;

#[path = "spec_settings_001.rs"]
mod spec_settings_001;
#[path = "spec_settings_002.rs"]
mod spec_settings_002;
#[path = "spec_settings_003.rs"]
mod spec_settings_003;
#[path = "spec_settings_004.rs"]
mod spec_settings_004;
#[path = "spec_settings_005.rs"]
mod spec_settings_005;
#[path = "spec_settings_006.rs"]
mod spec_settings_006;
#[path = "spec_settings_007.rs"]
mod spec_settings_007;
#[path = "spec_settings_008.rs"]
mod spec_settings_008;
#[path = "spec_settings_009.rs"]
mod spec_settings_009;
#[path = "spec_settings_010.rs"]
mod spec_settings_010;

#[path = "spec_logs_001.rs"]
mod spec_logs_001;
#[path = "spec_logs_002.rs"]
mod spec_logs_002;
#[path = "spec_logs_003.rs"]
mod spec_logs_003;
#[path = "spec_logs_004.rs"]
mod spec_logs_004;

#[path = "spec_backups_001.rs"]
mod spec_backups_001;

// Settings / backups spec scenarios (issue 13b). The 13a files above cover the
// `spec-platform-*` rows; these cover the base `spec-settings-*` /
// `spec-backup-*` rows and the collections rows.
#[path = "spec_settings_base_001.rs"]
mod spec_settings_base_001;
#[path = "spec_settings_base_002.rs"]
mod spec_settings_base_002;
#[path = "spec_settings_base_003.rs"]
mod spec_settings_base_003;
#[path = "spec_settings_base_004.rs"]
mod spec_settings_base_004;

#[path = "spec_backup_base_001.rs"]
mod spec_backup_base_001;
#[path = "spec_backup_base_002.rs"]
mod spec_backup_base_002;

#[path = "spec_collections_support.rs"]
mod spec_collections_support;

#[path = "spec_backups_002.rs"]
mod spec_backups_002;
#[path = "spec_backups_003.rs"]
mod spec_backups_003;
#[path = "spec_backups_004.rs"]
mod spec_backups_004;
#[path = "spec_backups_005.rs"]
mod spec_backups_005;
#[path = "spec_backups_006.rs"]
mod spec_backups_006;
#[path = "spec_collections_001.rs"]
mod spec_collections_001;
#[path = "spec_collections_002.rs"]
mod spec_collections_002;
#[path = "spec_collections_003.rs"]
mod spec_collections_003;
#[path = "spec_collections_004.rs"]
mod spec_collections_004;
#[path = "spec_collections_005.rs"]
mod spec_collections_005;
#[path = "spec_collections_006.rs"]
mod spec_collections_006;
#[path = "spec_collections_007.rs"]
mod spec_collections_007;
#[path = "spec_collections_008.rs"]
mod spec_collections_008;
#[path = "spec_collections_009.rs"]
mod spec_collections_009;
#[path = "spec_collections_010.rs"]
mod spec_collections_010;
#[path = "spec_collections_011.rs"]
mod spec_collections_011;
#[path = "spec_collections_012.rs"]
mod spec_collections_012;
#[path = "spec_collections_013.rs"]
mod spec_collections_013;
#[path = "spec_collections_014.rs"]
mod spec_collections_014;
#[path = "spec_collections_015.rs"]
mod spec_collections_015;
#[path = "spec_collections_016.rs"]
mod spec_collections_016;
#[path = "spec_collections_017.rs"]
mod spec_collections_017;
#[path = "spec_collections_018.rs"]
mod spec_collections_018;
#[path = "spec_collections_019.rs"]
mod spec_collections_019;
#[path = "spec_collections_020.rs"]
mod spec_collections_020;
#[path = "spec_collections_021.rs"]
mod spec_collections_021;
#[path = "spec_collections_022.rs"]
mod spec_collections_022;
#[path = "spec_collections_023.rs"]
mod spec_collections_023;
#[path = "spec_collections_024.rs"]
mod spec_collections_024;
#[path = "spec_collections_025.rs"]
mod spec_collections_025;
#[path = "spec_collections_026.rs"]
mod spec_collections_026;
#[path = "spec_collections_027.rs"]
mod spec_collections_027;
#[path = "spec_collections_028.rs"]
mod spec_collections_028;
#[path = "spec_collections_029.rs"]
mod spec_collections_029;
#[path = "spec_collections_030.rs"]
mod spec_collections_030;
