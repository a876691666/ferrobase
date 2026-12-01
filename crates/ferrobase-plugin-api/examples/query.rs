//! A plugin can query a collection and scan the result into a derived model.
//!
//! Run with `cargo run -p ferrobase-plugin-api --example query`.

use std::error::Error;

use ferrobase_db::Database;
use ferrobase_plugin_api::dbx::{Builder, Model, SelectQuery, SqliteBuilder, like, params};
use serde_json::json;

#[derive(Debug, Default, Model)]
#[dbx(table = "posts", primary_key = "id")]
struct Post {
    id: String,
    title: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("ferrobase-plugin-dbx-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let db = Database::open(dir.join("data.db")).await?;

    db.with_write(|conn| {
        conn.execute_batch(
            "CREATE TABLE posts (id TEXT PRIMARY KEY NOT NULL, title TEXT NOT NULL);",
        )
    })
    .await?;

    SqliteBuilder
        .insert(
            "posts",
            params([("id", json!("p1")), ("title", json!("Hello from a plugin"))]),
        )
        .execute(&db)
        .await?;

    // Typed query: SELECT * FROM "posts" WHERE "id" = ?1
    let post: Post = SqliteBuilder
        .model(&Post::default())
        .where_(like("id", "p1"))
        .one(&db)
        .await?;
    assert_eq!(post.title, "Hello from a plugin");

    // The same query can be inspected without executing it.
    let sql = SelectQuery::new(&["id", "title"])
        .from_table("posts")
        .order_by("id ASC")
        .to_sql()?;
    println!("{} {:?}", sql.sql, sql.params);
    db.close().await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
