//! JSON round-trip tests using fixtures taken from PocketBase's own test data
//! (`tests/data/data.db`) and Go unit tests (`core/collection_model_test.go`).

use ferrobase_schema::{Collection, CollectionType, Field, FieldType};
use serde_json::{Value, json};

/// A real `_collections` row for the `demo1` base collection, dumped from
/// PocketBase v0.42.3's `tests/data/data.db`.
fn demo1_row() -> Value {
    json!({
        "id": "wsmn24bux7wo113",
        "system": false,
        "type": "base",
        "name": "demo1",
        "fields": [
            {"autogeneratePattern":"[a-z0-9]{15}","help":"","hidden":false,"id":"_pbf_text_id_","max":15,"min":15,"name":"id","pattern":"^[a-z0-9]+$","presentable":false,"primaryKey":true,"required":true,"system":true,"type":"text"},
            {"autogeneratePattern":"","help":"","hidden":false,"id":"u7spsiph","max":0,"min":0,"name":"text","pattern":"","presentable":false,"primaryKey":false,"required":false,"system":false,"type":"text"},
            {"help":"","hidden":false,"id":"puk534el","name":"bool","presentable":false,"required":false,"system":false,"type":"bool"},
            {"exceptDomains":null,"help":"","hidden":false,"id":"ktas5n7b","name":"url","onlyDomains":null,"presentable":false,"required":false,"system":false,"type":"url"},
            {"help":"","hidden":false,"id":"dc4abz4i","maxSelect":1,"name":"select_one","presentable":false,"required":false,"system":false,"type":"select","values":["optionA","optionB","optionC"]},
            {"help":"","hidden":false,"id":"owtlq7zl","maxSelect":3,"name":"select_many","presentable":false,"required":false,"system":false,"type":"select","values":["optionA","optionB","optionC"]},
            {"help":"","hidden":false,"id":"4ulkdevf","maxSelect":1,"maxSize":5242880,"mimeTypes":null,"name":"file_one","presentable":false,"protected":true,"required":false,"system":false,"thumbs":null,"type":"file"},
            {"help":"","hidden":false,"id":"fjzhrsvq","maxSelect":99,"maxSize":5242880,"mimeTypes":null,"name":"file_many","presentable":false,"protected":false,"required":false,"system":false,"thumbs":null,"type":"file"},
            {"help":"","hidden":false,"id":"1z1ld0i5","max":null,"min":null,"name":"number","onlyInt":false,"presentable":false,"required":false,"system":false,"type":"number"},
            {"exceptDomains":null,"help":"","hidden":false,"id":"khvhpwgj","name":"email","onlyDomains":null,"presentable":false,"required":false,"system":false,"type":"email"},
            {"help":"","hidden":false,"id":"ro6p02gk","max":"","min":"","name":"datetime","presentable":false,"required":false,"system":false,"type":"date"},
            {"help":"","hidden":false,"id":"ei2fg4v1","maxSize":5242880,"name":"json","presentable":false,"required":false,"system":false,"type":"json"},
            {"cascadeDelete":false,"collectionId":"wsmn24bux7wo113","help":"","hidden":false,"id":"zaedritp","maxSelect":1,"minSelect":0,"name":"rel_one","presentable":false,"required":false,"system":false,"type":"relation"},
            {"cascadeDelete":true,"collectionId":"_pb_users_auth_","help":"","hidden":false,"id":"t9bpk2ug","maxSelect":9999,"minSelect":0,"name":"rel_many","presentable":false,"required":false,"system":false,"type":"relation"},
            {"help":"","hidden":false,"id":"geoPoint3081106212","name":"point","presentable":false,"required":false,"system":false,"type":"geoPoint"},
            {"hidden":false,"id":"_pbf_autodate_created_","name":"created","onCreate":true,"onUpdate":false,"presentable":false,"system":false,"type":"autodate"},
            {"hidden":false,"id":"_pbf_autodate_updated_","name":"updated","onCreate":true,"onUpdate":true,"presentable":false,"system":false,"type":"autodate"}
        ],
        "indexes": ["CREATE INDEX `_wsmn24bux7wo113_created_idx` ON `demo1` (`created`)"],
        "listRule": null,
        "viewRule": null,
        "createRule": null,
        "updateRule": null,
        "deleteRule": null,
        "options": {},
        "created": "2022-10-10 09:49:46.145Z",
        "updated": "2026-05-14 18:14:18.378Z"
    })
}

