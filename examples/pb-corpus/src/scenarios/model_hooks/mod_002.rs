// id: mod-002
// source: spinspire/pocketbase-sveltekit-starter https://github.com/spinspire/pocketbase-sveltekit-starter/blob/66f6dee6a22f5a604e5376848ea0f5408be1a344/pb/hooks/hooks.go#L19-L43
// license: MIT, commit 66f6dee6a22f5a604e5376848ea0f5408be1a344
//
// go (quoted verbatim, MIT, ≤25 lines, selected lines 19-35):
//
//	func Register(app *pocketbase.PocketBase) {
//		modelHandler := func(event string) func(e *core.ModelEvent) error {
//			return func(e *core.ModelEvent) error {
//				table := e.Model.TableName()
//				// we don't want to executeEventActions if the event is a system event (e.g. "_collections" changes)
//				if record, ok := e.Model.(*core.Record); ok {
//					if table == "hooks" {
//						log.Println("'hooks' collection changed. Unloading.")
//						hookRowsMap = nil // just set it to nil and it will get re-loaded the next time it is needed
//					} else {
//						executeEventActions(app, event, table, record)
//					}
//				} else {
//					log.Println("Skipping executeEventActions for table:", table)
//				}
//				return e.Next()
//			}
//		}
//
// Behaviour: one generic handler is bound to every model after-success slot; a
// `hooks` row change reloads the cached hook rows, any other record write runs
// the event actions, and every non-record model is skipped.
//
// Ferrobase mapping: `on_model_after_{create,update,delete}_success` fire for
// record writes and for collection saves (`ModelValue::Collection`) and
// request-log rows (`ModelValue::Other`); the same three branches are asserted.
// PocketBase binds the record success proxy at priority `-99` on the model
// chain (`core/record_model.go:112`, `tools/hook/hook.go:98-100`), so the
// record success slot fires first and the model after-success slot second; the
// recorded create order pins that too.

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, ModelEvent, ModelValue, RecordEvent};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base};

use super::{Log, delete, patch_json, push, seed, snapshot};

/// The observation line one generic model write produces.
///
/// PocketBase binds one `modelHandler(event string)` closure to all three
/// after-success slots; the closure body is identical apart from the event
/// name, so it lives here and each handler below supplies its own name.
fn model_write_line(event_name: &str, model: &ModelValue) -> String {
    match model {
        // PocketBase's `hooks` branch: unload the cache instead of running the
        // event actions.
        ModelValue::Record(record) if record.collection().name == "hooks" => {
            "reload:hooks".to_owned()
        }
        ModelValue::Record(record) => {
            format!("{event_name}:{}:{}", record.collection().name, record.id())
        }
        // Every non-`*core.Record` model is skipped.
        other => format!("skip:{}", other.table_name()),
    }
}

/// The `insert` arm of the generic model handler.
///
/// One struct per slot: `Hook<ModelEvent>` can be implemented once per type, so
/// binding the same body to three slots needs three types.
struct ModelWriteCreateHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(module = "mod_002", ModelAfterCreateSuccess)]
impl Hook<ModelEvent> for ModelWriteCreateHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        push(&self.log, model_write_line("insert", &ctx.event().model));
        Ok(())
    }
}

/// The `update` arm of the generic model handler.
struct ModelWriteUpdateHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(module = "mod_002", ModelAfterUpdateSuccess)]
impl Hook<ModelEvent> for ModelWriteUpdateHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        push(&self.log, model_write_line("update", &ctx.event().model));
        Ok(())
    }
}

/// The `delete` arm of the generic model handler.
struct ModelWriteDeleteHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(module = "mod_002", ModelAfterDeleteSuccess)]
impl Hook<ModelEvent> for ModelWriteDeleteHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        push(&self.log, model_write_line("delete", &ctx.event().model));
        Ok(())
    }
}

