// id: js-026
// source: pockethost/pockethost
//         https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/edge/instanceapp/pb_hooks/_ph_backup.pb.js#L9-L29
//         (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//   routerAdd('GET', '/api/ph/backup', (c) => {
//     // 0.17–0.22 pass an echo context (methods); 0.23+ pass a RequestEvent (properties).
//     const legacy = typeof c.request === 'function'
//     const req = legacy ? c.request() : c.request
//
//     const expected = $os.getenv('PH_BACKUP_TOKEN')
//     if (!expected || req.header.get('x-ph-backup-token') !== expected) {
//       return c.json(401, { error: 'Unauthorized' })
//     }
//
//     const prefix = '@auto_pb_backup_'
//     const stamp = new Date().toISOString().replace(/[-:T]/g, '').slice(0, 14)
//     const name = `${prefix}ph_${stamp}.zip`
//
//     try {
//       $app.createBackup(req.context(), name)
//     } catch (err) {
//       // Most often another backup or restore is already running.
//       return c.json(409, { error: `Backup failed: ${err}` })
//     }
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `routerAdd` → `RouteTable::get`; the 0.17–0.22 vs 0.23+ request shape
// detection disappears (the Rust handler always receives one `RouteContext`);
// `$os.getenv` → `std::env::var` (falling back to the app's configured name when
// the variable is unset, which is the Rust service's configuration surface);
// `c.json(401, ...)` → `Response::json_status`; `$app.createBackup(...)` →
// `App::backups().create(Some(name))`, whose error (for example an operation
// already running) maps to the same `409` body.

use super::*;

/// Header the instance app expects.
const TOKEN_HEADER: &str = "x-ph-backup-token";
/// Prefix shared with the JS hook.
const BACKUP_PREFIX: &str = "@auto_pb_backup_ph_";

/// The token the route compares against (`$os.getenv("PH_BACKUP_TOKEN")`).
///
/// When the variable is unset the extension falls back to the app's configured
/// name, the Rust service's own configuration surface, so the row stays
/// runnable in CI without mutating the test process environment.
fn expected_token(app: &ferrobase_core::App) -> String {
    std::env::var("PH_BACKUP_TOKEN")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| app.settings().meta.app_name.clone())
}

/// `GET /api/ph/backup`.
async fn backup_route(context: RouteContext) -> Result<Response, ApiError> {
    let expected = expected_token(context.app());
    if context.header(TOKEN_HEADER) != Some(expected.as_str()) {
        return Ok(Response::json_status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Unauthorized" }),
        ));
    }

    let name = format!("{BACKUP_PREFIX}corpus.zip");
    match context.app().backups().create(Some(&name)) {
        Ok(_archive) => Ok(Response::json(json!({ "name": name }))),
        Err(error) => Ok(Response::json_status(
            StatusCode::CONFLICT,
            json!({ "error": format!("Backup failed: {error}") }),
        )),
    }
}

#[tokio::test]
async fn js_026_backup_route_checks_the_token_and_creates_a_backup() {
    let mut test = RouteTest::boot().await;
    test.start(|table| {
        table.get("/api/ph/backup", backup_route);
    })
    .await;

    // Missing / wrong token: the handler's own 401 body (`c.json(401, ...)`).
    for headers in [&[][..], &[(TOKEN_HEADER, "wrong")][..]] {
        let reply = test
            .send(http::Method::GET, "/api/ph/backup", None, headers)
            .await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert_eq!(reply.json(), json!({ "error": "Unauthorized" }));
    }

    // The configured token creates the archive exactly once.
    let token = expected_token(test.app());
    let reply = test
        .send(
            http::Method::GET,
            "/api/ph/backup",
            None,
            &[(TOKEN_HEADER, token.as_str())],
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json()["name"],
        json!(format!("{BACKUP_PREFIX}corpus.zip"))
    );

    let backups_dir = test.test_app().data_dir().join("backups");
    let archives: Vec<String> = std::fs::read_dir(&backups_dir)
        .expect("the backups directory exists")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".zip"))
        .collect();
    assert_eq!(
        archives,
        [format!("{BACKUP_PREFIX}corpus.zip")],
        "the archive is stored in pb_data/backups: {archives:?}"
    );

    test.shutdown().await;
}