/// A real `_collections` row for the `view2` view collection.
fn view2_row() -> Value {
    json!({
        "id": "ib3m2700k5hlsjz",
        "system": false,
        "type": "view",
        "name": "view2",
        "fields": [
            {"autogeneratePattern":"","help":"","hidden":false,"id":"text3208210256","max":0,"min":0,"name":"id","pattern":"^[a-z0-9]+$","presentable":false,"primaryKey":true,"required":true,"system":true,"type":"text"},
            {"help":"","hidden":false,"id":"_clone_77Ik","name":"state","presentable":false,"required":false,"system":false,"type":"bool"},
            {"help":"","hidden":false,"id":"_clone_IbSu","maxSelect":99,"maxSize":5242880,"mimeTypes":null,"name":"file_many","presentable":false,"protected":false,"required":false,"system":false,"thumbs":null,"type":"file"},
            {"cascadeDelete":true,"collectionId":"_pb_users_auth_","help":"","hidden":false,"id":"_clone_Asz0","maxSelect":9999,"minSelect":0,"name":"rel_many","presentable":false,"required":false,"system":false,"type":"relation"}
        ],
        "indexes": [],
        "listRule": "",
        "viewRule": "",
        "createRule": null,
        "updateRule": null,
        "deleteRule": null,
        "options": {"viewQuery": "SELECT view1.id, view1.bool as state, view1.file_many, view1.rel_many from view1\n"},
        "created": "2023-02-17 19:42:54.278Z",
        "updated": "2024-11-19 15:29:43.857Z"
    })
}

/// The auth options fixture from Go's `TestCollectionDBExport`
/// (`core/collection_model_test.go`), with non-empty secrets added so that
/// redaction can be verified.
fn auth_row() -> Value {
    json!({
        "id": "test_id",
        "system": true,
        "type": "auth",
        "name": "test_name",
        "fields": [
            {"help":"","hidden":false,"id":"f1_id","name":"f1","presentable":false,"required":false,"system":true,"type":"bool"}
        ],
        "indexes": ["CREATE INDEX idx1 on test_name(id)"],
        "listRule": "1=1",
        "viewRule": "1=7",
        "createRule": "1=3",
        "updateRule": "1=4",
        "deleteRule": "1=5",
        "options": {
            "authRule": null,
            "manageRule": "1=6",
            "authAlert": {"enabled": false, "emailTemplate": {"subject": "", "body": ""}},
            "oauth2": {
                "providers": [{
                    "pkce": null,
                    "name": "github",
                    "clientId": "client-id",
                    "clientSecret": "provider-secret",
                    "authURL": "",
                    "tokenURL": "",
                    "userInfoURL": "",
                    "displayName": "",
                    "extra": null
                }],
                "mappedFields": {"id": "", "name": "", "username": "", "avatarURL": ""},
                "enabled": true
            },
            "passwordAuth": {"enabled": false, "identityFields": []},
            "mfa": {"enabled": false, "duration": 0, "rule": ""},
            "otp": {"enabled": false, "duration": 0, "length": 0, "emailTemplate": {"subject": "", "body": ""}},
            "authToken": {"secret": "01234567890123456789012345678901234567890123456789", "duration": 1209600},
            "passwordResetToken": {"duration": 0},
            "emailChangeToken": {"duration": 0},
            "verificationToken": {"duration": 0},
            "fileToken": {"duration": 0},
            "verificationTemplate": {"subject": "", "body": ""},
            "resetPasswordTemplate": {"subject": "", "body": ""},
            "confirmEmailChangeTemplate": {"subject": "", "body": ""}
        },
        "created": "2024-07-01 01:02:03.456Z",
        "updated": "2024-07-01 01:02:03.456Z"
    })
}