/// The record-side success proxy that must fire before the model slot.
struct RecordCreateSuccessHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "mod_002",
    RecordCreateSuccess,
    tags = ["posts"]
)]
impl Hook<RecordEvent> for RecordCreateSuccessHook {
    async fn call(&self, _ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        push(&self.log, "record-create-success");
        Ok(())
    }
}

#[tokio::test]
async fn mod_002_record_every_model_write_and_skip_system_models() {
    let seen: Log = Log::default();
    let hook_log = seen.clone();
    let app = boot_with_app(move |app| {
        model_write_create_hook_with_instance_model_after_create_success(
            app.hooks_mut(),
            ModelWriteCreateHook {
                log: hook_log.clone(),
            },
        );
        model_write_update_hook_with_instance_model_after_update_success(
            app.hooks_mut(),
            ModelWriteUpdateHook {
                log: hook_log.clone(),
            },
        );
        model_write_delete_hook_with_instance_model_after_delete_success(
            app.hooks_mut(),
            ModelWriteDeleteHook {
                log: hook_log.clone(),
            },
        );
        record_create_success_hook_with_instance_record_create_success(
            app.hooks_mut(),
            RecordCreateSuccessHook { log: hook_log },
        );
    })
    .await;

    create_base(&app, "hooks", vec![Field::text("title")]).await;
    create_base(&app, "posts", vec![Field::text("title")]).await;
    // The setup above is model traffic of its own; start the observation from
    // the record writes this scenario is about.
    seen.lock().expect("observation log").clear();

    // A `hooks` row change reloads the cache and runs no event actions.
    let hooks_id = seed(&app, "hooks", json!({"title": "rule"})).await;
    let reply = patch_json(
        &app,
        &format!("/api/collections/hooks/records/{hooks_id}"),
        json!({"title": "rule two"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "hooks update: {}",
        reply.text()
    );
    let reply = delete(&app, &format!("/api/collections/hooks/records/{hooks_id}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NO_CONTENT,
        "hooks delete: {}",
        reply.text()
    );
    let reloads: Vec<String> = snapshot(&seen)
        .into_iter()
        .filter(|line| line == "reload:hooks")
        .collect();
    assert_eq!(
        reloads,
        ["reload:hooks", "reload:hooks", "reload:hooks"],
        "every hooks row change must take the reload branch"
    );

    // Any other record write runs the event actions.
    seen.lock().expect("observation log").clear();
    let id = seed(&app, "posts", json!({"title": "one"})).await;
    let reply = patch_json(
        &app,
        &format!("/api/collections/posts/records/{id}"),
        json!({"title": "two"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "post update: {}",
        reply.text()
    );
    let reply = delete(&app, &format!("/api/collections/posts/records/{id}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NO_CONTENT,
        "post delete: {}",
        reply.text()
    );
    let record_lines: Vec<String> = snapshot(&seen)
        .into_iter()
        .filter(|line| !line.starts_with("skip:"))
        .collect();
    assert_eq!(
        record_lines,
        [
            "record-create-success".to_owned(),
            format!("insert:posts:{id}"),
            format!("update:posts:{id}"),
            format!("delete:posts:{id}"),
        ],
        "each model write must be observed once, after the record success slot"
    );

    // A collection save is a `ModelValue::Collection`: the handler must skip it.
    seen.lock().expect("observation log").clear();
    create_base(&app, "watched", vec![Field::text("title")]).await;
    assert!(
        snapshot(&seen).iter().any(|line| line == "skip:watched"),
        "a collection model must take the skip branch: {:?}",
        snapshot(&seen)
    );

    // An arbitrary internal table goes through the same generic model slots.
    seen.lock().expect("observation log").clear();
    app.app()
        .write_other_model(
            "request_cache",
            json!({"id": "row1", "value": "cached"}),
            ferrobase_core::ModelAction::Create,
            || async { Ok(()) },
        )
        .await
        .expect("write an arbitrary model");
    assert!(
        snapshot(&seen)
            .iter()
            .any(|line| line == "skip:request_cache"),
        "a non-record model must take the skip branch: {:?}",
        snapshot(&seen)
    );
}
