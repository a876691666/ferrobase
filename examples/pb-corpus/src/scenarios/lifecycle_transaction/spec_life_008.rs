// id: spec-platform-db-001
// pb_ref: RunInTransaction / Save with rollback — core/db_tx.go:14
// (PocketBase v0.42.3)
// design intent: `App.RunInTransaction` hands the closure a transaction-bound
// `txApp`; every save/hook write through that view commits or rolls back as one
// unit, an `Err` rolls back everything, and a nested transaction joins the outer
// one instead of opening a second SQLite transaction.
//
// 场景摘要：事务里保存两条 record 后返回错误 → 两行都不存在；
// 成功事务提交两条、after-success hook 每条恰一次；嵌套事务复用外层 tx
// （内层看得到外层未提交写，外层回滚带走两层）。
//
// Deviation：PocketBase 的 `OnComplete` after-func 在事务结束后才跑；Ferrobase
// 的 record after-success hook 在 save 返回时触发（仍在事务内），因此回滚场景
// 里 hook 已触发但行被回滚。场景只把 succeeded 事务的 hook 次数作为断言，回滚
// 场景只断言行不存在。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrobase_api::ApiError;
use ferrobase_api::plugin_api::Record;
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_schema::Field;

use super::scalar;
use crate::{boot_with, create_base};

async fn note_count(app: &ferrobase_testkit::TestApp) -> i64 {
    scalar(app.app(), "SELECT COUNT(*) FROM spec_tx_notes")
        .await
        .expect("count spec_tx_notes")
}

#[tokio::test]
async fn spec_life_008_transaction_commits_rolls_back_and_reuses_the_outer_scope() {
    let after_success = Arc::new(AtomicUsize::new(0));
    let success_counter = Arc::clone(&after_success);
    let app = boot_with(move |hooks| {
        hooks.on_record_create_success.bind(move |_event| {
            success_counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        });
    })
    .await;
    create_base(&app, "spec_tx_notes", vec![Field::text("title")]).await;

    // A closure error rolls back every record saved through the tx view.
    let rolled_back = app
        .app()
        .transaction_scoped(
            |scoped| async move {
                let service = scoped.record_service();
                let collection = scoped.collection("spec_tx_notes").expect("collection");
                for title in ["first", "second"] {
                    let mut record = Record::new(collection.clone());
                    record.set("title", title);
                    service.save(&mut record, None).await?;
                }
                Err::<(), ApiError>(ApiError::internal("roll back the unit of work"))
            },
            |error| ApiError::internal(error.to_string()),
        )
        .await;
    assert!(rolled_back.is_err());
    assert_eq!(
        note_count(&app).await,
        0,
        "an Err from the transaction closure rolls both saves back"
    );

    // A successful transaction commits both rows; the after-success slot runs
    // exactly once per saved record, inside the unit of work.
    after_success.store(0, Ordering::SeqCst);
    app.app()
        .transaction_scoped(
            |scoped| async move {
                let service = scoped.record_service();
                let collection = scoped.collection("spec_tx_notes").expect("collection");
                for title in ["first", "second"] {
                    let mut record = Record::new(collection.clone());
                    record.set("title", title);
                    service.save(&mut record, None).await?;
                }
                Ok::<(), ApiError>(())
            },
            |error| ApiError::internal(error.to_string()),
        )
        .await
        .expect("the successful transaction commits");
    assert_eq!(note_count(&app).await, 2);
    assert_eq!(
        after_success.load(Ordering::SeqCst),
        2,
        "one after-success hook per record, never replayed at commit"
    );

    // A nested transaction reuses the outer connection: it sees the outer
    // uncommitted row, and when the outer scope rolls back both rows are gone.
    super::execute_sql(
        app.app(),
        "CREATE TABLE spec_tx_nested (value TEXT NOT NULL)",
    )
    .await
    .expect("create the nested probe table");
    let outer = app
        .app()
        .transaction_scoped(
            |outer_view| async move {
                outer_view
                    .execute("INSERT INTO spec_tx_nested (value) VALUES ('outer')", [])
                    .await
                    .map_err(|error| ApiError::internal(error.to_string()))?;
                let nested = outer_view
                    .transaction_scoped(
                        |inner_view| async move {
                            assert!(
                                inner_view.is_transactional(),
                                "the nested closure keeps a transaction-bound view"
                            );
                            inner_view
                                .execute("INSERT INTO spec_tx_nested (value) VALUES ('inner')", [])
                                .await
                                .map_err(|error| ApiError::internal(error.to_string()))?;
                            // Both rows are visible through the shared
                            // connection, which a second transaction could not
                            // observe.
                            let visible = inner_view
                                .query_scalar::<i64, _>("SELECT COUNT(*) FROM spec_tx_nested", [])
                                .await
                                .map_err(|error| ApiError::internal(error.to_string()))?
                                .unwrap_or(0);
                            assert_eq!(visible, 2, "nested work joins the outer transaction");
                            Ok::<(), ApiError>(())
                        },
                        |error| ApiError::internal(error.to_string()),
                    )
                    .await;
                assert!(nested.is_ok());
                Err::<(), ApiError>(ApiError::internal("roll back the outer scope"))
            },
            |error| ApiError::internal(error.to_string()),
        )
        .await;
    assert!(outer.is_err());
    assert_eq!(
        scalar(app.app(), "SELECT COUNT(*) FROM spec_tx_nested")
            .await
            .expect("count spec_tx_nested"),
        0,
        "the outer rollback takes the nested writes with it"
    );
    assert!(!app.app().is_transactional());
}
