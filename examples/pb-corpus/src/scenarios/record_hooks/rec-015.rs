// id: rec-015
// source: pockethost/pockethost
//   https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_owners.go#L190-L206
//   (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//     // in the user's delete transaction, before the owner rows' cascade removes the link
//     app.OnRecordDelete("users").BindFunc(func(e *core.RecordEvent) error {
//         rows, err := e.App.FindAllRecords("instance_owners", dbx.HashExp{"user": e.Record.Id})
//         if err != nil {
//             return err
//         }
//         for _, row := range rows {
//             inst, err := e.App.FindRecordById("instances", row.GetString("instance"))
//             if err != nil {
//                 continue // already gone
//             }
//             if err := e.App.Delete(inst); err != nil {
//                 return fmt.Errorf("delete the user's instance %s: %w", inst.Id, err)
//             }
//         }
//         return e.Next()
//     })
//
// rust: `OnRecordDelete("users")` → `hooks.on_record_delete` tagged `users`; the
// before event carries only the target id (the group docs list the payloads),
// which is all the handler needs. `FindAllRecords` becomes a SQL read over
// `instance_owners`, `FindRecordById` a `RecordService::find_by_id`, and
// `e.App.Delete` a `RecordService::delete` — the same shared delete pipeline
// the HTTP endpoint uses, so the instances get the normal relation cascade.
// Deviation to note: Ferrobase's `on_record_delete` fires before the delete
// transaction opens, so the cascade is not atomic with the user delete the way
// Go's in-transaction handler is; the success path is identical, which is what
// the scenario asserts.

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// `OnRecordDelete("users")`: delete the user's instances before the row goes.
///
/// Stateful (it owns the cascade log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct OwnedInstancesCascadeHook {
    /// The instance ids each delete cascaded, sorted per delete.
    log: Log<Vec<String>>,
}

#[ferrobase_hook_derive::hook(
    module = "users",
    RecordDelete,
    tags = ["users"]
)]
impl Hook<RecordEvent> for OwnedInstancesCascadeHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let app = ctx.app()?;
        let id = ctx.event().record.id().to_owned();
        let rows = app_db_string_column(
            &app,
            "SELECT `instance` FROM `instance_owners` WHERE `user` = ?1",
            &id,
        )
        .await;
        let mut deleted = Vec::new();
        if let Some(instances) = app.collection("instances") {
            for instance_id in rows {
                let record = app
                    .record_service()
                    .find_by_id(&instances, &instance_id)
                    .await
                    .ok()
                    .flatten();
                // `err != nil { continue }`: already gone.
                let Some(record) = record else {
                    continue;
                };
                if let Err(error) = app.record_service().delete(&record, None).await {
                    return Err(Error::Hook(format!(
                        "delete the user's instance {instance_id}: {}",
                        error.message
                    )));
                }
                deleted.push(instance_id);
            }
        }
        deleted.sort_unstable();
        self.log.lock().expect("cascade log").push(deleted);
        Ok(())
    }
}

#[tokio::test]
async fn rec_015_delete_owned_instances_when_a_user_is_deleted() {
    let cascaded: Log<Vec<String>> = Arc::default();
    let log = Arc::clone(&cascaded);
    let app = boot_with_app(move |app| {
        owned_instances_cascade_hook_with_instance_record_delete(
            app.hooks_mut(),
            OwnedInstancesCascadeHook { log },
        );
    })
    .await;
    open_users_collection(&app, vec![]).await;
    create_base(
        &app,
        "instances",
        vec![Field::text("name"), Field::text("owner")],
    )
    .await;
    create_base(
        &app,
        "instance_owners",
        vec![Field::text("user"), Field::text("instance")],
    )
    .await;

    // The built-in `users` collection demands 15 lowercase-alphanumeric
    // characters for `id` and 30..=60 for `tokenKey`, so the seeded rows follow
    // its schema; the auth columns exist because the collection is an auth one.
    let owner = "usrownercorpus1";
    let other = "usrothercorpus1";
    let owner_token_key = corpus_token_key(owner);
    let other_token_key = corpus_token_key(other);
    app.app()
        .db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `users`
                    (`id`, `email`, `password`, `tokenKey`, `name`)
                 VALUES (?1, 'owner@corpus.local', ?3, ?4, 'Owner'),
                        (?2, 'other@corpus.local', ?3, ?5, 'Other')",
                [
                    owner,
                    other,
                    CORPUS_PASSWORD_HASH,
                    owner_token_key.as_str(),
                    other_token_key.as_str(),
                ],
            )
            .map(|_| ())
        })
        .await
        .expect("seed users");
    app.app()
        .db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `instances` (`id`, `name`, `owner`)
                 VALUES ('inst_rec015_a', 'a', ?1), ('inst_rec015_b', 'b', ?1), ('inst_rec015_c', 'c', ?2)",
                [owner, other],
            )
            .map(|_| ())
        })
        .await
        .expect("seed instances");
    app.app()
        .db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `instance_owners` (`id`, `user`, `instance`)
                 VALUES ('own_a', ?1, 'inst_rec015_a'), ('own_b', ?1, 'inst_rec015_b'), ('own_c', ?2, 'inst_rec015_c')",
                [owner, other],
            )
            .map(|_| ())
        })
        .await
        .expect("seed owner links");

    let reply = delete_as(
        &app,
        &format!("/api/collections/users/records/{owner}"),
        None,
    )
    .await;
    assert_eq!(reply.status, 204, "delete user: {}", reply.text());

    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM users").await,
        1,
        "only the deleted user is gone"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM instances").await,
        1,
        "the deleted user's instances are gone, the other user's is not"
    );
    assert_eq!(
        db_first_string(&app, "SELECT id FROM instances")
            .await
            .as_deref(),
        Some("inst_rec015_c"),
        "the surviving instance belongs to the other user"
    );
    assert_eq!(
        take(&cascaded),
        vec![vec!["inst_rec015_a".to_owned(), "inst_rec015_b".to_owned(),]],
        "the handler cascaded exactly the deleted user's instances"
    );

    // The second user's own cascade behaves the same way.
    let reply = delete_as(
        &app,
        &format!("/api/collections/users/records/{other}"),
        None,
    )
    .await;
    assert_eq!(reply.status, 204, "delete user: {}", reply.text());
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM instances").await,
        0,
        "no instance outlives its owner"
    );
    assert_eq!(
        take(&cascaded),
        vec![
            vec!["inst_rec015_a".to_owned(), "inst_rec015_b".to_owned()],
            vec!["inst_rec015_c".to_owned()],
        ]
    );
}
