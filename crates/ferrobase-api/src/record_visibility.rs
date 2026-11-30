//! Record visibility serialization.
//!
//! Mirrors PocketBase's `core.Record.PublicExport` and
//! `apis.autoResolveRecordsFlags` (`apis/record_helpers.go`):
//!
//! - schema fields marked `hidden` are omitted for guests and regular users;
//!   superusers see them;
//! - `password` and `tokenKey` are never exported for auth collections;
//! - the auth `email` field is exported only when the record's
//!   `emailVisibility` is enabled, or the viewer is the record owner, a
//!   collection manager (the `manageRule` matches), or a superuser.
//!
//! Realtime events use the exact same serialization as the HTTP record
//! endpoints; the per-subscription viewer decides what is visible. This is the
//! single place that answers "may this field reach this client?" so a hidden
//! field can never leak through one transport while being masked on another.

use std::collections::HashSet;

use ferrobase_core::App;
use ferrobase_schema::{Collection, CollectionType, FieldType};
use serde_json::{Map, Value};

use crate::auth::AuthContext;

/// Helper key PocketBase adds to the record export after the schema fields
/// (`PublicExport` also always adds `collectionId`/`collectionName`; those are
/// derived from the collection rather than copied from the raw row).
const EXPAND_KEY: &str = "expand";

/// The visibility rules one record is serialized with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecordVisibility {
    /// Go's `requestInfo.HasSuperuserAuth()`: exports hidden fields.
    pub(crate) is_superuser: bool,
    /// Go's `record.IgnoreEmailVisibility(true)`: exports the auth `email`
    /// field even when `emailVisibility` is disabled.
    pub(crate) allow_email: bool,
}

impl RecordVisibility {
    /// Visibility for the authenticated record itself (auth responses always
    /// expose the owner's email; superusers also see hidden fields).
    pub(crate) fn owner(is_superuser: bool) -> Self {
        Self {
            is_superuser,
            allow_email: true,
        }
    }
}

/// Serializes one record for the given viewer.
///
/// The result contains only schema fields the viewer may see plus PocketBase's
/// `collectionId`/`collectionName`/`expand` helpers. Never fails: when the
/// `manageRule` lookup errors the email is treated as hidden (fail closed).
pub(crate) async fn visible_record(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    auth: Option<&AuthContext>,
    request: Option<&crate::records::RequestInfo>,
) -> Map<String, Value> {
    let records = std::slice::from_ref(record);
    visible_records(app, collection, records, auth, request)
        .await
        .pop()
        .unwrap_or_default()
}

/// Batch variant of [`visible_record`] used by the list endpoint.
///
/// The `manageRule` is evaluated once for all candidate ids (Go issues one
/// query for the whole page).
pub(crate) async fn visible_records(
    app: &App,
    collection: &Collection,
    records: &[Map<String, Value>],
    auth: Option<&AuthContext>,
    request: Option<&crate::records::RequestInfo>,
) -> Vec<Map<String, Value>> {
    let is_superuser = is_superuser(auth);

    if !is_superuser && is_auth_collection(collection) {
        let managed = managed_ids(app, collection, records, auth, request).await;
        return records
            .iter()
            .map(|record| {
                let allow_email = email_visible(collection, record, auth, &managed);
                apply(
                    collection,
                    record,
                    RecordVisibility {
                        is_superuser,
                        allow_email,
                    },
                )
            })
            .collect();
    }

    records
        .iter()
        .map(|record| {
            apply(
                collection,
                record,
                RecordVisibility {
                    is_superuser,
                    allow_email: is_superuser,
                },
            )
        })
        .collect()
}