#[test]
fn demo1_db_row_round_trips_without_losing_keys() {
    let raw = demo1_row();
    let collection = Collection::from_db_value(raw.clone()).unwrap();

    assert_eq!(collection.collection_type, CollectionType::Base);
    assert_eq!(collection.name, "demo1");
    assert_eq!(collection.fields.len(), 17);
    assert_eq!(
        collection.field("point").unwrap().field_type,
        FieldType::GeoPoint
    );
    assert_eq!(
        collection
            .field("rel_many")
            .unwrap()
            .as_relation()
            .unwrap()
            .max_select,
        9999
    );
    assert_eq!(
        collection.field("datetime").unwrap().as_date().unwrap().max,
        ""
    );

    assert_eq!(
        collection.to_db_value(),
        raw,
        "the DB row representation must round-trip losslessly"
    );
}

#[test]
fn all_fourteen_field_types_round_trip() {
    let field_fixtures = [
        json!({"autogeneratePattern":"","help":"","hidden":false,"id":"u7spsiph","max":0,"min":0,"name":"text","pattern":"","presentable":false,"primaryKey":false,"required":false,"system":false,"type":"text"}),
        json!({"help":"","hidden":false,"id":"1z1ld0i5","max":null,"min":null,"name":"number","onlyInt":false,"presentable":false,"required":false,"system":false,"type":"number"}),
        json!({"help":"","hidden":false,"id":"puk534el","name":"bool","presentable":false,"required":false,"system":false,"type":"bool"}),
        json!({"exceptDomains":null,"help":"","hidden":false,"id":"khvhpwgj","name":"email","onlyDomains":null,"presentable":false,"required":false,"system":false,"type":"email"}),
        json!({"exceptDomains":null,"help":"","hidden":false,"id":"ktas5n7b","name":"url","onlyDomains":null,"presentable":false,"required":false,"system":false,"type":"url"}),
        json!({"help":"","hidden":false,"id":"ro6p02gk","max":"","min":"","name":"datetime","presentable":false,"required":false,"system":false,"type":"date"}),
        json!({"hidden":false,"id":"_pbf_autodate_created_","name":"created","onCreate":true,"onUpdate":false,"presentable":false,"system":false,"type":"autodate"}),
        json!({"help":"","hidden":false,"id":"dc4abz4i","maxSelect":1,"name":"select_one","presentable":false,"required":false,"system":false,"type":"select","values":["optionA","optionB","optionC"]}),
        json!({"help":"","hidden":false,"id":"users_avatar","maxSelect":1,"maxSize":5242880,"mimeTypes":["image/png"],"name":"avatar","presentable":false,"protected":false,"required":false,"system":false,"thumbs":["70x50"],"type":"file"}),
        json!({"cascadeDelete":false,"collectionId":"sz5l5z67tg7gku0","help":"","hidden":false,"id":"lkeigvv3","maxSelect":1,"minSelect":0,"name":"rel","presentable":false,"required":false,"system":false,"type":"relation"}),
        json!({"help":"","hidden":false,"id":"ei2fg4v1","maxSize":5242880,"name":"json","presentable":false,"required":false,"system":false,"type":"json"}),
        json!({"convertURLs":false,"help":"","hidden":false,"id":"editor123","maxSize":5242880,"name":"content","presentable":false,"required":false,"system":false,"type":"editor"}),
        json!({"help":"","hidden":false,"id":"geoPoint3081106212","name":"point","presentable":false,"required":false,"system":false,"type":"geoPoint"}),
        json!({"cost":10,"help":"","hidden":true,"id":"_pbf_auth_password_","max":0,"min":8,"name":"password","pattern":"","presentable":false,"required":true,"system":true,"type":"password"}),
    ];

    let mut seen = Vec::new();
    for raw in field_fixtures {
        let field: Field = serde_json::from_value(raw.clone()).unwrap();
        seen.push(field.field_type);
        assert_eq!(
            serde_json::to_value(&field).unwrap(),
            raw,
            "field type {} failed to round-trip",
            field.field_type
        );
    }
    assert_eq!(seen.len(), 14);
    for field_type in FieldType::ALL {
        assert!(
            seen.contains(&field_type),
            "missing fixture for {field_type}"
        );
    }
}

