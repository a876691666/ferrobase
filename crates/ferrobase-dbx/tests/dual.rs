//! Integration tests for [`DualBuilder`] routing, transaction scope,
//! cancellation and timeout mapping.
//!
//! Every test opens a real `ferrobase_db::Database` on a temporary file. The
//! tables are deliberately independent from `ferrobase-core`: T03 only proves
//! the execution layer.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ferrobase_db::Database;
use ferrobase_dbx::{
    Builder, CancellationToken, ColumnDef, DbxError, DualBuilder, Row, create_table, params,
};
use serde_json::json;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A recursive CTE that outlives any test-scale deadline or cancellation delay
/// by a wide margin.
const LONG_QUERY: &str = "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 100000000) \
     SELECT COUNT(*) AS n FROM cnt";

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let sequence = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "ferrobase-dbx-dual-{name}-{}-{sequence}-{nanos}",
        std::process::id()
    ))
}

async fn setup(name: &str) -> (PathBuf, Database, DualBuilder) {
    let dir = temp_dir(name);
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(dir.join("data.db"))
        .await
        .expect("open database");

    db.with_write(|conn| {
        conn.execute_batch(
            "CREATE TABLE posts (
                id        TEXT PRIMARY KEY NOT NULL,
                title     TEXT NOT NULL,
                views     INTEGER NOT NULL DEFAULT 0,
                published INTEGER NOT NULL DEFAULT 0
            )",
        )
    })
    .await
    .expect("create posts table");

    let dual = DualBuilder::new(db.clone());
    (dir, db, dual)
}

async fn teardown(dir: PathBuf, db: Database) {
    db.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

async fn insert_post(dual: &DualBuilder, id: &str, title: &str, views: i64, published: bool) {
    let query = dual.insert(
        "posts",
        params([
            ("id", json!(id)),
            ("title", json!(title)),
            ("views", json!(views)),
            ("published", json!(published)),
        ]),
    );
    assert_eq!(dual.execute(&query).await.expect("insert"), 1);
}

async fn seed_posts(dual: &DualBuilder) {
    insert_post(dual, "p1", "Alpha", 1, false).await;
    insert_post(dual, "p2", "Bravo", 2, false).await;
    insert_post(dual, "p3", "Charlie", 3, true).await;
    insert_post(dual, "p4", "Delta", 4, true).await;
}

fn posts_query(dual: &DualBuilder) -> ferrobase_dbx::SelectQuery {
    dual.select(&["id", "title", "views", "published"])
        .from_table("posts")
}

fn posts_count(dual: &DualBuilder) -> ferrobase_dbx::SelectQuery {
    dual.select(&["*"]).from_table("posts")
}

/// A read must not wait for the serialized writer; a write must.
///
/// Holding the writer lock through a `with_write` closure makes the routing
/// observable: the read helper finishes while the lock is held, and `execute`
/// stays blocked until the lock is released.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reads_use_the_reader_and_writes_use_the_writer() {
    let (dir, db, dual) = setup("routing").await;
    seed_posts(&dual).await;

    let started = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let writer_hold = {
        let db = db.clone();
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);
        tokio::spawn(async move {
            db.with_write(move |_conn| {
                started.store(true, Ordering::SeqCst);
                while !release.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(())
            })
            .await
            .expect("hold writer")
        })
    };

    while !started.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }

    // SELECT through the structured builder completes on the read pool even
    // though the writer lock is held.
    let query = posts_query(&dual);
    let rows = tokio::time::timeout(Duration::from_secs(2), dual.all::<Row>(&query))
        .await
        .expect("read must not wait for the writer")
        .expect("read rows");
    assert_eq!(rows.len(), 4);

    // A raw WITH query is a read too: it must not wait for the writer.
    let with_query = dual.new_query(
        "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 100) \
         SELECT COUNT(*) AS n FROM cnt",
    );
    let row = tokio::time::timeout(Duration::from_secs(2), dual.row(&with_query))
        .await
        .expect("WITH query must not wait for the writer")
        .expect("WITH row");
    assert_eq!(row.get_named_as::<i64>("n").unwrap(), 100);

    // INSERT through the executor is routed to the writer, so it waits.
    let insert = dual.insert(
        "posts",
        params([
            ("id", json!("p5")),
            ("title", json!("Echo")),
            ("views", json!(5_i64)),
            ("published", json!(true)),
        ]),
    );
    let blocked = tokio::time::timeout(Duration::from_millis(100), dual.execute(&insert)).await;
    assert!(
        blocked.is_err(),
        "write returned while the writer lock was held: {blocked:?}"
    );

    release.store(true, Ordering::SeqCst);
    writer_hold.await.expect("writer hold task");

    // With the writer free the same statement succeeds.
    assert_eq!(dual.execute(&insert).await.expect("insert"), 1);
    let count = dual.count(&posts_count(&dual)).await.expect("count");
    assert_eq!(count, 5);

    teardown(dir, db).await;
}

