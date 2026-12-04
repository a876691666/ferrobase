// id: rec-014
// source: pockethost/pockethost
//   https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_user_hooks.go#L24-L36
//   (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//     func registerUserHooks(app core.App) {
//         // users.bonus_instances is the sum of the user's bonus_grants (and of the previous user's, when a grant moves)
//         bonusGrantChanged := func(e *core.RecordEvent) error {
//             uid := e.Record.GetString("user")
//             recomputeBonusInstances(e.App, uid)
//             if before := e.Record.Original().GetString("user"); before != "" && before != uid {
//                 recomputeBonusInstances(e.App, before)
//             }
//             return e.Next()
//         }
//         app.OnRecordAfterCreateSuccess("bonus_grants").BindFunc(bonusGrantChanged)
//         app.OnRecordAfterUpdateSuccess("bonus_grants").BindFunc(bonusGrantChanged)
//         app.OnRecordAfterDeleteSuccess("bonus_grants").BindFunc(bonusGrantChanged)
//     }
//
// rust: the three after-success slots share one handler shape, like the Go
// closure. PocketBase's `Original().GetString("user")` maps to
// `event.original_str("user")`: the record pipeline attaches the pre-write row
// to update/delete success events, so no before-hook snapshot is needed. The
// recomputation is the same SQL aggregate the Go helper performs.

use ferrobase_api::hook_registry::{AppInstallExt, Selector};
use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// `recomputeBonusInstances`: the user's total is the sum of the grants.
async fn recompute_bonus(app: &App, user: &str) {
    app_db_execute(
        app,
        "UPDATE `users`
            SET `bonus_instances` = (
                SELECT COALESCE(SUM(`amount`), 0) FROM `bonus_grants` WHERE `user` = ?1
            )
          WHERE `id` = ?1",
        user,
    )
    .await;
}

/// `recomputeBonusInstances` for the written grant (and its previous user).
///
/// The pre-write row comes from `original_str`: it is absent on create (an
/// empty string, PocketBase's zero value) and equal to the written row on
/// delete, so the "previous owner" branch is skipped there exactly like the Go
/// version.
async fn bonus_changed(ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
    let app = ctx.app()?;
    let event = ctx.event_mut();
    let user = event.record.get_str("user");
    let previous = event.original_str("user").unwrap_or_default();
    recompute_bonus(&app, &user).await;
    if !previous.is_empty() && previous != user {
        recompute_bonus(&app, &previous).await;
    }
    Ok(())
}

/// `OnRecordAfterCreateSuccess` / `OnRecordAfterUpdateSuccess` /
/// `OnRecordAfterDeleteSuccess` for `bonus_grants`: one Go closure bound to
/// three slots, so one Rust handler carrying three stacked declarations. All
/// three slots share `RecordEvent`, which is what makes stacking legal here.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct BonusGrantHook;

#[ferrobase_hook_derive::hook(
    module = "bonus_grants",
    RecordCreateSuccess,
    tags = ["bonus_grants"],
    default
)]
#[ferrobase_hook_derive::hook(
    module = "bonus_grants",
    RecordUpdateSuccess,
    tags = ["bonus_grants"],
    default
)]
#[ferrobase_hook_derive::hook(
    module = "bonus_grants",
    RecordDeleteSuccess,
    tags = ["bonus_grants"],
    default
)]
impl Hook<RecordEvent> for BonusGrantHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        bonus_changed(ctx).await
    }
}

/// Guards the ⑤ shape in `docs/hooks/parts/06-testing.md`: `boot_with_app`
/// runs its setup closure against the whole `App` before `bootstrap()`, so a
/// module-selected declaration installed there is bound and its handler runs
/// on a real HTTP create.
#[tokio::test]
async fn rec_014_boot_with_app_installs_the_declaration_and_the_handler_runs() {
    // `setup` and `on_bootstrap` both feed this log, so the order proves the
    // setup closure really ran before the app bootstrapped.
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let setup_order = Arc::clone(&order);
    let app = boot_with_app(move |app| {
        setup_order.lock().expect("order log").push("setup");
        let bootstrap_order = Arc::clone(&setup_order);
        app.hooks_mut().on_bootstrap.bind(move |_| {
            bootstrap_order.lock().expect("order log").push("bootstrap");
            Ok(())
        });
        // The three declarations and the module selector are exactly ⑤'s; the
        // report assertion inside the closure is what proves the install ran
        // in `setup`, i.e. before the app bootstrapped.
        let report = app.install_hooks(
            &[
                &BONUS_GRANT_HOOK_RECORD_CREATE_SUCCESS_DECL,
                &BONUS_GRANT_HOOK_RECORD_UPDATE_SUCCESS_DECL,
                &BONUS_GRANT_HOOK_RECORD_DELETE_SUCCESS_DECL,
            ],
            &Selector::module("bonus_grants"),
        );
        assert_eq!(
            report.installed_ids(),
            vec!["BonusGrantHook", "BonusGrantHook", "BonusGrantHook"],
            "boot_with_app's setup must install the module before bootstrap"
        );
    })
    .await;
    assert_eq!(
        order.lock().expect("order log").as_slice(),
        ["setup", "bootstrap"],
        "boot_with_app must run the setup closure before bootstrap"
    );

    open_users_collection(
        &app,
        vec![Field::number("bonus_instances"), Field::text("name")],
    )
    .await;
    create_base(
        &app,
        "bonus_grants",
        vec![Field::text("user"), Field::number("amount")],
    )
    .await;

    // One seeded `users` row, same shape as the scenario above: the built-in
    // auth schema needs the password/tokenKey columns even though this test
    // never authenticates.
    let id = "usronecorpus001";
    app.app()
        .db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `users`
                    (`id`, `email`, `password`, `tokenKey`, `name`, `bonus_instances`)
                VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                [
                    id,
                    "usronecorpus001@corpus.local",
                    CORPUS_PASSWORD_HASH,
                    corpus_token_key(id).as_str(),
                    "One",
                ],
            )
            .map(|_| ())
        })
        .await
        .expect("seed a user row");

    let reply = post_json(
        &app,
        "/api/collections/bonus_grants/records",
        json!({"user": id, "amount": 4}),
    )
    .await;
    assert_eq!(reply.status, 200, "grant create: {}", reply.text());
    assert_eq!(
        db_i64(&app, "SELECT bonus_instances FROM users WHERE id = ?1", id).await,
        4,
        "the declaration installed in boot_with_app's setup runs for a real create"
    );
}

