//! End-to-end tests for the fixture primitives.
//!
//! These exercise the real app through the real router (and, for SSE, a real
//! loopback socket): the fixture's collections must be visible through
//! `GET /api/collections`, the seeded user/superuser tokens must authenticate,
//! the multipart body must upload and the SSE client must see a broadcast.

use std::time::Duration;

use ferrobase_testkit::{
    Fixture, Multipart, SseClient, auth_headers, login_token, superuser_token,
};
use http::Method;
use serde_json::json;

/// A declared collection is created with public rules and its records are
/// reachable without a token (the "no 403" promise of the fixture).
#[tokio::test]
async fn fixture_creates_a_public_collection_visible_through_the_api() {
    let context = Fixture::new()
        .await
        .expect("boot the fixture")
        .collection("posts", |fields| {
            fields.text("title").required().bool("published");
        })
        // No `auth_collection` call: `user` targets the built-in `users`.
        .user("default-target@example.com", "fixture-secret")
        .await
        .expect("seed a user into the default `users` collection")
        .run()
        .await
        .expect("run the fixture");

    // The collection exists and carries the declared fields.
    let reply = context
        .get_authorized("/api/collections/posts")
        .await
        .expect("collection view");
    assert_eq!(reply.status, 200, "collection view: {}", reply.text());
    let collection = reply.json();
    assert_eq!(collection["name"], "posts");
    assert_eq!(collection["type"], "base");
    let field_names: Vec<&str> = collection["fields"]
        .as_array()
        .expect("the collection carries a field list")
        .iter()
        .filter_map(|field| field["name"].as_str())
        .collect();
    assert!(
        field_names.contains(&"title") && field_names.contains(&"published"),
        "the API exposes the declared fields: {field_names:?}"
    );

    // Every rule is public, so a guest create/list/view is not a 403.
    for rule in [
        "listRule",
        "viewRule",
        "createRule",
        "updateRule",
        "deleteRule",
    ] {
        assert_eq!(
            collection[rule], "",
            "{rule} must be the public empty rule: {collection}"
        );
    }

    let reply = context
        .post_json(
            "/api/collections/posts/records",
            json!({"title": "hello", "published": true}),
        )
        .await;
    assert_eq!(reply.status, 200, "guest create: {}", reply.text());
    let created = reply.json();
    assert_eq!(created["title"], "hello");
    let id = created["id"].as_str().expect("created id").to_owned();

    let reply = context
        .get(&format!("/api/collections/posts/records/{id}"))
        .await;
    assert_eq!(reply.status, 200, "guest view: {}", reply.text());
    assert_eq!(reply.json()["published"], json!(true));

    let reply = context.get("/api/collections/posts/records").await;
    assert_eq!(reply.status, 200, "guest list: {}", reply.text());
    assert_eq!(reply.json()["totalItems"], json!(1));

    // The default-target user is seeded and its token authenticates.
    let user = context
        .user("default-target@example.com")
        .expect("the default `users` signup is recorded");
    let reply = context
        .request(
            Method::GET,
            &format!("/api/collections/users/records/{}", user.id()),
            None,
            auth_headers(&user.token).expect("auth header"),
        )
        .await;
    assert_eq!(reply.status, 200, "user self view: {}", reply.text());

    context.shutdown().await;
}

/// The seeded user and superuser tokens are real JWTs issued by the real auth
/// endpoints.
#[tokio::test]
async fn fixture_seeds_users_and_superusers_over_real_http() {
    let fixture = Fixture::new()
        .await
        .expect("boot the fixture")
        .auth_collection("users")
        .user("fixture-user@example.com", "fixture-secret")
        .await
        .expect("seed a user");
    let user_token = fixture.token.clone();
    let user_id = fixture.id().to_owned();
    assert!(!user_token.is_empty(), "the user token must not be empty");

    let context = fixture.run().await.expect("run the fixture");
    assert!(!context.token.is_empty(), "the superuser token is seeded");

    // The user token resolves to the seeded record.
    let headers = auth_headers(&user_token).expect("auth header");
    let reply = context
        .request(
            Method::GET,
            &format!("/api/collections/users/records/{user_id}"),
            None,
            headers,
        )
        .await;
    assert_eq!(reply.status, 200, "user self view: {}", reply.text());
    assert_eq!(reply.json()["email"], "fixture-user@example.com");

    // The context's superuser token opens a superuser-only endpoint.
    let reply = context
        .get_authorized("/api/collections")
        .await
        .expect("authorized collection list");
    assert_eq!(reply.status, 200, "superuser list: {}", reply.text());

    // The seeded user is reachable from the context.
    let seeded = context
        .user("fixture-user@example.com")
        .expect("seeded user");
    assert_eq!(seeded.id(), user_id);

    context.shutdown().await;
}