/// Applies the visibility rules to one record without additional lookups.
///
/// This is the synchronous core of Go's `PublicExport`:
/// - only schema fields are exported (plus the helper keys);
/// - `hidden` fields are skipped unless `.is_superuser`;
/// - auth collections never export `password`/`tokenKey`;
/// - the auth `email` is skipped unless `.allow_email`.
pub(crate) fn apply(
    collection: &Collection,
    record: &Map<String, Value>,
    visibility: RecordVisibility,
) -> Map<String, Value> {
    let mut output = Map::with_capacity(collection.fields.len() + 3);

    for field in &collection.fields {
        if field.hidden && !visibility.is_superuser {
            continue;
        }
        // Go's `PasswordField` getter returns the (cleared) *plain* value, never
        // the stored bcrypt hash, for every password-type field. Serializing the
        // hash here would both diverge from PocketBase and leak credentials.
        if field.field_type == FieldType::Password {
            output.insert(field.name.clone(), Value::String(String::new()));
            continue;
        }
        if let Some(value) = record.get(&field.name) {
            output.insert(field.name.clone(), value.clone());
        }
    }

    // `PublicExport` always adds the collection reference fields.
    output.insert(
        "collectionId".to_owned(),
        Value::String(collection.id.clone()),
    );
    output.insert(
        "collectionName".to_owned(),
        Value::String(collection.name.clone()),
    );
    if let Some(expand) = record.get(EXPAND_KEY) {
        output.insert(EXPAND_KEY.to_owned(), expand.clone());
    }

    if is_auth_collection(collection) {
        // `PublicExport` always deletes these, even for superusers.
        output.remove("password");
        output.remove("tokenKey");

        if !visibility.allow_email {
            output.remove("email");
        }
    }

    output
}

/// Applies owner visibility to an auth response record.
///
/// Go's `recordAuthResponse` unhides every field for superusers and always
/// calls `IgnoreEmailVisibility(true)` for the authenticated record.
pub(crate) fn visible_record_for_owner(
    collection: &Collection,
    record: &Map<String, Value>,
    is_superuser: bool,
) -> Map<String, Value> {
    apply(collection, record, RecordVisibility::owner(is_superuser))
}

/// Whether the viewer may see the record's auth `email` field.
fn email_visible(
    collection: &Collection,
    record: &Map<String, Value>,
    auth: Option<&AuthContext>,
    managed: &HashSet<String>,
) -> bool {
    if !is_auth_collection(collection) {
        return true;
    }

    if is_superuser(auth) {
        return true;
    }

    // `emailVisibility=true` makes the email public for every viewer.
    if record
        .get("emailVisibility")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }

    let Some(auth) = auth else {
        return false;
    };
    let record_id = record.get("id").and_then(Value::as_str).unwrap_or_default();

    // Go's `mappedRecords[requestInfo.Auth.Id] != nil` owner check. Requiring
    // the collection id too keeps equal ids in different auth collections
    // distinct (same rule as realtime `isSameAuth`).
    if auth.record.collection_id == collection.id && auth.record.id == record_id {
        return true;
    }

    managed.contains(record_id)
}

/// Resolves the ids of the records the viewer may manage (`manageRule`).
async fn managed_ids(
    app: &App,
    collection: &Collection,
    records: &[Map<String, Value>],
    auth: Option<&AuthContext>,
    request: Option<&crate::records::RequestInfo>,
) -> HashSet<String> {
    let Some(auth) = auth else {
        return HashSet::new();
    };

    let ids: Vec<String> = records
        .iter()
        .filter(|record| {
            !record
                .get("emailVisibility")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .filter(|record| {
            !(auth.record.collection_id == collection.id
                && record.get("id").and_then(Value::as_str) == Some(auth.record.id.as_str()))
        })
        .filter_map(|record| record.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();

    if ids.is_empty() {
        return HashSet::new();
    }

    match crate::records::managed_record_ids(app, collection, &ids, Some(auth), request).await {
        Ok(managed) => managed,
        Err(error) => {
            tracing::warn!(%error, "failed to evaluate the auth collection manage rule");
            HashSet::new()
        }
    }
}

fn is_auth_collection(collection: &Collection) -> bool {
    matches!(collection.collection_type, CollectionType::Auth)
}

fn is_superuser(auth: Option<&AuthContext>) -> bool {
    auth.is_some_and(|auth| auth.record.is_superuser())
}