/// Inside a transaction scope every query uses the scope connection: reads see
/// uncommitted writes, and the read pool does not until the scope commits.
#[tokio::test]
async fn transaction_scope_routes_reads_and_writes_to_the_transaction() {
    let (dir, db, dual) = setup("scope").await;

    let scope = db.begin_transaction_scope().await.expect("begin scope");
    scope
        .run(async {
            insert_post(&dual, "p1", "Scoped", 1, false).await;

            // The scope's own read sees the uncommitted row. A pooled reader
            // would not, so this proves the read used the scope connection.
            let count = dual.count(&posts_count(&dual)).await.expect("scoped count");
            assert_eq!(count, 1);
        })
        .await;

    // Uncommitted writes stay invisible to the shared read pool.
    let outside = dual
        .count(&posts_count(&dual))
        .await
        .expect("outside count");
    assert_eq!(outside, 0);

    scope.commit().expect("commit scope");

    // After the commit the normal reader sees the row.
    let committed = dual
        .count(&posts_count(&dual))
        .await
        .expect("committed count");
    assert_eq!(committed, 1);

    // A rolled-back scope discards both reads and writes.
    let scope = db.begin_transaction_scope().await.expect("begin scope");
    scope
        .run(async {
            insert_post(&dual, "p2", "Rolled back", 2, false).await;
            let count = dual
                .count(&posts_count(&dual))
                .await
                .expect("scoped count after insert");
            assert_eq!(count, 2);
        })
        .await;
    scope.rollback().expect("rollback scope");

    let after = dual
        .count(&posts_count(&dual))
        .await
        .expect("count after rollback");
    assert_eq!(after, 1);

    teardown(dir, db).await;
}

/// DDL goes through the writer route as well.
#[tokio::test]
async fn ddl_executes_on_the_writer() {
    let (dir, db, dual) = setup("ddl").await;

    let ddl = create_table("notes")
        .column(ColumnDef::new("id", "TEXT").primary_key().not_null())
        .column(ColumnDef::new("body", "TEXT").not_null())
        .build()
        .expect("build DDL");
    assert_eq!(dual.execute(&ddl).await.expect("create table"), 0);

    let count = dual
        .count(&dual.select(&["*"]).from_table("notes"))
        .await
        .expect("count empty table");
    assert_eq!(count, 0);

    teardown(dir, db).await;
}

/// A token cancelled before execution fails without running the statement.
#[tokio::test]
async fn pre_cancelled_token_fails_before_running() {
    let (dir, db, dual) = setup("cancel-early").await;
    seed_posts(&dual).await;

    let token = CancellationToken::new();
    token.cancel();

    let query = dual
        .new_query("SELECT COUNT(*) AS n FROM posts")
        .with_context(token.clone());
    let error = dual
        .all::<Row>(&query)
        .await
        .expect_err("pre-cancelled query must fail");
    assert_eq!(error, DbxError::Cancelled);

    // The structured builder carries the token too.
    let select = posts_query(&dual).with_context(token);
    let error = dual
        .all::<Row>(&select)
        .await
        .expect_err("pre-cancelled select must fail");
    assert_eq!(error, DbxError::Cancelled);

    // The connection is untouched and remains usable.
    let count = dual.count(&posts_count(&dual)).await.expect("count");
    assert_eq!(count, 4);

    teardown(dir, db).await;
}

