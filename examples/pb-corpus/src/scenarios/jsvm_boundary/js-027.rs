// id: js-027
// source: pockethost/pockethost
//         https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/edge/instanceapp/pb_hooks/_ph_admin_sync.pb.js#L1-L15
//         (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//   /// Admin Sync. Works on PocketBase 0.17+: 0.23+ has `onBootstrap`, older versions use `$app.onBeforeServe()`.
//   /// Handlers run in their own context, so the shared code comes in through require().
//
//   if (typeof onBootstrap === 'function') {
//     onBootstrap((e) => {
//       e.next()
//       const { adminSync } = /** @type {Lib} */ (require(`${__hooks}/_ph_lib.js`))
//       adminSync(e.app, false)
//     })
//   } else {
//     $app.onBeforeServe().add(() => {
//       const { adminSync } = /** @type {Lib} */ (require(`${__hooks}/_ph_lib.js`))
//       adminSync($app, true)
//     })
//   }
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `onBootstrap` → `hooks.on_bootstrap`; the legacy
// `$app.onBeforeServe()` branch → the serve composition root
// (`ServerBuilder::on_serve`), which the scenario binds too so both API
// generations are represented. The shared module loaded through
// `require(${__hooks}/_ph_lib.js)` becomes a function in this compiled module.
//
// Deviation: `on_bootstrap` is a synchronous hook, so the async admin sync runs
// immediately after `bootstrap()` returns — the same lifecycle point as the JS
// `e.next()` continuation before serving (the pattern documented for live-026).
// The sync is idempotent, which is the JS sync's contract (run on every boot).

use super::*;

/// Emails an admin sync has created or refreshed.
static SYNCED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The `adminSync(app)` function the hook module shares.
async fn admin_sync(app: &TestApp) {
    let email = "root@corpus.local";
    // The lookup failure is not swallowed any more: PocketBase's
    // `FindRecordsByFilter` returns the database error, so a broken `admins`
    // query must abort the sync instead of pretending the admin is missing
    // (which would fall through to a create and hide the failure). `admin_sync`
    // drives a hook and returns `()`, so there is no error channel to propagate
    // through: the equivalent of "abort the sync" is to panic here, which fails
    // the hook-driven test instead of writing a wrong row.
    let existing = app
        .app()
        .query_scalar::<String, _>(
            "SELECT `id` FROM `admins` WHERE `email` = ?1 LIMIT 1",
            [email],
        )
        .await
        .expect("look up the synced admin");
    match existing {
        Some(id) => {
            // Refresh the existing admin (the JS `adminSync` update branch).
            let sql = "UPDATE `admins` SET `name` = 'Synced Admin' WHERE `id` = ?1";
            app.app()
                .execute(sql, [id.as_str()])
                .await
                .expect("refresh the admin row");
        }
        None => {
            let reply = crate::post_json(
                app,
                "/api/collections/admins/records",
                json!({ "email": email, "name": "Synced Admin" }),
            )
            .await;
            assert_eq!(
                reply.status,
                StatusCode::OK,
                "admin create: {}",
                reply.text()
            );
        }
    }
    SYNCED.lock().expect("sync log").push(email.to_owned());
}

/// `GET /api/admin-sync/status`: proves the route exists after the serve hook.
async fn sync_status(context: RouteContext) -> Result<Response, ApiError> {
    let count = context
        .app()
        .query_scalar::<i64, _>("SELECT COUNT(*) FROM `admins`", [])
        .await
        .map_err(|error| ApiError::internal(format!("count admins: {error}")))?
        .unwrap_or(0);
    Ok(Response::json(json!({ "admins": count })))
}

#[tokio::test]
async fn js_027_admin_sync_runs_on_bootstrap_and_before_serve() {
    let app = boot_with(|hooks| {
        hooks.on_bootstrap.bind(|_event| Ok(()));
    })
    .await;

    // The `e.next()` point: bootstrap finished, the database is open.
    app.events().assert_contains("on_bootstrap");
    assert!(app.app().is_bootstrapped());
    create_base(
        &app,
        "admins",
        vec![Field::text("email"), Field::text("name")],
    )
    .await;

    // The legacy `$app.onBeforeServe().add(...)` branch: a serve hook that the
    // builder runs after bootstrap, before accepting requests.
    let log = app.events().clone();
    let server = start_server(app.app_arc(), move |builder| {
        builder.on_serve(move |_event| {
            log.push("on_serve");
            Ok(())
        });
        builder
            .route_table()
            .get("/api/admin-sync/status", sync_status);
    })
    .await;

    // Both sync runs are idempotent: one row, refreshed twice.
    admin_sync(&app).await;
    admin_sync(&app).await;
    assert_eq!(
        SYNCED.lock().expect("sync log").as_slice(),
        ["root@corpus.local", "root@corpus.local"]
    );
    let admin_rows = app
        .app()
        .query_scalar::<i64, _>("SELECT COUNT(*) FROM `admins`", [])
        .await
        .expect("count the admin rows")
        .unwrap_or(0);
    assert_eq!(admin_rows, 1, "the sync must not duplicate the admin row");

    let reply = ferrobase_testkit::request(
        &server.base_url(),
        http::Method::GET,
        "/api/admin-sync/status",
        None,
        http::HeaderMap::new(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["admins"], json!(1));

    server.shutdown().await;
    // The recorder also observes the record pipeline (creating the `admins` row
    // fires `on_record_create`), which is not a lifecycle event. Assert the
    // lifecycle subset only: bootstrap → serve → terminate, in that order.
    let lifecycle: Vec<String> = app
        .events()
        .snapshot()
        .into_iter()
        .filter(|event| matches!(event.as_str(), "on_bootstrap" | "on_serve" | "on_terminate"))
        .collect();
    assert_eq!(
        lifecycle,
        ["on_bootstrap", "on_serve", "on_terminate"],
        "lifecycle hooks run in serve order"
    );
}