/// A custom auth collection is created from PocketBase's auth scaffold: the
/// default auth fields, the unique indexes and public rules.
#[tokio::test]
async fn fixture_creates_a_custom_auth_collection() {
    let context = Fixture::new()
        .await
        .expect("boot the fixture")
        .auth_collection("members")
        .user("member@example.com", "member-secret")
        .await
        .expect("seed a member")
        .run()
        .await
        .expect("run the fixture");

    let reply = context
        .get_authorized("/api/collections/members")
        .await
        .expect("collection view");
    assert_eq!(reply.status, 200, "collection view: {}", reply.text());
    let collection = reply.json();
    assert_eq!(collection["type"], "auth");
    assert_eq!(collection["createRule"], "", "the signup rule is public");

    let field_names: Vec<&str> = collection["fields"]
        .as_array()
        .expect("the auth collection carries its fields")
        .iter()
        .filter_map(|field| field["name"].as_str())
        .collect();
    for expected in [
        "id",
        "password",
        "tokenKey",
        "email",
        "emailVisibility",
        "verified",
    ] {
        assert!(
            field_names.contains(&expected),
            "the scaffold provides the `{expected}` field: {field_names:?}"
        );
    }

    let indexes = collection["indexes"]
        .as_array()
        .expect("the scaffold provides the auth indexes")
        .iter()
        .filter_map(|index| index.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        indexes.contains("tokenKey") && indexes.contains("email"),
        "the scaffold carries the unique auth indexes: {indexes}"
    );

    // The member was registered and logged in through the real endpoints.
    let member = context.user("member@example.com").expect("seeded member");
    assert_eq!(member.collection, "members");
    let reply = context
        .request(
            Method::GET,
            &format!("/api/collections/members/records/{}", member.id()),
            None,
            auth_headers(&member.token).expect("auth header"),
        )
        .await;
    assert_eq!(reply.status, 200, "member self view: {}", reply.text());
    assert_eq!(reply.json()["email"], "member@example.com");

    context.shutdown().await;
}

/// PocketBase's own superuser password policy is enforced, and the failure
/// names the cause instead of surfacing a bare `400`.
#[tokio::test]
async fn superuser_rejects_a_password_below_pocketbase_policy() {
    let error = Fixture::new()
        .await
        .expect("boot the fixture")
        .superuser("admin@x", "secret")
        .await
        .expect_err("a 6-character password is below PocketBase's minimum");
    let message = error.to_string();
    assert!(message.contains("cannot seed a superuser"), "{message}");
    assert!(message.contains("8..=71"), "{message}");
}

/// `.superuser(...)` accepts non-standard credentials and yields a working
/// token; the standalone `superuser_token`/`login_token` helpers drive the same
/// endpoints.
#[tokio::test]
async fn superuser_token_helpers_seed_and_log_in() {
    let context = Fixture::new()
        .await
        .expect("boot the fixture")
        .superuser("admin@x", "admin-secret")
        .await
        .expect("seed the superuser")
        .run()
        .await
        .expect("run the fixture");
    assert!(!context.token.is_empty());

    let reply = context
        .get_authorized("/api/collections")
        .await
        .expect("authorized collection list");
    assert_eq!(reply.status, 200, "superuser list: {}", reply.text());

    // The standalone helpers run against the same app through the in-process
    // router and issue usable tokens.
    let token = superuser_token(&context.app, "helper-admin@example.com", "helper-secret")
        .await
        .expect("seed and log in a second superuser");
    let reply = context
        .app
        .oneshot(
            Method::GET,
            "/api/collections",
            None,
            auth_headers(&token).expect("auth header"),
        )
        .await;
    assert_eq!(reply.status, 200, "helper token: {}", reply.text());

    let user_token = login_token(&context.app, "_superusers", "admin@x", "admin-secret")
        .await
        .expect("log the declared superuser in again");
    assert!(!user_token.is_empty());
    let reply = context
        .app
        .oneshot(
            Method::GET,
            "/api/collections",
            None,
            auth_headers(&user_token).expect("auth header"),
        )
        .await;
    assert_eq!(reply.status, 200, "login_token token: {}", reply.text());
}