/// Cancelling during a CPU-bound recursive query interrupts SQLite through its
/// progress handler instead of waiting for the statement to finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_interrupts_a_running_query() {
    let dir = temp_dir("cancel-running");
    let _ = std::fs::remove_dir_all(&dir);
    // A long query deadline so only the token can stop the statement.
    let db = Database::open_with_timeouts(
        dir.join("data.db"),
        Duration::from_millis(500),
        Duration::from_secs(30),
    )
    .await
    .expect("open database");
    let dual = DualBuilder::new(db.clone());

    let token = CancellationToken::new();
    let query = dual.new_query(LONG_QUERY).with_context(token.clone());

    let started = Instant::now();
    let task = {
        let dual = dual.clone();
        tokio::spawn(async move { dual.all::<Row>(&query).await })
    };

    tokio::time::sleep(Duration::from_millis(100)).await;
    token.cancel();

    let error = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("cancellation must interrupt the query promptly")
        .expect("join cancellation task")
        .expect_err("long query must be cancelled");
    assert_eq!(error, DbxError::Cancelled);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "query ran past cancellation: {:?}",
        started.elapsed()
    );

    // The interrupted connection goes back to the pool usable.
    let query = dual.new_query("SELECT 7 AS n");
    let row = dual.row(&query).await.expect("read after cancellation");
    assert_eq!(row.get_named_as::<i64>("n").unwrap(), 7);

    db.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// The database query deadline is mapped to a typed timeout error, not a
/// generic stringified database error.
#[tokio::test]
async fn query_deadline_maps_to_typed_timeout() {
    let dir = temp_dir("timeout");
    let _ = std::fs::remove_dir_all(&dir);
    let timeout = Duration::from_millis(100);
    let db = Database::open_with_timeouts(dir.join("data.db"), Duration::from_millis(500), timeout)
        .await
        .expect("open database");
    let dual = DualBuilder::new(db.clone());

    let query = dual.new_query(LONG_QUERY);
    let started = Instant::now();
    let error = dual
        .all::<Row>(&query)
        .await
        .expect_err("query must hit the deadline");
    assert_eq!(error, DbxError::QueryTimeout { timeout });
    assert!(
        started.elapsed() >= timeout,
        "query returned before the deadline: {:?}",
        started.elapsed()
    );

    teardown(dir, db).await;
}

/// `SQLITE_BUSY` from a locked writer becomes [`DbxError::Busy`].
#[tokio::test]
async fn locked_writer_maps_to_typed_busy() {
    let dir = temp_dir("busy");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open_with_timeouts(
        dir.join("data.db"),
        Duration::from_millis(50),
        Duration::from_secs(30),
    )
    .await
    .expect("open database");
    db.with_write(|conn| {
        conn.execute_batch(
            "CREATE TABLE posts (
                id    TEXT PRIMARY KEY NOT NULL,
                title TEXT NOT NULL
            )",
        )
    })
    .await
    .expect("create posts");
    let dual = DualBuilder::new(db.clone());

    // A scope opened on a separate connection holds the write lock.
    let scope = db.begin_transaction_scope().await.expect("begin scope");
    let insert = dual.insert(
        "posts",
        params([("id", json!("p1")), ("title", json!("Blocked"))]),
    );
    let error = dual
        .execute(&insert)
        .await
        .expect_err("write must report a busy database");
    assert_eq!(error, DbxError::Busy);

    scope.rollback().expect("rollback scope");
    assert_eq!(dual.execute(&insert).await.expect("insert after lock"), 1);

    teardown(dir, db).await;
}