#[test]
fn view_collection_round_trips_and_flattens_view_query() {
    let raw = view2_row();
    let collection = Collection::from_db_value(raw.clone()).unwrap();
    assert!(collection.is_view());
    assert_eq!(
        collection.view_options().unwrap().view_query,
        raw["options"]["viewQuery"].as_str().unwrap()
    );

    let api = collection.to_api_value();
    assert_eq!(api["viewQuery"], raw["options"]["viewQuery"]);
    assert!(api.get("options").is_none());
    assert!(api.get("authRule").is_none());

    assert_eq!(collection.to_db_value(), raw);
}

#[test]
fn auth_db_row_round_trips_and_api_redacts_secrets() {
    let raw = auth_row();
    let collection = Collection::from_db_value(raw.clone()).unwrap();
    assert!(collection.is_auth());

    // DB shape keeps secrets and the `options` object. A legacy `null`
    // provider `extra` is normalized to `{}` like Go's `encoding/json/v2`
    // rendering of its `map[string]any`.
    let mut expected = raw.clone();
    expected["options"]["oauth2"]["providers"][0]["extra"] = json!({});
    assert_eq!(collection.to_db_value(), expected);

    let api = collection.to_api_value();
    assert!(api.get("options").is_none());
    assert_eq!(api["authRule"], Value::Null);
    assert_eq!(api["manageRule"], "1=6");
    assert!(
        api["authToken"].get("secret").is_none(),
        "token secret leaked"
    );
    assert!(
        api["oauth2"]["providers"][0].get("clientSecret").is_none(),
        "provider secret leaked"
    );
    assert_eq!(api["oauth2"]["providers"][0]["clientId"], "client-id");
    assert_eq!(api["oauth2"]["providers"][0]["extra"], json!({}));
}

#[test]
fn api_redacts_empty_providers_as_an_array() {
    let mut collection = Collection::new_auth("users");
    let api = collection.to_api_value();
    assert_eq!(api["oauth2"]["providers"], json!([]));

    // DB shape keeps the nullable/null value.
    let db = collection.to_db_value();
    assert_eq!(db["options"]["oauth2"]["providers"], Value::Null);

    collection.auth_options_mut().unwrap().oauth2.providers = None;
    assert_eq!(collection.to_api_value()["oauth2"]["providers"], json!([]));
}

#[test]
fn api_flattened_auth_collection_parses() {
    let raw = json!({
        "id": "pbc_123",
        "system": false,
        "type": "auth",
        "name": "members",
        "fields": [
            {"help":"","hidden":false,"id":"f1","name":"name","presentable":false,"required":false,"system":false,"type":"text"}
        ],
        "indexes": [],
        "listRule": null,
        "viewRule": null,
        "createRule": null,
        "updateRule": null,
        "deleteRule": null,
        "created": "2024-07-01 01:02:03.456Z",
        "updated": "2024-07-01 01:02:03.456Z",
        "authRule": "verified = true",
        "manageRule": null,
        "authAlert": {"enabled": true, "emailTemplate": {"subject": "s", "body": "b"}},
        "oauth2": {"providers": [], "mappedFields": {"id": "", "name": "", "username": "", "avatarURL": ""}, "enabled": false},
        "passwordAuth": {"enabled": true, "identityFields": ["email"]},
        "mfa": {"enabled": false, "duration": 600, "rule": ""},
        "otp": {"enabled": false, "duration": 180, "length": 8, "emailTemplate": {"subject": "s", "body": "b"}},
        "authToken": {"secret": "01234567890123456789012345678901234567890123456789", "duration": 432000},
        "passwordResetToken": {"duration": 1800},
        "emailChangeToken": {"duration": 1800},
        "verificationToken": {"duration": 86400},
        "fileToken": {"duration": 180},
        "verificationTemplate": {"subject": "s", "body": "b"},
        "resetPasswordTemplate": {"subject": "s", "body": "b"},
        "confirmEmailChangeTemplate": {"subject": "s", "body": "b"}
    });

    let collection = Collection::from_api_value(raw).unwrap();
    let options = collection.auth_options().unwrap();
    assert_eq!(options.auth_rule.as_deref(), Some("verified = true"));
    assert_eq!(options.password_auth.identity_fields, ["email"]);
    assert_eq!(options.auth_token.duration, 432_000);
    assert_eq!(options.password_reset_token.duration, 1_800);
    assert_eq!(
        options.oauth2.providers,
        Some(Vec::new()),
        "empty provider arrays must stay empty arrays"
    );
}