#[tokio::test]
async fn rec_014_recompute_bonus_instances_after_grant_writes() {
    let app = boot_with_app(move |app| {
        app.install_hooks(
            &[
                &BONUS_GRANT_HOOK_RECORD_CREATE_SUCCESS_DECL,
                &BONUS_GRANT_HOOK_RECORD_UPDATE_SUCCESS_DECL,
                &BONUS_GRANT_HOOK_RECORD_DELETE_SUCCESS_DECL,
            ],
            &Selector::module("bonus_grants"),
        );
    })
    .await;
    open_users_collection(
        &app,
        vec![Field::number("bonus_instances"), Field::text("name")],
    )
    .await;
    create_base(
        &app,
        "bonus_grants",
        vec![Field::text("user"), Field::number("amount")],
    )
    .await;

    // `users` is PocketBase's built-in auth collection, so the seeded rows also
    // carry the auth columns (`email`/`password`/`tokenKey`) the auth schema
    // requires; the scenario never authenticates as them. Ids are the 15
    // lowercase-alphanumeric characters the users `id` pattern demands.
    let seed = "INSERT INTO `users`
            (`id`, `email`, `password`, `tokenKey`, `name`, `bonus_instances`)
        VALUES (?1, ?2, ?3, ?4, ?5, 0)";
    for (id, name) in [("usronecorpus001", "One"), ("usrtwocorpus001", "Two")] {
        let email = format!("{id}@corpus.local");
        let token_key = corpus_token_key(id);
        app.app()
            .db()
            .with_write(|conn| {
                conn.execute(
                    seed,
                    [
                        id,
                        email.as_str(),
                        CORPUS_PASSWORD_HASH,
                        token_key.as_str(),
                        name,
                    ],
                )
                .map(|_| ())
            })
            .await
            .expect("seed a user row");
    }

    let reply = post_json(
        &app,
        "/api/collections/bonus_grants/records",
        json!({"user": "usronecorpus001", "amount": 2}),
    )
    .await;
    assert_eq!(reply.status, 200, "first grant: {}", reply.text());
    let first_grant = reply.json()["id"].as_str().expect("grant id").to_owned();
    assert_eq!(
        db_i64(
            &app,
            "SELECT bonus_instances FROM users WHERE id = ?1",
            "usronecorpus001"
        )
        .await,
        2,
        "the create-success hook recomputes the owner's total"
    );

    let reply = post_json(
        &app,
        "/api/collections/bonus_grants/records",
        json!({"user": "usronecorpus001", "amount": 3}),
    )
    .await;
    assert_eq!(reply.status, 200, "second grant: {}", reply.text());
    let moving_grant = reply.json()["id"].as_str().expect("grant id").to_owned();
    assert_eq!(
        db_i64(
            &app,
            "SELECT bonus_instances FROM users WHERE id = ?1",
            "usronecorpus001"
        )
        .await,
        5
    );

    // Moving a grant recomputes both the new and the previous owner.
    let reply = patch_json(
        &app,
        &format!("/api/collections/bonus_grants/records/{moving_grant}"),
        json!({"user": "usrtwocorpus001"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "move grant: {}", reply.text());
    assert_eq!(
        db_i64(
            &app,
            "SELECT bonus_instances FROM users WHERE id = ?1",
            "usronecorpus001"
        )
        .await,
        2,
        "the previous owner is recomputed from the remaining grant"
    );
    assert_eq!(
        db_i64(
            &app,
            "SELECT bonus_instances FROM users WHERE id = ?1",
            "usrtwocorpus001"
        )
        .await,
        3,
        "the new owner receives the moved grant"
    );

    let reply = delete_as(
        &app,
        &format!("/api/collections/bonus_grants/records/{first_grant}"),
        None,
    )
    .await;
    assert_eq!(reply.status, 204, "delete grant: {}", reply.text());
    assert_eq!(
        db_i64(
            &app,
            "SELECT bonus_instances FROM users WHERE id = ?1",
            "usronecorpus001"
        )
        .await,
        0,
        "deleting the last grant drops the owner's total to zero"
    );
    assert_eq!(
        db_i64(
            &app,
            "SELECT bonus_instances FROM users WHERE id = ?1",
            "usrtwocorpus001"
        )
        .await,
        3,
        "the other owner is untouched"
    );
}
