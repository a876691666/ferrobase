// id: set-010
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase
//   (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// path: core/record_model_superusers.go:87-111
// go:
//   collectionSaveHandler := &hook.Handler[*CollectionEvent]{
//       Id: "pbSuperusersCollectionSaveExec",
//       Func: func(e *CollectionEvent) error {
//           // don't allow name change even if executed with SaveNoValidate
//           e.Collection.Name = CollectionNameSuperusers
//           // for now don't allow superusers OAuth2 since we don't want
//           // to accidentally create a new superuser by just OAuth2 signin
//           e.Collection.OAuth2.Enabled = false
//           e.Collection.OAuth2.Providers = nil
//           // force password auth
//           e.Collection.PasswordAuth.Enabled = true
//           // for superusers we don't allow for now standalone OTP auth and always require to be combined with MFA
//           if e.Collection.OTP.Enabled {
//               e.Collection.MFA.Enabled = true
//           }
//           return e.Next()
//       },
//       Priority: 99,
//   }
//   app.OnCollectionCreateExecute(CollectionNameSuperusers).Bind(collectionSaveHandler)
//   app.OnCollectionUpdateExecute(CollectionNameSuperusers).Bind(collectionSaveHandler)
//
// Mapping: `OnCollectionCreateExecute`/`OnCollectionUpdateExecute` tagged
// `_superusers` → `hooks.on_collection_create_execute` /
// `on_collection_update_execute` with `bind_tagged("_superusers", 99, ..)`; the
// execute stage is where a mutation is persisted ("force a field after
// validation"), exactly like Go's `OnModel*Execute`.
// Not reachable through the HTTP API: renaming a system collection is already
// rejected by `Collection::validate_update` (validation_system_name_change)
// before the execute stage, so the name-forcing half of the handler cannot be
// observed on this path; the OAuth2/password-auth forcing is.

use std::sync::Arc;

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{CollectionAction, CollectionEvent, Error};
use serde_json::json;

use super::{Corpus, Log, read_collection, take};

/// PocketBase's `pbSuperusersCollectionSaveExec`: forces password auth on and
/// OAuth2 off for the `_superusers` collection at the execute stage.
///
/// The Go source binds **one** `collectionSaveHandler` value to two slots, but
/// `Hook<CollectionEvent>` can only be implemented once per Rust type, so the
/// body is a free function and each slot gets its own wrapper struct.
async fn force_superusers_options(
    ctx: &mut Ctx<'_, CollectionEvent>,
    log: &Log<String>,
) -> Result<(), Error> {
    let action = match ctx.event().action {
        CollectionAction::Create => "create",
        CollectionAction::Update => "update",
        CollectionAction::Delete => "delete",
    };
    let collection_name = ctx.event().collection.name.clone();
    log.lock()
        .expect("superusers save log")
        .push(format!("{action}:{collection_name}"));
    {
        let options = ctx
            .event_mut()
            .collection
            .options
            .as_auth_mut()
            .expect("_superusers is an auth collection");
        options.oauth2.enabled = false;
        options.oauth2.providers = None;
        options.password_auth.enabled = true;
    }
    ctx.next().await
}

/// The `OnCollectionCreateExecute` half of PocketBase's shared save handler.
struct CollectionCreateSaveHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "set-010",
    CollectionCreateExecute,
    tags = ["_superusers"],
    priority = 99
)]
impl Hook<CollectionEvent> for CollectionCreateSaveHook {
    async fn call(&self, ctx: &mut Ctx<'_, CollectionEvent>) -> Result<(), Error> {
        force_superusers_options(ctx, &self.log).await
    }
}

/// The `OnCollectionUpdateExecute` half of PocketBase's shared save handler.
struct CollectionUpdateSaveHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "set-010",
    CollectionUpdateExecute,
    tags = ["_superusers"],
    priority = 99
)]
impl Hook<CollectionEvent> for CollectionUpdateSaveHook {
    async fn call(&self, ctx: &mut Ctx<'_, CollectionEvent>) -> Result<(), Error> {
        force_superusers_options(ctx, &self.log).await
    }
}

#[tokio::test]
async fn superusers_collection_save_execute_forces_the_auth_options() {
    let seen: Log<String> = Log::default();
    let create_log = Arc::clone(&seen);
    let update_log = Arc::clone(&seen);

    let corpus = Corpus::boot_app(move |app| {
        // PocketBase registers the same handler on both execute slots with
        // priority 99, so a plugin bound at the default priority cannot undo it.
        collection_create_save_hook_with_instance_collection_create_execute(
            app.hooks_mut(),
            CollectionCreateSaveHook { log: create_log },
        );
        collection_update_save_hook_with_instance_collection_update_execute(
            app.hooks_mut(),
            CollectionUpdateSaveHook { log: update_log },
        );
    })
    .await;

    // An admin UI payload that would turn OAuth2 sign-in on and password auth
    // off is forced back to PocketBase's invariants at the execute stage. The
    // collection API flattens `AuthOptions` into top-level keys, so the payload
    // and the response use `passwordAuth` / `oauth2`, not `options.*`.
    let reply = corpus
        .patch(
            "/api/collections/_superusers",
            json!({
                "oauth2": {"enabled": true},
                "passwordAuth": {"enabled": false},
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "update _superusers: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["passwordAuth"]["enabled"], true,
        "password auth must be forced back on: {body}"
    );
    assert_eq!(
        body["oauth2"]["enabled"], false,
        "OAuth2 must be forced off: {body}"
    );
    assert_eq!(
        body["oauth2"]["providers"],
        json!([]),
        "providers must be cleared along with the flag: {body}"
    );

    // The mutation is persisted, not just rendered: a fresh read and the cache
    // both see the forced options.
    let stored = read_collection(&corpus, "_superusers").await;
    assert_eq!(stored["passwordAuth"]["enabled"], true);
    assert_eq!(stored["oauth2"]["enabled"], false);
    let cached = corpus
        .app
        .app()
        .collection("_superusers")
        .expect("_superusers is cached");
    let auth = cached.options.as_auth().expect("auth options");
    assert!(auth.password_auth.enabled);
    assert!(!auth.oauth2.enabled);
    assert!(auth.oauth2.providers.is_none());

    assert_eq!(
        take(&seen),
        vec!["update:_superusers".to_owned()],
        "only the update execute slot fires for a PATCH"
    );
}
