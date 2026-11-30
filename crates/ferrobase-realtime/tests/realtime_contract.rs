//! External contract tests: everything below uses only the public API, the way
//! `ferrobase-api` will consume the crate.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use ferrobase_realtime::{
    AuthIdentity, Broker, BrokerError, Client, ClientSession, Message, PB_CONNECT, SessionExpiry,
    SlowClientPolicy, SubscribeForm, SubscriptionOptions, Topic, ValidationError,
    record_broadcast_prefixes,
};

type TestResult = Result<(), Box<dyn Error>>;

#[tokio::test(start_paused = true)]
async fn end_to_end_connect_subscribe_broadcast() -> TestResult {
    let broker = Arc::new(Broker::new());
    let client = Client::new().shared();

    // 1. GET /api/realtime: register and fire PB_CONNECT.
    broker.register(Arc::clone(&client));
    let mut messages = client.take_receiver().ok_or("receiver already taken")?;
    client.send(Message::pb_connect(client.id()))?;

    let connect = messages.recv().await.ok_or("missing PB_CONNECT")?;
    assert_eq!(connect.name, PB_CONNECT);
    assert_eq!(
        String::from_utf8(connect.data.to_vec())?,
        format!(r#"{{"clientId":"{}"}}"#, client.id())
    );

    // 2. POST /api/realtime: validate and apply the subscription list.
    let form = SubscribeForm::from_json(
        format!(
            r#"{{"clientId":"{}","subscriptions":["users/rec1","@oauth2"]}}"#,
            client.id()
        )
        .as_bytes(),
    )?;
    let validated = form.into_validated()?;
    let (client_id, subscriptions) = validated.into_parts();
    broker.update_subscriptions(&client_id, &subscriptions, None)?;
    assert_eq!(client.subscription_count(), 2);

    // 3. Record broadcast: only the matching subscription receives it, and the
    //    SSE event name is the raw subscription string.
    let prefixes = record_broadcast_prefixes("users_col_id", "users", "rec1");
    let record_prefix = prefixes.first().ok_or("missing prefix")?;
    let report = broker
        .broadcast(
            record_prefix,
            br#"{"record":{"id":"rec1"},"action":"create"}"#.to_vec(),
            SlowClientPolicy::Drop,
        )
        .await;
    assert_eq!(report.delivered, 1);
    assert_eq!(report.matched_clients, 1);

    let record_message = messages.recv().await.ok_or("missing record message")?;
    assert_eq!(record_message.name, "users/rec1");

    // 4. Framing is byte-exact and includes the client id as the SSE id.
    let frame = record_message.to_sse_bytes(client.id());
    assert_eq!(
        String::from_utf8(frame.to_vec())?,
        format!(
            "id:{}\nevent:users/rec1\ndata:{{\"record\":{{\"id\":\"rec1\"}},\"action\":\"create\"}}\n\n",
            client.id()
        )
    );

    // 5. `@oauth2` is its own topic and is not delivered to record subscribers.
    let oauth2_report = broker
        .broadcast_topic(
            &Topic::oauth2(),
            br#"{"code":"c","state":"s"}"#.to_vec(),
            SlowClientPolicy::Drop,
        )
        .await;
    assert_eq!(oauth2_report.delivered, 1);
    assert_eq!(
        messages.recv().await.ok_or("missing oauth2 message")?.name,
        "@oauth2"
    );

    Ok(())
}

#[tokio::test(start_paused = true)]
async fn connection_loop_drives_session_timers_and_unregisters() -> TestResult {
    let broker = Arc::new(Broker::new());
    let client = Client::new().shared();
    client.subscribe(["users/rec1"]);
    broker.register(Arc::clone(&client));

    let mut messages = client.take_receiver().ok_or("receiver already taken")?;
    let mut session = ClientSession::defaults();

    let driver_broker = Arc::clone(&broker);
    let driver_client = Arc::clone(&client);
    let driver = tokio::spawn(async move {
        let mut delivered = Vec::new();

        let expiry = loop {
            tokio::select! {
                expiry = session.wait_expiry() => break expiry,
                message = messages.recv() => match message {
                    Some(message) => {
                        delivered.push(String::from_utf8_lossy(&message.data).into_owned());
                        session.touch();
                    }
                    None => break None,
                },
                () = driver_client.closed() => break None,
            }
        };

        driver_broker.unregister(driver_client.id());
        (delivered, expiry)
    });

    // Let the driver task start and block on select.
    tokio::task::yield_now().await;

    broker
        .broadcast("users/rec1?", b"hello".to_vec(), SlowClientPolicy::Drop)
        .await;
    tokio::task::yield_now().await;

    // Idle timeout (5 minutes) ends the connection.
    tokio::time::advance(Duration::from_secs(5 * 60 + 1)).await;

    let (delivered, expiry) = driver.await?;
    assert_eq!(delivered, vec!["hello".to_owned()]);
    assert_eq!(expiry, Some(SessionExpiry::IdleTimeout));
    assert_eq!(broker.total_clients(), 0);
    assert!(client.is_discarded());

    Ok(())
}

#[tokio::test]
async fn subscribe_form_errors_are_typed_for_the_api_layer() {
    let empty = SubscribeForm::from_json(br#"{"subscriptions":[]}"#).expect("parse");
    let error = empty.validate().expect_err("clientId required");
    assert!(matches!(error, ValidationError::ClientIdRequired));
    assert_eq!(
        (error.field(), error.code(), error.status()),
        ("clientId", "validation_required", 400)
    );

    let too_many = SubscribeForm::new(
        "abc",
        (0..1_001).map(|index| format!("topic{index}")).collect(),
    );
    assert!(matches!(
        too_many.validate(),
        Err(ValidationError::TooManySubscriptions { len: 1_001 })
    ));
}

#[test]
fn subscription_options_are_parsed_from_the_public_type() {
    let client = Client::new();
    client.subscribe([
        r#"users/rec1?options={"query":{"filter":"verified=true"},"headers":{"X-Token":"t"}}"#,
    ]);

    let subscriptions: std::collections::HashMap<String, SubscriptionOptions> =
        client.subscriptions();
    let (topic, options) = subscriptions.iter().next().expect("one subscription");
    assert!(topic.starts_with("users/rec1?options="));
    assert_eq!(
        options.query.get("filter").map(String::as_str),
        Some("verified=true")
    );
    assert_eq!(
        options.headers.get("x_token").map(String::as_str),
        Some("t")
    );
}

#[test]
fn auth_transitions_and_broker_errors_are_public() {
    let broker = Broker::new();
    let client = Client::new().shared();
    broker.register(Arc::clone(&client));
    broker
        .update_subscriptions(client.id(), &[], Some(AuthIdentity::new("users", "user1")))
        .expect("guest upgrade");

    let error = broker
        .update_subscriptions(client.id(), &[], Some(AuthIdentity::new("users", "user2")))
        .expect_err("auth mismatch");
    assert!(matches!(error, BrokerError::AuthMismatch));
    assert_eq!(error.status(), 403);

    // Different collection with the same record id is a different auth.
    let error = broker
        .update_subscriptions(
            client.id(),
            &[],
            Some(AuthIdentity::new("other_users", "user1")),
        )
        .expect_err("same id in another collection must not match");
    assert!(matches!(error, BrokerError::AuthMismatch));

    let missing = broker.client_by_id("missing").expect_err("unknown client");
    assert_eq!(missing.status(), 404);
}

#[cfg(feature = "axum")]
#[tokio::test(start_paused = true)]
async fn axum_body_is_available_through_the_public_api() -> TestResult {
    use ferrobase_realtime::{RealtimeSse, sse_response_headers};
    use http_body_util::BodyExt;

    let broker = Arc::new(Broker::new());
    let client = Client::new().shared();

    let stream = RealtimeSse::connect(Arc::clone(&broker), Arc::clone(&client))?;
    let headers = sse_response_headers();
    assert_eq!(headers["content-type"], "text/event-stream");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["x-accel-buffering"], "no");

    let mut body = stream.into_body();
    let frame = body.frame().await.ok_or("missing frame")??;
    let data = frame.into_data().map_err(|_| "expected data frame")?;
    let text = String::from_utf8(data.to_vec())?;

    assert!(text.starts_with(&format!(
        "id:{}\nevent:PB_CONNECT\ndata:{{\"clientId\":\"",
        client.id()
    )));

    drop(body);
    assert_eq!(broker.total_clients(), 0);
    Ok(())
}