#[test]
fn unknown_collection_type_is_preserved_but_not_valid() {
    let raw = json!({
        "id": "test_id",
        "system": true,
        "type": "unknown",
        "name": "test_name",
        "fields": [],
        "indexes": [],
        "listRule": null,
        "viewRule": null,
        "createRule": null,
        "updateRule": null,
        "deleteRule": null,
        "options": {},
        "created": "2024-07-01 01:02:03.456Z",
        "updated": "2024-07-01 01:02:03.456Z"
    });

    let collection = Collection::from_db_value(raw.clone()).unwrap();
    assert_eq!(
        collection.collection_type,
        CollectionType::Other("unknown".to_owned())
    );
    assert_eq!(collection.to_db_value(), raw);
    assert!(collection.validate().is_err());
}

#[test]
fn unknown_field_options_are_dropped_but_auth_extras_round_trip() {
    let field_raw = json!({
        "type": "text",
        "id": "f1",
        "name": "title",
        "system": false,
        "hidden": false,
        "presentable": false,
        "help": "",
        "required": false,
        "min": 0,
        "max": 0,
        "pattern": "",
        "autogeneratePattern": "",
        "primaryKey": false,
        "futureFieldOption": {"nested": true}
    });
    let field: Field = serde_json::from_value(field_raw).unwrap();
    let value = serde_json::to_value(&field).unwrap();
    assert!(
        !value.as_object().unwrap().contains_key("futureFieldOption"),
        "field options are bound into Go's typed struct, so unknown keys are dropped"
    );

    let mut collection = Collection::new_auth("members");
    collection
        .auth_options_mut()
        .unwrap()
        .extra
        .insert("futureAuthOption".to_owned(), json!([1, 2, 3]));
    let db = collection.to_db_value();
    assert_eq!(
        db["options"]["futureAuthOption"],
        json!([1, 2, 3]),
        "unknown auth options must be stored"
    );
    assert_eq!(
        collection.to_api_value()["futureAuthOption"],
        json!([1, 2, 3])
    );
}

#[test]
fn collection_options_are_filtered_by_type_like_go() {
    let base = Collection::from_api_value(json!({
        "id": "pbc_base_options",
        "name": "base_options",
        "type": "base",
        "fields": [],
        "viewQuery": "select 1",
        "authRule": "verified = true",
        "manageRule": "verified = true"
    }))
    .expect("base collection");
    assert!(base.to_api_value().get("viewQuery").is_none());
    assert!(base.to_api_value().get("authRule").is_none());
    assert!(
        base.to_db_value()["options"]
            .as_object()
            .unwrap()
            .is_empty()
    );

    let view = Collection::from_api_value(json!({
        "id": "pbc_view_options",
        "name": "view_options",
        "type": "view",
        "fields": [],
        "viewQuery": "select 1 as id",
        "authRule": "verified = true"
    }))
    .expect("view collection");
    assert_eq!(view.view_query(), "select 1 as id");
    assert!(view.to_api_value().get("authRule").is_none());
    assert_eq!(
        view.to_db_value()["options"],
        json!({"viewQuery": "select 1 as id"})
    );

    let auth = Collection::from_api_value(json!({
        "id": "pbc_auth_options",
        "name": "auth_options",
        "type": "auth",
        "fields": [],
        "authRule": "verified = true",
        "viewQuery": "select 1 as id"
    }))
    .expect("auth collection");
    assert_eq!(
        auth.to_api_value()["authRule"],
        json!("verified = true"),
        "auth options are kept"
    );
    assert!(auth.to_api_value().get("viewQuery").is_none());
}

