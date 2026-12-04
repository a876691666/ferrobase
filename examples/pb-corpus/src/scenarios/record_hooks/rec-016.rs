// id: rec-016
// source: pockethost/pockethost
//   https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_tokens.go#L59-L66
//   (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//     // A token without scopes would have its owner's full rights on the mothership (billing, keys, other tokens):
//     // PocketHost tokens always carry an instance scope.
//     app.OnRecordCreate(apitokens.CollectionId).BindFunc(func(e *core.RecordEvent) error {
//         if len(e.Record.GetStringSlice("scopes")) == 0 {
//             return errors.New("choose what the token may do: instances or instances:read")
//         }
//         return e.Next()
//     })
//
// rust: `app.OnRecordCreate(apitokens.CollectionId)` binds the **collection id**
// tag, which is PocketBase's `Record.HookTags()` half; Ferrobase's
// `bind_tagged` resolves the same id tag from the event record, so the scenario
// binds the deterministic `Collection::new_base` id before the collection is
// created and proves the id-tagged handler fires while a name-tagged one would
// not. `GetStringSlice("scopes")` → the record's multi-select value;
// `errors.New` is a plain handler error, so the request keeps PocketBase's
// `400 Failed to create record.` envelope and the raw text stays visible on the
// error event (the after-error slot carries the hook's error, not the
// envelope).

use ferrobase_api::hook_registry::AppInstallExt;
use ferrobase_core::Error;
use ferrobase_core::events::RecordErrorEvent;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// `Collection::new_base("apitokens").id` — PocketBase's `pbc_<crc32(base+name)>`.
///
/// `#[hook]` tags are `&'static str`, so the id tag a `bind_tagged` used to
/// compute at runtime is spelled here as the constant the checksum produces.
/// The test asserts the created collection really carries this id.
const APITOKENS_COLLECTION_ID: &str = "pbc_1625050970";

/// `OnRecordCreate(apitokens)`: a token must carry at least one scope.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct RequireScopesHook;

#[ferrobase_hook_derive::hook(
    module = "apitokens",
    RecordCreate,
    tags = ["pbc_1625050970"],
    default
)]
impl Hook<RecordEvent> for RequireScopesHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // `GetStringSlice("scopes")` accepts both the single-value and
        // the multi-value storage forms; the corpus collection declares
        // the field as a multi-select because a token may carry more
        // than one scope.
        let scopes_empty = ctx.event().record.get_relation_ids("scopes").is_empty();
        if scopes_empty {
            return Err(Error::Hook(
                "choose what the token may do: instances or instances:read".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Records the raw hook text the create error slot carries.
///
/// Stateful (it owns the observation log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct CreateErrorLogHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(module = "create-errors", RecordCreateError)]
impl Hook<RecordErrorEvent> for CreateErrorLogHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordErrorEvent>) -> Result<(), Error> {
        let raw = ctx.event().error.clone();
        self.log.lock().expect("error log").push(raw);
        Ok(())
    }
}

#[tokio::test]
async fn rec_016_require_scopes_on_api_token_create() {
    // The base-collection id is the name checksum, so it is known before boot.
    let tokens = Collection::new_base("apitokens");
    let tokens_id = tokens.id.clone();
    let tokens_id_for_assert = tokens_id.clone();
    assert_eq!(
        tokens_id, APITOKENS_COLLECTION_ID,
        "the id-tagged declaration must name the checksummed collection id"
    );
    let raw_errors: Log<String> = Arc::default();
    let create_errors = Arc::clone(&raw_errors);
    let app = boot_with_app(move |app| {
        app.install_hooks(
            &[&REQUIRE_SCOPES_HOOK_RECORD_CREATE_DECL],
            &ferrobase_api::hook_registry::Selector::tag(APITOKENS_COLLECTION_ID),
        );
        create_error_log_hook_with_instance_record_create_error(
            app.hooks_mut(),
            CreateErrorLogHook { log: create_errors },
        );
    })
    .await;
    let collection = create_base(
        &app,
        "apitokens",
        vec![Field::select("scopes", ["instances", "instances:read"], 2)],
    )
    .await;
    assert_eq!(
        collection.id, tokens_id_for_assert,
        "the id-tagged binding targets the created collection"
    );
    create_base(&app, "other", vec![Field::text("name")]).await;

    // No scopes: the id-tagged hook aborts the create.
    let reply = post_json(
        &app,
        "/api/collections/apitokens/records",
        json!({"scopes": []}),
    )
    .await;
    assert_eq!(reply.status, 400, "empty scopes: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("Failed to create record."),
        "a plain hook error keeps PocketBase's create envelope"
    );
    assert_eq!(
        take(&raw_errors),
        vec!["choose what the token may do: instances or instances:read".to_owned()],
        "the after-error event carries the raw hook text"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM apitokens").await,
        0,
        "the rejected token must not persist"
    );

    // One scope satisfies the hook.
    let reply = post_json(
        &app,
        "/api/collections/apitokens/records",
        json!({"scopes": ["instances"]}),
    )
    .await;
    assert_eq!(reply.status, 200, "scoped token: {}", reply.text());
    assert_eq!(reply.json()["scopes"], json!(["instances"]));

    // The id tag only matches `apitokens`; another collection is untouched.
    let reply = post_json(
        &app,
        "/api/collections/other/records",
        json!({"name": "not a token"}),
    )
    .await;
    assert_eq!(reply.status, 200, "other collection: {}", reply.text());
    assert_eq!(
        take(&raw_errors).len(),
        1,
        "the hook must not fire for other collections"
    );
}