/// `SseClient` consumes `PB_CONNECT`, subscribes and receives one broadcast.
#[tokio::test]
async fn sse_client_receives_one_broadcast() {
    let context = Fixture::new()
        .await
        .expect("boot the fixture")
        .collection("posts", |fields| {
            fields.text("title");
        })
        .run()
        .await
        .expect("run the fixture");

    let mut sse = SseClient::connect(&context.server)
        .await
        .expect("open the realtime stream");
    assert_eq!(sse.status(), 200);
    assert_eq!(sse.connect_event().event_name(), "PB_CONNECT");
    assert_eq!(
        sse.header("content-type"),
        Some("text/event-stream"),
        "the handshake is the SSE response"
    );
    let client_id = sse.client_id().to_owned();
    assert!(!client_id.is_empty());

    let reply = sse.subscribe(&["posts/*"]).await.expect("subscribe");
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());

    let reply = context
        .post_json(
            "/api/collections/posts/records",
            json!({"title": "broadcast me"}),
        )
        .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());

    let event = sse.expect_event(Duration::from_secs(2)).await;
    assert_eq!(event.event_name(), "posts/*");
    assert_eq!(event.id.as_deref(), Some(client_id.as_str()));
    let payload = event.json();
    assert_eq!(payload["action"], "create");
    assert_eq!(payload["record"]["title"], "broadcast me");
    assert_eq!(payload["record"]["collectionName"], "posts");

    sse.close().await;
    context.shutdown().await;
}

/// A `Multipart` body built by the testkit uploads through the fixture's
/// context and stores the file.
#[tokio::test]
async fn multipart_upload_round_trips_through_the_fixture() {
    let context = Fixture::new()
        .await
        .expect("boot the fixture")
        .collection("media", |fields| {
            fields.text("title").required().file("cover", 1);
        })
        .run()
        .await
        .expect("run the fixture");

    let mut multipart = Multipart::new();
    multipart.field("title", "photo").file(
        "cover",
        "photo.png",
        "image/png",
        b"\x89PNG\r\n\x1a\n".as_slice(),
    );

    let reply = context
        .post_multipart("/api/collections/media/records", &multipart)
        .await
        .expect("upload the multipart body");
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let record = reply.json();
    assert_eq!(record["title"], "photo");
    let stored = record["cover"]
        .as_str()
        .expect("a single-file field returns the stored name");
    assert!(
        stored.starts_with("photo_") && stored.ends_with(".png"),
        "unexpected stored name: {stored}"
    );

    // The record is not only echoed: a fresh GET reads the same file name back.
    let id = record["id"].as_str().expect("record id");
    let reply = context
        .get(&format!("/api/collections/media/records/{id}"))
        .await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    assert_eq!(reply.json()["cover"], json!(stored));

    context.shutdown().await;
}

// ---------------------------------------------------------------------------
// DESIGN.md ④: install a hook declaration, then drive the real HTTP surface.
// ---------------------------------------------------------------------------