#[test]
fn go_new_auth_collection_json_shape() {
    let collection = Collection::new_auth("clients");
    let api = collection.to_api_value();

    for key in [
        "id",
        "system",
        "type",
        "name",
        "fields",
        "indexes",
        "listRule",
        "viewRule",
        "createRule",
        "updateRule",
        "deleteRule",
        "created",
        "updated",
        "authRule",
        "manageRule",
        "authAlert",
        "oauth2",
        "passwordAuth",
        "mfa",
        "otp",
        "authToken",
        "passwordResetToken",
        "emailChangeToken",
        "verificationToken",
        "fileToken",
        "verificationTemplate",
        "resetPasswordTemplate",
        "confirmEmailChangeTemplate",
    ] {
        assert!(api.get(key).is_some(), "missing API key {key}");
    }
    assert!(api.get("options").is_none());
    assert_eq!(api["authRule"], "");
    assert_eq!(api["manageRule"], Value::Null);
    assert_eq!(api["passwordAuth"]["identityFields"], json!(["email"]));
    assert_eq!(api["mfa"]["duration"], 600);
    assert_eq!(api["otp"]["duration"], 180);
    assert_eq!(api["otp"]["length"], 8);
    assert_eq!(api["authToken"]["duration"], 432_000);
    assert!(api["authToken"].get("secret").is_none());

    // The DB row instead nests the options and keeps the secret.
    let db = collection.to_db_value();
    assert!(db.get("authRule").is_none());
    assert_eq!(
        db["options"]["authToken"]["secret"].as_str().unwrap().len(),
        50
    );
}

#[test]
fn collection_json_serialization_uses_the_api_shape() {
    let collection = Collection::new_base("posts");
    let value = serde_json::to_value(&collection).unwrap();
    assert_eq!(value["type"], "base");
    assert_eq!(value["name"], "posts");
    assert!(value.get("options").is_none());
    assert!(value["fields"].is_array());
}

#[test]
fn generated_ids_match_pocketbase_checksums() {
    let collection = Collection::new_base("demo1");
    assert_eq!(collection.id, "pbc_2660937835");
    assert_eq!(collection.field("id").unwrap().id, "text3208210256");

    assert_eq!(Collection::new_base("_externalAuths").id, "pbc_2281828961");

    let auth = Collection::new_auth("_superusers");
    assert_eq!(auth.id, "pbc_3142635823");
    assert_eq!(auth.field("password").unwrap().id, "password901924565");
    assert_eq!(auth.field("tokenKey").unwrap().id, "text2504183744");
    assert_eq!(auth.field("email").unwrap().id, "email3885137012");
}

#[test]
fn validation_fixtures_from_go_tests() {
    // unknown type with invalid fields (Go's TestCollectionValidate)
    let mut collection = Collection::new_base("invalid_name ?!@#$");
    collection.id = "invalid_id ?!@#$".to_owned();
    collection.collection_type = CollectionType::Other("invalid_type".to_owned());
    collection.indexes = vec!["create index '' on '' ()".to_owned()];
    let errors = collection.validate().unwrap_err().validation_errors();
    assert!(errors.iter().any(|error| error.path == "id"));
    assert!(errors.iter().any(|error| error.path == "name"));
    assert!(errors.iter().any(|error| error.path == "type"));
    assert!(errors.iter().any(|error| error.path.starts_with("indexes")));

    // auth collection missing system fields
    let mut auth = Collection::new_auth("members");
    auth.fields.retain(|field| field.name != "tokenKey");
    let errors = auth.validate().unwrap_err().validation_errors();
    assert!(
        errors
            .iter()
            .any(|error| error.code == "validation_missing_tokenKey_field")
    );

    // select without values
    let mut base = Collection::new_base("posts");
    base.add_field(Field::select("tags", Vec::<String>::new(), 0));
    let errors = base.validate().unwrap_err().validation_errors();
    assert!(errors.iter().any(|error| error.path == "fields.1.values"));

    // relation without collectionId
    let mut base = Collection::new_base("posts");
    base.add_field(Field::relation("author", "", 1));
    let errors = base.validate().unwrap_err().validation_errors();
    assert!(
        errors
            .iter()
            .any(|error| error.path == "fields.1.collectionId")
    );
}

