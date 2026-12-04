// id: auth-011
// source: iamelevich/pocketbase-plugin-telegram-auth
//   https://github.com/iamelevich/pocketbase-plugin-telegram-auth/blob/264ef7d749e54fb5088c93ffbcf1117d543b914e/forms/record_telegram_login.go#L383-L401
//   (MIT, 264ef7d749e54fb5088c93ffbcf1117d543b914e)
// go: the plugin creates the auth record for a first-time Telegram login in one
//     transaction, so a failed follow-up step leaves no half-created account:
//
//     saveErr := form.app.RunInTransaction(func(txApp core.App) error {
//         if authRecord == nil {
//             authRecord = core.NewRecord(form.collection)
//             authRecord.Id = core.GenerateDefaultRandomId()
//             authRecord.MarkAsNew()
//             createForm := pbForms.NewRecordUpsert(txApp, authRecord)
//             createForm.GrantSuperuserAccess()
//             form.CreateData["password"] = security.RandomString(30)
//             form.CreateData["passwordConfirm"] = form.CreateData["password"]
//             createForm.Load(form.CreateData)
//             ...
//
// rust: `RunInTransaction` maps to `RecordService::transaction`, whose
//     task-local scope routes every record operation awaited inside the future
//     through the same SQLite transaction (the documented mechanism behind
//     `/api/batch`). `forms.NewRecordUpsert` maps to the records create
//     pipeline: the scenario submits the real create request inside the
//     transaction. The scenario pins both halves of the contract: a committed
//     transaction leaves an auth record whose stored password authenticates,
//     and an aborted one leaves no row behind.
//
// Note: `RecordService::save` is the other public facade, but it cannot create
// an auth record — Go's `RecordUpsert.Load` requires the virtual
// `passwordConfirm` field, which is not a schema field and therefore never
// reaches the service's data map. Driving the create *form* inside the
// transaction is both the working and the closer mapping of
// `forms.NewRecordUpsert` (`RecordUpsert.Load` + `Submit`).

use std::sync::Arc;

use ferrobase_api::ApiError;
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_schema::Collection;
use ferrobase_testkit::TestApp;
use serde_json::{Value, json};

use crate::{boot, post_json};

use super::{create_auth_collection, login};

/// Submits PocketBase's auth-record create form for `email`.
async fn create_record_in_transaction(
    app: &TestApp,
    service: &ferrobase_api::record_service::RecordService<'_>,
    collection: &str,
    email: &str,
) -> Result<Value, ApiError> {
    let email = email.to_owned();
    let collection = collection.to_owned();
    service
        .transaction(async move {
            let reply = post_json(
                app,
                &format!("/api/collections/{collection}/records"),
                json!({
                    "email": email,
                    "password": "secret123",
                    "passwordConfirm": "secret123",
                }),
            )
            .await;
            if reply.status != 200 {
                return Err(ApiError::bad_request(format!(
                    "create inside the transaction failed: {}",
                    reply.text()
                )));
            }
            Ok(reply.json())
        })
        .await
}

#[tokio::test]
async fn auth_011_auth_record_is_created_inside_a_record_transaction() {
    let app: TestApp = boot().await;
    let collection: Arc<Collection> = create_auth_collection(&app, "members").await;
    let service = app.app().record_service();

    // Commit path: the create form runs inside the transaction scope, so the
    // record is written on the scope's connection and committed with it.
    let created =
        create_record_in_transaction(&app, &service, &collection.name, "member@corpus.local")
            .await
            .expect("the record transaction commits");
    assert_eq!(created["collectionName"], json!("members"));
    // PocketBase hides `email` from an anonymous response (`emailVisibility`
    // is false); the login below proves the address was stored/reachable.
    assert!(
        created["id"].as_str().is_some_and(|id| !id.is_empty()),
        "the pipeline assigned the record id inside the transaction"
    );

    // The row is real: the pipeline hashed the password and the auth endpoint
    // accepts it.
    let reply = login(&app, "members", "member@corpus.local", "secret123").await;
    assert_eq!(
        reply.status,
        200,
        "the transaction-created auth record can log in: {}",
        reply.text()
    );

    // Rollback path: a later error in the same scope must undo the insert.
    let rolled_back: Result<Value, ApiError> = service
        .transaction(async {
            let reply = post_json(
                &app,
                "/api/collections/members/records",
                json!({
                    "email": "rolled-back@corpus.local",
                    "password": "secret123",
                    "passwordConfirm": "secret123",
                }),
            )
            .await;
            assert_eq!(reply.status, 200, "create response: {}", reply.text());
            // PocketBase's `RunInTransaction` callback returning an error rolls
            // the whole unit back.
            Err(ApiError::bad_request("transaction aborted by the scenario"))
        })
        .await;
    assert!(
        rolled_back.is_err(),
        "the aborted transaction reports its error"
    );

    let reply = login(&app, "members", "rolled-back@corpus.local", "secret123").await;
    assert_eq!(
        reply.status,
        400,
        "the rolled-back auth record must not exist: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("Failed to authenticate."),
        "the rollback leaves no auth record behind"
    );
}