/// Declares a `posts` create hook that slugs the title.
///
/// The slot is `RecordCreate`, **not** `RecordCreateSuccess`: success runs after
/// the row is written, so mutating the event's record there does not reach the
/// response (verified — the field came back empty). `RecordCreate` runs before
/// persistence, which is what a slug-writing hook needs.
///
/// `default` is required for `install_module`/`install_all` to see it at all:
/// without `default` or `build =` the declaration carries no installer and the
/// selectors skip it silently (`docs/hooks/parts/02-writing-styles.md` says so).
///
/// The design's end-to-end example needs exactly this: a handler that has to be
/// *installed* before boot, so the fixture is built with `with_app_setup` and
/// wrapped via `Fixture::from_app` rather than `Fixture::new`. That example
/// lives in `docs/hooks/parts/06-testing.md` as a `text` fence, because a
/// doctest inside `ferrobase-api` cannot link this crate (testkit depends on
/// api, not the other way round). This test is what keeps it honest.
#[derive(Default)]
struct SlugifyHook;

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordCreate,
    tags = ["posts"],
    default
)]
impl ferrobase_core::hook_ctx::Hook<ferrobase_core::events::RecordEvent> for SlugifyHook {
    async fn call(
        &self,
        ctx: &mut ferrobase_core::hook_ctx::Ctx<'_, ferrobase_core::events::RecordEvent>,
    ) -> Result<(), ferrobase_core::error::Error> {
        let title = ctx.event().record.get_str("title").to_owned();
        let slug = title.to_lowercase().replace(' ', "-");
        ctx.event_mut().record.set("slug", slug);
        ctx.next().await
    }
}

#[tokio::test]
async fn install_module_then_end_to_end_via_the_fixture() {
    use ferrobase_api::hook_registry::AppInstallExt;
    use ferrobase_testkit::TestApp;

    let app = TestApp::builder()
        .expect("create the temporary directory")
        .with_app_setup(|app| {
            // Force the declaration to be linked: without a reference the
            // linker may drop the `inventory` section entirely.
            let report = app.install_module("posts");
            assert_eq!(
                report.installed_ids(),
                vec!["SlugifyHook"],
                "the setup closure must be able to install by module"
            );
        })
        .build()
        .await
        .expect("bootstrap");

    let context = Fixture::from_app(app)
        .collection("posts", |fields| {
            fields.text("title").required().text("slug");
        })
        .run()
        .await
        .expect("start the server");

    let reply = context
        .post_json(
            "/api/collections/posts/records",
            json!({ "title": "My Post" }),
        )
        .await;
    reply.assert_ok();
    assert_eq!(
        reply.json()["slug"],
        json!("my-post"),
        "the installed hook must run for a real HTTP create: {}",
        reply.text()
    );

    context.shutdown().await;
}

/// A `*Success` slot runs after the row is written, so mutating the event's
/// record there reaches neither the database nor the response.
///
/// This pins a claim `docs/hooks/parts/01-core-types.md` makes in its usage
/// table ("只有持久化前触发的槽位会落库"). Writing a slug in
/// `RecordCreateSuccess` is the natural mistake, so it gets a test rather than
/// a sentence: `install_module_then_end_to_end_via_the_fixture` above proves
/// `RecordCreate` works, and this proves `Success` does not.
#[derive(Default)]
struct LateSlugHook;

#[ferrobase_hook_derive::hook(
    module = "late_posts",
    RecordCreateSuccess,
    tags = ["late_posts"],
    default
)]
impl ferrobase_core::hook_ctx::Hook<ferrobase_core::events::RecordEvent> for LateSlugHook {
    async fn call(
        &self,
        ctx: &mut ferrobase_core::hook_ctx::Ctx<'_, ferrobase_core::events::RecordEvent>,
    ) -> Result<(), ferrobase_core::error::Error> {
        ctx.event_mut().record.set("slug", "too-late");
        ctx.next().await
    }
}

#[tokio::test]
async fn a_success_slot_cannot_change_the_persisted_record() {
    use ferrobase_api::hook_registry::AppInstallExt;
    use ferrobase_testkit::TestApp;

    let app = TestApp::builder()
        .expect("create the temporary directory")
        .with_app_setup(|app| {
            app.install_module("late_posts");
        })
        .build()
        .await
        .expect("bootstrap");

    let context = Fixture::from_app(app)
        .collection("late_posts", |fields| {
            fields.text("title").required().text("slug");
        })
        .run()
        .await
        .expect("start the server");

    let reply = context
        .post_json(
            "/api/collections/late_posts/records",
            json!({ "title": "My Post" }),
        )
        .await;
    reply.assert_ok();
    assert_eq!(
        reply.json()["slug"],
        json!(""),
        "a `*Success` slot fires after the write, so its mutation must not \
         appear in the response: {}",
        reply.text()
    );

    context.shutdown().await;
}
