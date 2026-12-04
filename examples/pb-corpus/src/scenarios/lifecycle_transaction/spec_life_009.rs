// id: spec-platform-db-002
// pb_ref: Auxiliary DB isolation for logs and OTP/MFA — core/db.go:73
// (PocketBase v0.42.3)
// design intent: `auxiliary.db` is a separate SQLite pool used by `_logs` and
// ephemeral auth rows, so writes there never block a main-database writer (and
// the other way round), the log retention/VACUUM runs on the auxiliary pool,
// and an auxiliary failure surfaces as a 500 envelope instead of corrupting the
// main database.
//
// 场景摘要：持有一个 data.db 写事务时向 `_logs` 写 100 行 → 行仍全部落地
// （分配在 auxiliary.db，data 事务回滚不影响它们）；`_logs` 只存在于
// auxiliary.db；aux 上 VACUUM 不阻塞 data 事务；故意破坏 `_logs` 后
// GET /api/logs → 500 envelope。

use ferrobase_jobs::logs::{LOGS_INDEXES_DDL, LOGS_TABLE_DDL};
use http::StatusCode;
use serde_json::json;

use super::{aux_scalar, scalar};
use crate::boot;
use crate::scenarios::auth_family::{get_authorized, login_token, seed_superuser};

#[tokio::test]
async fn spec_life_009_auxiliary_db_isolates_logs_from_the_main_database() {
    let app = boot().await;
    let aux = app.app().aux_db();

    // PocketBase's auxiliary init migration creates `_logs` in auxiliary.db.
    aux.with_write(|conn| conn.execute_batch(&format!("{LOGS_TABLE_DDL}\n{LOGS_INDEXES_DDL}")))
        .await
        .expect("ensure the auxiliary _logs table");

    let in_aux = aux_scalar(
        app.app(),
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '_logs'",
    )
    .await
    .expect("query the auxiliary schema");
    assert_eq!(in_aux, 1, "_logs lives in auxiliary.db");
    let in_data = scalar(
        app.app(),
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '_logs'",
    )
    .await
    .expect("query the main schema");
    assert_eq!(in_data, 0, "_logs must never be created in data.db");

    // Hold a real main-database write transaction while the auxiliary writes
    // and its VACUUM run. The aux work must complete and survive the main
    // rollback, which is the isolation contract.
    scalar(app.app(), "SELECT 1")
        .await
        .expect("main database reachable");
    super::execute_sql(app.app(), "CREATE TABLE spec_aux_marker (value TEXT)")
        .await
        .expect("create the main-db marker table");

    let result = app
        .app()
        .transaction_scoped(
            |scoped| async move {
                assert!(
                    scoped.is_transactional(),
                    "the main write transaction is open"
                );
                scoped
                    .db()
                    .with_write(|conn| {
                        conn.execute("INSERT INTO spec_aux_marker (value) VALUES ('main')", [])
                    })
                    .await
                    .map_err(|error| ferrobase_api::ApiError::internal(error.to_string()))?;

                // 100 log rows land in auxiliary.db while the main writer is
                // still inside BEGIN IMMEDIATE.
                scoped
                    .aux_db()
                    .with_write(|conn| {
                        let mut insert = conn.prepare(
                            "INSERT INTO _logs (level, message, data) VALUES (0, ?1, '{}')",
                        )?;
                        for index in 0..100 {
                            insert.execute([format!("spec aux log {index}")])?;
                        }
                        Ok(())
                    })
                    .await
                    .map_err(|error| ferrobase_api::ApiError::internal(error.to_string()))?;

                // VACUUM on the auxiliary pool does not need the main-db lock.
                scoped
                    .aux_db()
                    .with_write(|conn| conn.execute_batch("VACUUM"))
                    .await
                    .map_err(|error| ferrobase_api::ApiError::internal(error.to_string()))?;

                // Roll the main unit of work back; the auxiliary rows are a
                // separate pool and must stay committed.
                Err::<(), ferrobase_api::ApiError>(ferrobase_api::ApiError::internal(
                    "roll back the main write",
                ))
            },
            |error| ferrobase_api::ApiError::internal(error.to_string()),
        )
        .await;
    assert!(result.is_err(), "the main transaction rolls back");

    assert_eq!(
        scalar(app.app(), "SELECT COUNT(*) FROM spec_aux_marker")
            .await
            .expect("count the main marker"),
        0,
        "the main write rolled back"
    );
    assert_eq!(
        aux_scalar(app.app(), "SELECT COUNT(*) FROM _logs")
            .await
            .expect("count the auxiliary logs"),
        100,
        "all 100 auxiliary log writes survived the main rollback"
    );

    // An auxiliary failure is an API-level 500, not a main-database error.
    seed_superuser(&app, "root@corpus.local", "secret123").await;
    let token = login_token(&app, "_superusers", "root@corpus.local", "secret123").await;
    aux.with_write(|conn| conn.execute_batch("DROP TABLE _logs; CREATE TABLE _logs (broken TEXT)"))
        .await
        .expect("break the auxiliary logs schema");
    let reply = get_authorized(&app, "/api/logs", &token).await;
    assert_eq!(
        reply.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("Something went wrong while processing your request.")
    );
    assert_eq!(reply.json()["status"], json!(500));
}
