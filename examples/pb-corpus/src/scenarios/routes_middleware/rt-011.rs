//! rt-011 — resolve the auth user inside a Stripe checkout route
//! (pocketbase-stripe).
//!
//! source: mrwyndham/pocketbase-stripe
//!         https://github.com/mrwyndham/pocketbase-stripe/blob/e16b57b148b58f9da1f8e212ab3307f5e8075a0d/main.go#L113-L153
//!         (MIT, e16b57b148b58f9da1f8e212ab3307f5e8075a0d)
//! go: the handler reads `Authorization`, resolves the auth record with
//!     `FindAuthRecordByToken(token, TokenTypeAuth)`, looks the Stripe customer up
//!     with `FindFirstRecordByData("customer", "user_id", record.Id)`, and
//!     creates the `customer` record when it is missing.
//!
//! Mapping: token → record resolution is already the global auth middleware
//! (`RouteAuth::Record` guarantees it here), so the handler reads
//! `RouteContext::auth`. `FindFirstRecordByData` becomes a parameterized SQL
//! lookup and the create becomes a record insert against the same collection.

use super::*;

async fn checkout(context: RouteContext) -> Result<Response, ApiError> {
    // 2. get the user from the auth token (loaded by the route guard).
    let auth = context.require_auth()?;
    let user_id = auth.record.id.clone();

    // 3. retrieve or create the customer row for this user.
    let existing = find_first_string(
        context.app(),
        "SELECT `stripe_customer_id` FROM `customer` WHERE `user_id` = ?1 LIMIT 1",
        &user_id,
    )
    .await;

    let customer_id = match existing {
        Some(customer_id) => customer_id,
        None => {
            let customer_id = format!("cus_{user_id}");
            let insert_id = customer_id.clone();
            let insert_user = user_id.clone();
            context
                .app()
                .db()
                .with_write(move |conn| {
                    conn.execute(
                        "INSERT INTO `customer` (`id`, `user_id`, `stripe_customer_id`)
                         VALUES (?1, ?2, ?3)",
                        [insert_id.as_str(), insert_user.as_str(), insert_id.as_str()],
                    )?;
                    Ok(())
                })
                .await
                .map_err(|_| ApiError::internal("could not create new customer"))?;
            customer_id
        }
    };

    Ok(Response::json(json!({
        "customer": customer_id,
        "user": user_id,
    })))
}

// id: rt-011
#[tokio::test]
async fn rt_011_checkout_route_resolves_the_auth_user() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "accounts").await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt011",
        "rt011@corpus.local",
    )
    .await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt011b",
        "rt011b@corpus.local",
    )
    .await;
    create_base(
        test.test_app(),
        "customer",
        vec![Field::text("user_id"), Field::text("stripe_customer_id")],
    )
    .await;

    test.start(|table| {
        table
            .post("/api/checkout", checkout)
            .with_auth(RouteAuth::Record);
    })
    .await;

    // Without a token the global/route auth rejects before the handler.
    let reply = test.post_json("/api/checkout", json!({})).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

    let token = test
        .login("accounts", "rt011@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test.post_json_as("/api/checkout", json!({}), &token).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["user"], "usr_rt011");
    assert_eq!(reply.json()["customer"], "cus_usr_rt011");

    // The second checkout reuses the stored customer instead of duplicating it.
    let reply = test.post_json_as("/api/checkout", json!({}), &token).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["customer"], "cus_usr_rt011");
    assert_eq!(count_rows(test.app(), "customer").await, 1);

    // A different authenticated user gets their own customer row.
    let other = test
        .login("accounts", "rt011b@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test.post_json_as("/api/checkout", json!({}), &other).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["user"], "usr_rt011b");
    assert_eq!(reply.json()["customer"], "cus_usr_rt011b");
    assert_eq!(count_rows(test.app(), "customer").await, 2);

    test.shutdown().await;
}