#[test]
fn unique_field_and_index_helpers() {
    let mut collection = Collection::new_auth("members");
    assert!(collection.unique_index_for("email").is_some());
    assert!(collection.unique_index_for("tokenKey").is_some());
    assert!(collection.unique_index_for("id").is_none());
    assert!(!collection.unique_field_names().is_empty());

    collection.add_index("idx_name", true, "name", "name != ''");
    assert!(collection.unique_index_for("name").is_some());
    collection.remove_index("idx_name");
    assert!(collection.unique_index_for("name").is_none());
}

#[test]
fn options_can_be_a_json_string_from_sqlite() {
    // SQLite may hand a JSON column back as TEXT when the driver does not
    // detect the column type; accept it transparently.
    let mut row = demo1_row();
    row["options"] = json!("{}");
    let collection = Collection::from_db_value(row).unwrap();
    assert!(collection.is_base());

    let mut view = view2_row();
    view["options"] = json!(r#"{"viewQuery":"select 1 as id"}"#);
    let collection = Collection::from_db_value(view).unwrap();
    assert_eq!(collection.view_query(), "select 1 as id");
}

#[test]
fn from_json_string_accepts_both_shapes() {
    let api = Collection::from_json(
        r#"{"id":"pbc_1","type":"base","name":"posts","fields":[],"indexes":[]}"#,
    )
    .unwrap();
    assert_eq!(api.name, "posts");
    assert!(api.is_base());

    let db = Collection::from_json(&serde_json::to_string(&demo1_row()).unwrap()).unwrap();
    assert_eq!(db.field_names().len(), 17);
}

#[test]
fn file_field_options_round_trip_as_empty_arrays() {
    // Go-observed fixture: creating a file field without `mimeTypes`/`thumbs`
    // writes `[]` to `_collections.fields` and returns `[]` from the API.
    // Loading that DB row back must preserve the empty arrays, and a legacy
    // row with `null` must be normalized on read.
    let mut row = json!({
        "id": "pbc_fileopts",
        "system": false,
        "type": "base",
        "name": "files",
        "fields": [
            {"help":"","hidden":false,"id":"file1","maxSelect":1,"maxSize":0,"mimeTypes":[],"name":"doc","presentable":false,"protected":false,"required":false,"system":false,"thumbs":[],"type":"file"},
            {"help":"","hidden":false,"id":"file2","maxSelect":0,"maxSize":0,"mimeTypes":null,"name":"legacy","presentable":false,"protected":false,"required":false,"system":false,"thumbs":null,"type":"file"}
        ],
        "indexes": [],
        "listRule": null,
        "viewRule": null,
        "createRule": null,
        "updateRule": null,
        "deleteRule": null,
        "options": {},
        "created": "2026-11-30 10:00:00.000Z",
        "updated": "2026-11-30 10:00:00.000Z"
    });

    let mut collection = Collection::from_db_value(row.clone()).unwrap();

    // A legacy `null` stays `null` on a plain DB round-trip (Go leaves the
    // column untouched when it merely loads/serves a row)...
    let db_fields = collection.to_db_value()["fields"].clone();
    assert_eq!(db_fields[0]["mimeTypes"], json!([]));
    assert_eq!(db_fields[0]["thumbs"], json!([]));
    assert_eq!(db_fields[1]["mimeTypes"], Value::Null);
    assert_eq!(db_fields[1]["thumbs"], Value::Null);

    // ...while the API representation of the same row is normalized to `[]`
    // (verified against the Go oracle).
    let api_fields = collection.to_api_value()["fields"].clone();
    assert_eq!(api_fields[0]["mimeTypes"], json!([]));
    assert_eq!(api_fields[1]["mimeTypes"], json!([]));
    assert_eq!(api_fields[1]["thumbs"], json!([]));

    // Saving through the collection API normalizes the stored row too.
    collection.prepare_for_save();
    let saved_fields = collection.to_db_value()["fields"].clone();
    assert_eq!(saved_fields[1]["mimeTypes"], json!([]));
    assert_eq!(saved_fields[1]["thumbs"], json!([]));

    // Re-loading the normalized DB row is stable.
    row["fields"] = saved_fields;
    let reloaded = Collection::from_db_value(row).unwrap();
    assert_eq!(
        reloaded.to_db_value()["fields"],
        reloaded.to_api_value()["fields"]
    );
}
