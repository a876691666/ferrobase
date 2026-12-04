// id: life-014
// source: magooney-loon/pb-ext https://github.com/magooney-loon/pb-ext (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
// go:
//   func (a *Auditor) write(batch map[eventKey]*eventAgg) error {
//       keys := make([]eventKey, 0, len(batch))
//       for key := range batch {
//           keys = append(keys, key)
//       }
//
//       return a.app.AuxRunInTransaction(func(txApp core.App) error {
//           for start := 0; start < len(keys); start += flushChunkRows {
//               end := min(start+flushChunkRows, len(keys))
//               chunk := keys[start:end]
//               sql, params := buildInsert(chunk, batch)
//               if _, err := txApp.AuxNonconcurrentDB().NewQuery(sql).Bind(params).Execute(); err != nil {
//                   return fmt.Errorf("insert %d admin access rows: %w", len(chunk), err)
//               }
//           }
//           return nil
//       })
//   }
//
// Mapping: `App.AuxRunInTransaction` → `App::aux_db().transaction`. The unit of
// work commits atomically on `Ok` and rolls the whole chunk back on `Err`; the
// rows land in `auxiliary.db`, never in `data.db`.

use crate::boot;
use crate::scenarios::lifecycle_transaction::aux_scalar;
use crate::scenarios::lifecycle_transaction::scalar;

#[tokio::test]
async fn life_014() {
    let app = boot().await;
    let aux = app.app().aux_db();

    aux.with_write(|conn| {
        conn.execute_batch(
            "CREATE TABLE admin_access_log (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL
            )",
        )
    })
    .await
    .expect("create the auxiliary audit table");

    // Committed chunk: one transaction, one row.
    aux.transaction(|tx| {
        tx.execute(
            "INSERT INTO admin_access_log (path) VALUES (?1)",
            ["/api/collections"],
        )?;
        Ok(())
    })
    .await
    .expect("commit the audit chunk");
    assert_eq!(
        aux_scalar(app.app(), "SELECT COUNT(*) FROM admin_access_log")
            .await
            .expect("count aux rows"),
        1
    );

    // Failing chunk: the first insert must not survive the rollback.
    let error = aux
        .transaction(|tx| {
            tx.execute(
                "INSERT INTO admin_access_log (path) VALUES (?1)",
                ["/api/logs"],
            )?;
            tx.execute(
                "INSERT INTO admin_access_log_missing (path) VALUES (?1)",
                ["/api/settings"],
            )?;
            Ok(())
        })
        .await
        .expect_err("the second insert targets a missing table");
    assert!(
        !error.to_string().is_empty(),
        "the failed chunk reports its SQLite error"
    );
    assert_eq!(
        aux_scalar(app.app(), "SELECT COUNT(*) FROM admin_access_log")
            .await
            .expect("count aux rows"),
        1,
        "the failed chunk must not leave a row behind"
    );

    // The write went to auxiliary.db, not to the main database.
    assert_eq!(
        scalar(
            app.app(),
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'admin_access_log'"
        )
        .await
        .expect("query data.db schema"),
        0,
        "AuxRunInTransaction must not touch data.db"
    );
}
